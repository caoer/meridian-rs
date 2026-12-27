//! macOS-only fixed longer backstop cadence while `mrd-fsevents-helper` is
//! healthy (`DETECT_MACOS_HEALTHY_FLOOR_CADENCE`), reverting immediately to
//! `DETECT_FLOOR_CADENCE` (30 s) whenever the helper feed is absent,
//! disconnected, unvouchable, or a probe returns unproven — while leaving
//! Linux paths unchanged.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::{DETECT_FLOOR_CADENCE, DETECT_MACOS_HEALTHY_FLOOR_CADENCE};
use crate::feed;
use crate::registry::Registry;
use crate::state::StateStore;

fn setup_helper_workspace(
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
    // Run one full backstop observation so the memo is Trusted on the helper.
    ring.expire_detect_clocks_for_test();
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        reg.macos_helper_backstop_healthy(&canonical),
        "workspace must start with a healthy helper feed"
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

    // Past 30 s (`DETECT_FLOOR_CADENCE`) but well under 120 s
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

    // (b) Helper connected (`on_helper() == true`), feed in §6.7 cookie holdoff:
    // 60 s immediately triggers 30 s backstop.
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

    // (c) Helper connected, standing doubt (`RescanCause::VouchFailure`):
    // 60 s immediately triggers 30 s backstop.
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
}

#[test]
fn macos_last_probe_unproven_reverts_to_30s_and_recovers_on_quiet_force_floor() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Simulate a prior transient `Unproven` / `LookTimedOut` probe while the
    // helper feed itself still reads healthy.
    ring.set_last_probe_unproven_for_test(true);

    // Step 1: On a completely QUIET workspace (zero edits), 60 s MUST run
    // `force_floor` at the 30 s cadence AND clear `last_probe_unproven` via the
    // bounded recovery probe (no permanent latch — PR #779 R1 P1 #1).
    let aged_60s = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let told = ring.detect(&ws, &reg).unwrap();
    assert!(!told, "quiet workspace must emit no frames");
    assert!(
        ring.last_floor_for_test().is_some_and(|at| at > aged_60s),
        "last_probe_unproven=true must revert cadence to 30 s"
    );
    assert!(
        !ring.last_probe_unproven_for_test(),
        "quiet force_floor on healthy helper must clear last_probe_unproven (no permanent latch)"
    );

    // Step 2: Now that `last_probe_unproven` recovered to `false`, the next
    // quiet `detect()` at 60 s MUST defer again (back on 600 s cadence) without
    // needing any edit to break quietness.
    let aged_60s_again =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let told = ring.detect(&ws, &reg).unwrap();
    assert!(!told);
    assert_eq!(
        ring.last_floor_for_test(),
        Some(aged_60s_again),
        "after quiet force_floor recovery, backstop must return to 600 s cadence"
    );
}

#[test]
fn macos_unproven_non_floor_probe_latches_last_probe_unproven() {
    use fsevents_helper::{fse, wire};

    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    assert!(!ring.last_probe_unproven_for_test());

    // Deliver a helper event while cookie holdoff is active on a fresh
    // `last_floor` (`!force_floor`), forcing `cycle_inner`'s
    // `door_observation_probe` to return `Unproven` and latch
    // `last_probe_unproven = true`.
    fs::write(ws.0.join("a.md"), "# A\n\ndirty-during-holdoff\n").unwrap();
    helper.send(fse::CONTENT_MODIFIED, wire::Node::File, "a.md");
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    feed_handle.trigger_cookie_holdoff_for_test();
    ring.expire_detect_cadence_for_test();
    let _ = ring.detect(&ws, &reg).unwrap();

    assert!(
        ring.last_probe_unproven_for_test(),
        "an Unproven !force_floor probe must latch last_probe_unproven=true"
    );
}

