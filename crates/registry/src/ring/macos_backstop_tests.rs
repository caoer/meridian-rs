//! macOS-only fixed longer backstop cadence while `mrd-fsevents-helper` is
//! healthy and has proven a barrier fence on the current stream
//! (`DETECT_MACOS_HEALTHY_FLOOR_CADENCE` = 120 s), reverting immediately to
//! `DETECT_FLOOR_CADENCE` (30 s) whenever `macos_helper_backstop_healthy()` is
//! `false` — while leaving Linux production paths unchanged.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fsevents_helper::{fse, wire};

use super::{DETECT_FLOOR_CADENCE, DETECT_MACOS_HEALTHY_FLOOR_CADENCE};
use crate::feed;
use crate::registry::Registry;
use crate::state::StateStore;

fn setup_unproven_helper_workspace(
    dir: &Path,
) -> (
    Registry,
    ::fs::WorkspaceRoot,
    std::sync::Arc<super::WorkspaceRing>,
    feed::fake::FakeHelper,
) {
    let reg_dir = dir.join("registry");
    fs::create_dir_all(&reg_dir).unwrap();
    let ws_dir = dir.join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::write(ws_dir.join("a.md"), "# A\n\nv1\n").unwrap();
    let canonical = workspace::canonicalize(&ws_dir).unwrap();
    let ws = ::fs::WorkspaceRoot(canonical.clone());

    let reg = Registry::new(
        StateStore::new(reg_dir.join("state.json")),
        reg_dir,
        Vec::new(),
    );
    reg.warm_or_build(&canonical).unwrap();
    reg.stream_ordered.store(false, Ordering::Relaxed);

    let feed_handle = reg.live_feed(&canonical).expect("live feed");
    let helper = feed::fake::FakeHelper::start(dir);
    feed_handle.attach_helper(&canonical, helper.socket.clone());
    feed::fake::until("the helper to become the source", || {
        feed_handle.on_helper()
    });

    let ring = reg.ring(&canonical);
    let _ = ring.prime(&ws, &reg).unwrap();
    (reg, ws, ring, helper)
}

fn setup_helper_workspace(
    dir: &Path,
) -> (
    Registry,
    ::fs::WorkspaceRoot,
    std::sync::Arc<super::WorkspaceRing>,
    feed::fake::FakeHelper,
) {
    let (reg, ws, ring, helper) = setup_unproven_helper_workspace(dir);
    // Run one full backstop observation so a real barrier fence succeeds on
    // the current helper stream (`helper_fence_proven == true`).
    ring.expire_detect_clocks_for_test();
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        reg.macos_helper_backstop_healthy(&ws.0),
        "workspace must start healthy after a proven helper fence"
    );
    (reg, ws, ring, helper)
}

#[test]
fn macos_healthy_helper_defers_backstop_until_healthy_cadence() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Unreported disk edit: only a real `backstop` walk discovers it when the
    // helper does not emit an event for it.
    fs::write(ws.0.join("a.md"), "# A\n\nunreported\n").unwrap();

    // Past 30 s (`DETECT_FLOOR_CADENCE`) but under 120 s
    // (`DETECT_MACOS_HEALTHY_FLOOR_CADENCE`): healthy macOS helper defers.
    assert_eq!(DETECT_MACOS_HEALTHY_FLOOR_CADENCE, Duration::from_secs(120));
    let before_healthy_cadence =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let told = ring.detect(&ws, &reg).unwrap();
    assert!(
        !told,
        "healthy macOS helper at 60 s must not run backstop walk"
    );
    assert_eq!(
        ring.last_floor_for_test(),
        Some(before_healthy_cadence),
        "healthy macOS helper at 60 s must leave last_floor unchanged"
    );

    // Past 120 s (`DETECT_MACOS_HEALTHY_FLOOR_CADENCE`): backstop MUST run and
    // catch the unreported disk edit.
    let past_healthy_cadence =
        ring.age_last_floor_for_test(DETECT_MACOS_HEALTHY_FLOOR_CADENCE + Duration::from_secs(5));
    let told = ring.detect(&ws, &reg).unwrap();
    assert!(
        told,
        "at 125 s (> DETECT_MACOS_HEALTHY_FLOOR_CADENCE) backstop must run and detect unreported edit"
    );
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > past_healthy_cadence),
        "backstop run at 125 s must advance last_floor"
    );
}

#[test]
fn macos_unproven_helper_after_join_and_floor_sweep_stays_at_30s_until_real_fence() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_unproven_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Reconnect on a fresh helper stream while wedged, then have a concurrent
    // door clear `MissedEvent` doubt via floor sweep (`door_observation` ->
    // `door_floor_sweep_timed`) WITHOUT proving a fence: `vouch_state()` is
    // `Vouched` and `cookie_timeout_at` is `None`, yet `helper_fence_proven`
    // MUST remain `false` so cadence stays at 30 s (R2 P1 #1).
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    helper.hang_up();
    feed::fake::until("the feed to leave helper", || !feed_handle.on_helper());
    helper.set_drop_fences(true);
    feed_handle.set_helper_retry_after(Duration::ZERO);
    feed::fake::until("retry to reconnect wedged helper", || {
        feed_handle.retry_helper();
        feed_handle.on_helper()
    });
    let crate::registry::RingMemo::Live(cache) = reg.domain_cache_for_ring(&ws.0, &ring) else {
        panic!("expected live memo");
    };
    let _ = reg
        .door_observation(&ws.0, &cache, Duration::from_millis(50))
        .unwrap();
    assert!(feed_handle.on_helper());
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "joined helper cleared by floor sweep without a proven fence must NOT read healthy"
    );

    // Next 30 s floor pass while still wedged falls back to a floor sweep:
    // must STILL stay unproven and on 30 s.
    let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
        "unproven newly joined helper must run 30 s backstop"
    );
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "wedged unproven helper must remain unhealthy after floor sweep"
    );

    // Unwedge helper and expire holdoff: the next 30 s floor pass proves a
    // real fence, setting `helper_fence_proven = true` -> 120 s activates.
    helper.set_drop_fences(false);
    feed_handle.set_expired_cookie_timeout_for_test(Duration::from_secs(120));
    let before_prove = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > before_prove)
    );
    assert!(
        reg.macos_helper_backstop_healthy(&ws.0),
        "real fence succeeding must prove helper health"
    );

    let after_prove = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert_eq!(
        ring.last_floor_for_test(),
        Some(after_prove),
        "after proving a real fence, 120 s cadence defers at 60 s"
    );
}

#[test]
fn macos_dropped_then_floor_sweep_stays_at_30s_until_real_fence() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Deliver `fse::DROPPED` (overflow collapse): clears `helper_fence_proven`.
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    helper.send(fse::DROPPED, wire::Node::Unknown, "");
    feed::fake::until("DROPPED to collapse feed", || feed_handle.stats().all_dirty);
    assert!(!reg.macos_helper_backstop_healthy(&ws.0));

    // A concurrent door runs `door_observation`, which sees `s.doubt.is_some()`
    // and runs `door_floor_sweep_timed` (re-trusting the memo and clearing
    // `s.doubt` with `cookie_timeout_at == None`, WITHOUT running a helper
    // fence): `helper_fence_proven` MUST remain `false` (R2 P1 #1).
    let crate::registry::RingMemo::Live(cache) = reg.domain_cache_for_ring(&ws.0, &ring) else {
        panic!("expected live memo");
    };
    let _ = reg
        .door_observation(&ws.0, &cache, Duration::from_secs(5))
        .unwrap();
    assert!(feed_handle.on_helper());
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "floor sweep clearing DROPPED doubt without a proven fence must NOT grant 120 s"
    );

    let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
        "post-DROPPED helper must run 30 s backstop until a real fence succeeds"
    );
    assert!(
        reg.macos_helper_backstop_healthy(&ws.0),
        "backstop's real fence recovers healthy 120 s cadence"
    );
}

#[test]
fn macos_non_collapsing_probe_timeout_revokes_healthy_cadence() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Wedge the helper and run `probe_vouch_status` (`collapse_on_timeout == false`,
    // matching `prepare_unvouchable_unquiesced`): neither `s.doubt` nor
    // `s.cookie_timeout_at` is set, yet `helper_fence_proven` MUST flip `false`
    // immediately so cadence reverts to 30 s (R2 P1 #1).
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    helper.set_drop_fences(true);
    assert_eq!(
        feed_handle.probe_vouch_status(&ws.0, Duration::from_millis(50)),
        feed::VouchProbe::TransientHoldoff
    );
    assert!(feed_handle.on_helper());
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "non-collapsing probe timeout must clear helper_fence_proven"
    );

    let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
        "after non-collapsing probe timeout, backstop must revert to 30 s"
    );
}