#[test]
fn macos_expired_cookie_holdoff_stays_at_30s_until_real_fence_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Start from `last_probe_unproven == false`, then install an EXPIRED
    // `cookie_timeout_at` (past the 60 s `COOKIE_HOLDOFF` so `vouch_state()`
    // reads `Vouched` and `in_cookie_holdoff()` is `false`, while no real
    // fence has succeeded since the timeout).
    assert!(!ring.last_probe_unproven_for_test());
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    feed_handle.set_expired_cookie_timeout_for_test(Duration::from_secs(120));
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    assert!(!feed_handle.in_cookie_holdoff());
    assert!(
        !reg.macos_helper_backstop_healthy(&ws.0),
        "expired cookie holdoff with no proven fence must NOT read healthy"
    );

    // At 60 s (> 30 s, < 120 s): must stay on 30 s backstop (NOT snap to 120 s),
    // and once the real fence succeeds inside `force_floor`, `cookie_timeout_at`
    // clears and healthy 120 s cadence resumes.
    let before_floor = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > before_floor),
        "expired cookie holdoff must run 30 s backstop until a real fence succeeds"
    );
    assert!(
        reg.macos_helper_backstop_healthy(&ws.0),
        "real fence succeeding in force_floor must clear cookie_timeout_at"
    );

    let after_recovery =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert_eq!(
        ring.last_floor_for_test(),
        Some(after_recovery),
        "after real fence recovery, healthy 120 s cadence must resume"
    );
}

#[test]
fn macos_wedged_helper_floor_sweep_latches_unproven_from_false_and_stays_30s() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, helper) = setup_helper_workspace(tmp.path());
    #[cfg(not(target_os = "macos"))]
    ring.set_macos_healthy_backstop_for_test(true);

    // Start from `last_probe_unproven == false` on a healthy helper, then
    // wedge the helper (socket stays open so `on_helper() == true`, fences are
    // silently dropped).
    assert!(!ring.last_probe_unproven_for_test());
    let feed_handle = reg.live_feed(&ws.0).expect("live feed");
    helper.set_drop_fences(true);

    // Quiet `force_floor` runs: `door_observation` fence times out and falls
    // back to `door_floor_sweep_timed` without a proven fence. This MUST latch
    // `last_probe_unproven = true` even starting from `false`.
    let before_wedged =
        ring.age_last_floor_for_test(DETECT_MACOS_HEALTHY_FLOOR_CADENCE + Duration::from_secs(5));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > before_wedged),
        "backstop must complete via floor sweep when helper is wedged"
    );
    assert!(
        ring.last_probe_unproven_for_test(),
        "quiet force_floor that fell back to floor sweep without a proven fence must latch last_probe_unproven=true from false"
    );

    // Even if `cookie_timeout_at` expires or was never set (e.g. HelperLink::ask
    // failure), `last_probe_unproven == true` must keep the wedged helper at 30 s.
    feed_handle.clear_cookie_timeout_for_test();
    assert!(feed_handle.on_helper());
    assert_eq!(feed_handle.vouch_state(), feed::VouchProbe::Vouched);
    let while_wedged = ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert!(
        ring.last_floor_for_test()
            .is_some_and(|at| at > while_wedged),
        "wedged helper must remain on 30 s backstop even with cookie_timeout_at absent"
    );
    assert!(
        ring.last_probe_unproven_for_test(),
        "still-wedged helper must remain latched unproven"
    );

    // Unwedge the helper and advance past the 60 s `COOKIE_HOLDOFF` (leaving
    // `cookie_timeout_at = Some(...)` uncleared until a real fence succeeds):
    // next 30 s quiet `force_floor` proves a real fence, clearing both
    // `last_probe_unproven` and `cookie_timeout_at`, so the subsequent 60 s
    // check defers to 120 s again.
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
        !ring.last_probe_unproven_for_test(),
        "unwedged helper proving a real fence must clear last_probe_unproven"
    );
    assert!(reg.macos_helper_backstop_healthy(&ws.0));

    let after_unwedged =
        ring.age_last_floor_for_test(DETECT_FLOOR_CADENCE + Duration::from_secs(30));
    let _ = ring.detect(&ws, &reg).unwrap();
    assert_eq!(
        ring.last_floor_for_test(),
        Some(after_unwedged),
        "after unwedged real fence succeeds, 120 s cadence resumes"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn linux_default_backstop_stays_30s_even_with_healthy_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let (reg, ws, ring, _helper) = setup_helper_workspace(tmp.path());
    // Leave `macos_healthy_backstop` at its Linux default (`false`).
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