#[test]
fn macos_unhealthy_helper_reverts_immediately_to_30s_backstop() {
    // (a) Helper disconnects (`!on_helper()`): 60 s immediately triggers 30 s backstop.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
        #[cfg(not(target_os = "macos"))]
        ring.set_macos_healthy_backstop_for_test(true);

        let feed_handle = reg.live_feed(&ws.0).expect("live feed");
        helper.hang_up();
        feed::fake::until("the feed to leave the helper", || !feed_handle.on_helper());
        assert!(!reg.macos_helper_backstop_healthy(&ws.0));

        let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
        let _ = ring.detect(&ws, &reg).unwrap();
        assert!(
            ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
            "(a) disconnected helper must revert to 30 s backstop immediately"
        );
    }

    // (b) Helper in §6.7 cookie holdoff: 60 s immediately triggers 30 s backstop.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
        #[cfg(not(target_os = "macos"))]
        ring.set_macos_healthy_backstop_for_test(true);

        let feed_handle = reg.live_feed(&ws.0).expect("live feed");
        feed_handle.trigger_cookie_holdoff_for_test();
        assert!(feed_handle.on_helper());
        assert!(!reg.macos_helper_backstop_healthy(&ws.0));

        let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
        let _ = ring.detect(&ws, &reg).unwrap();
        assert!(
            ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
            "(b) helper in cookie holdoff must revert to 30 s backstop immediately"
        );
    }

    // (c) Helper with standing doubt (`RescanCause::VouchFailure`): 60 s triggers 30 s.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
        #[cfg(not(target_os = "macos"))]
        ring.set_macos_healthy_backstop_for_test(true);

        let feed_handle = reg.live_feed(&ws.0).expect("live feed");
        feed_handle.rescan(feed::RescanCause::VouchFailure);
        assert!(feed_handle.on_helper());
        assert!(!reg.macos_helper_backstop_healthy(&ws.0));

        let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
        let _ = ring.detect(&ws, &reg).unwrap();
        assert!(
            ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
            "(c) helper with standing doubt must revert to 30 s backstop immediately"
        );
    }

    // (d) `HelperLink::ask` partial write tears down synchronously -> 30 s immediately.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
        #[cfg(not(target_os = "macos"))]
        ring.set_macos_healthy_backstop_for_test(true);

        let feed_handle = reg.live_feed(&ws.0).expect("live feed");
        feed_handle.inject_next_helper_ask_partial_bytes(3);
        assert_eq!(
            feed_handle.cookie_barrier(&ws.0, Duration::from_secs(5)),
            feed::CookieOutcome::Unproven
        );
        assert!(!feed_handle.on_helper());
        assert!(!reg.macos_helper_backstop_healthy(&ws.0));

        let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
        let _ = ring.detect(&ws, &reg).unwrap();
        assert!(
            ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
            "(d) failed/partial ask write must revert to 30 s backstop immediately"
        );
    }
}

#[test]
fn macos_wedged_helper_and_expired_holdoff_stay_30s_until_real_fence_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Wedge helper while healthy: quiet `force_floor` falls back to floor
    // sweep without a proven fence -> `helper_fence_proven` flips `false`.
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    helper.set_drop_fences(true);

    let before_wedged =
        ring.age_last_floor_for_test(DETECT_MACOS_HEALTHY_FLOOR_CADENCE + Duration::from_secs(5));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > before_wedged)
    );
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "wedged helper after floor sweep must NOT read healthy"
    );

    // Even after holdoff expires (`cookie_timeout_at` > 60 s old so
    // `vouch_state()` reads `Vouched`), wedged helper MUST stay on 30 s.
    feed_handle.set_expired_cookie_timeout_for_test(Duration::from_secs(120));
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    assert!(!feed_handle.in_cookie_holdoff());
    assert!(!reg.macos_helper_backstop_healthy(&ws.0));

    let while_wedged = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > while_wedged),
        "wedged helper must stay at 30 s past holdoff expiry"
    );
    assert!(!reg.macos_helper_backstop_healthy(&ws.0));

    // Unwedge helper and expire holdoff: next 30 s quiet `force_floor` proves
    // a real fence, clearing `cookie_timeout_at` and setting
    // `helper_fence_proven = true` -> 120 s resumes with zero extra probes.
    helper.set_drop_fences(false);
    feed_handle.set_expired_cookie_timeout_for_test(Duration::from_secs(120));
    let before_unwedged =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > before_unwedged)
    );
    assert!(
        reg.macos_helper_backstop_healthy(&ws.0),
        "real fence on unwedged helper must restore healthy 120 s cadence"
    );

    let after_unwedged =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert_eq!(
        ring.last_floor_for_test(),
        Some(after_unwedged),
        "after real fence recovery, 120 s cadence defers at 60 s"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn linux_default_backstop_stays_30s_even_with_healthy_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
    assert!(
        !ring.macos_healthy_backstop.load(Ordering::Relaxed),
        "Linux default must leave macOS healthy backstop disabled"
    );

    let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
        "Linux backstop must remain 30 s even when a helper feed is healthy"
    );
}
