//! `mrd pin` — the attestation verb: record, in a page's `meridian-lock` block,
//! that it draws from a named section of another page at a content-addressed
//! fingerprint.
//!
//! ```text
//! mrd pin <PAGE> <TARGET>#<SELECTOR> [--fingerprint TOKEN] [--vibe] [--dry] [--json]
//! mrd pin --refresh <PAGE> [--accept] [--dry] [--json]
//! mrd pin --retire <PAGE> <TARGET>#<SELECTOR> [--dry] [--json]
//! ```
//!
//! `PAGE` is the pinning page — the drawing end, whose lock records the claim
//! (you pin what you draw from). `TARGET#SELECTOR` is the pinned content, in
//! the same `<PATH>[#FRAG]` grammar `mrd read` takes; the selector is a
//! sanitized heading path (`Notes/Q3`) or a block anchor (`^id`).
//!
//! The write is a wire `splice` to the running daemon ([`crate::write_ipc`]) with
//! the pin riding as a Splice-sibling field, so the page's content and its lock
//! block land in one commit. There is no in-process publication path.
//!
//! # No `--actor`
//! Pin-proof requiredness keys on a daemon-derived session identity, and a CLI
//! invocation has no session: the bare `mrd pin` is local-operator-trusted and
//! may pin proofless, exactly as `mrd put` bypasses the host's authz.
//!
//! `--fingerprint` supplies the § A.3 proof anyway: trust excuses absence,
//! never a wrong token, so a supplied token is always verified — the engine
//! recomputes the live token under the write flock, and a wrong one refuses
//! `pin_proof_required` with nothing written.
//!
//! `--refresh` re-pins every row of PAGE's lock through this same splice, one
//! pin per row ([`refresh`]).
//!
//! `--retire` drops the one row of PAGE's lock that `TARGET#SELECTOR` names as
//! stored (the `§` path `mrd walk` prints), through the same splice with
//! `retire: true` (wire-contract § A.3 retire law). The target is never read.
//!
//! Exit triad: 0 pinned (or `--dry` rehearsed) / 1 refused (`pin_proof_required`,
//! `pin_target_missing`, `write_conflict`, an armed gate refusal — the engine's
//! verbatim message) / 2 bad invocation (including a down daemon).

mod refresh;

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use wire::{Path as WirePath, PinSpec, ReadSel};

use crate::{Fail, Format, current_dir, engine, write_ipc};

/// Run `mrd pin <PAGE> <TARGET><SELECTOR> [flags]`, or `mrd pin --refresh <PAGE> [flags]`.
/// Errors [`Fail`] — exit 2 on a bad invocation (missing or malformed positionals, unknown
/// flags); exit 1 on any engine refusal, message verbatim.
pub(crate) fn dispatch(args: &[String]) -> Result<(), Fail> {
    if args.iter().any(|arg| arg == "--refresh") {
        return refresh::run(args);
    }
    let mut parsed = Pin::parse(args)?;
    let workspace = pinning_workspace(&mut parsed.page, &mut parsed.display, parsed.format)?;
    // The CLI stamps no provenance: an absent actor is the local-operator trust
    // door, so proof is not required of it (§ A.3 proof law) — but a token the
    // caller does supply rides the request and is verified engine-side.
    let pin = PinSpec {
        target: WirePath(parsed.target.clone()),
        selector: ReadSel::parse(&parsed.selector),
        vibe: parsed.vibe.then_some(true),
        fingerprint: parsed.fingerprint.clone(),
        sec_rev: None,
        retire: parsed.retire.then_some(true),
    };
    let request = pin_request(&parsed.page, &pin, parsed.dry);

    let mut door = write_ipc::connect(&workspace)?;
    let body = write_ipc::call(&mut door, &request)
        .map_err(|e| engine::json_refusal(parsed.format, &workspace, &e))?;
    let body = write_ipc::project_body(&body);

    match parsed.format {
        Format::Json => {
            let value = json!({
                "workspace": workspace.display().to_string(),
                "pin": body,
            });
            println!("{}", serde_json::to_string_pretty(&value).expect("json"));
        }
        Format::Human => print_human(&parsed, &body),
    }
    if !parsed.dry {
        let promoted = !parsed.retire
            && body
                .get("pin")
                .and_then(|p| p.get("promoted"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let promoted_target = body
            .get("pin")
            .and_then(|p| p.get("target"))
            .and_then(Value::as_str)
            .unwrap_or(&parsed.target);
        if promoted {
            warn_pin_writes(&workspace, &parsed.page, &[promoted_target]);
        } else {
            warn_pin_writes(&workspace, &parsed.page, &[]);
        }
    }
    Ok(())
}

/// Emit non-refusing writing-desk warnings on stderr for every file a live `mrd pin` or
/// `mrd pin --refresh` wrote: each target into which an anchor was promoted (resolving any
/// cross-root `name:rel` target to its own workspace and stripped relative path, failing open
/// if resolution fails) plus the pinning page itself.
fn warn_pin_writes(workspace: &Path, page: &str, promoted_targets: &[&str]) {
    let mut by_ws: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let mut push = |ws: PathBuf, rel: String| {
        if let Some((_, paths)) = by_ws.iter_mut().find(|(w, _)| *w == ws) {
            paths.push(rel);
        } else {
            by_ws.push((ws, vec![rel]));
        }
    };

    for &target in promoted_targets {
        match crate::rooted::enter(target, "pin", "") {
            Ok(Some((rel, rooted))) => push(rooted.workspace, rel),
            Ok(None) => push(workspace.to_path_buf(), target.to_owned()),
            Err(_) => {}
        }
    }
    push(workspace.to_path_buf(), page.to_owned());

    for (ws, paths) in &by_ws {
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        crate::writing_desk::warn_if_wrong_desk_many(ws, &refs);
    }
}

/// The workspace PAGE names. On the rooted lane `page` is rewritten to the rel half the wire
/// carries and `display` to the canonical `root:rel` the faces echo.
///
/// A head-colon PAGE (§4.1 colon law) names the drawing end in the NAMED root, so the splice
/// dials the daemon with THAT workspace at the hello and the rel half rides as `path`. The
/// TARGET keeps its own cross-root grammar (design D-A, resolved engine-side against the
/// PINNING root — the named root, exactly as if the caller stood there): a bare target stays
/// in the named root, a `name:rel` target resolves through the mount table.
fn pinning_workspace(
    page: &mut String,
    display: &mut Option<String>,
    format: Format,
) -> Result<PathBuf, Fail> {
    let cwd = current_dir()?;
    match crate::rooted::enter(page, "pin", "Nothing was written.") {
        Ok(Some((rel, rooted))) => {
            // The CANONICAL spelling, not the caller's bytes (§ 4.6a). The
            // "into <page>" half of the receipt whose target half is already
            // canonical: one line answering "what drew from what" must not name
            // its two ends in two different vocabularies.
            *display = Some(rooted.canonical_ref(&rel));
            *page = rel;
            Ok(rooted.workspace)
        }
        Ok(None) => crate::ambient_workspace(&cwd),
        // The refusal frames with the workspace the caller stands in — no
        // target workspace exists to name.
        Err(error) => Err(engine::json_refusal(
            format,
            &crate::ambient_or(&cwd),
            &error,
        )),
    }
}

/// The splice that carries one pin. A pin is the whole batch; `force` is the local-operator
/// refuse→rewrite, so the wire guard does not demand a node rev the pin verb never held (the
/// lock-block edit is engine-authored).
fn pin_request(page: &str, pin: &PinSpec, dry: bool) -> Value {
    let mut request = json!({
        "op": "splice",
        "path": page,
        "pin": pin,
        "force": true,
    });
    if dry {
        request["dry"] = json!(true);
    }
    request
}

/// The human summary: what was pinned, at which digest, with the stable anchor
/// the claim now has a handle on.
fn print_human(parsed: &Pin, body: &Value) {
    if parsed.retire {
        print_retired(parsed, body);
        return;
    }
    let pin = body.get("pin");
    let field = |key: &str| {
        pin.and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .unwrap_or("?")
    };
    let verb = if parsed.dry { "would pin" } else { "pinned" };
    // The wire fact carries no joined `declared_ref` echo, so the line is composed from the two
    // fields that carry the same address structurally — which is also what the caller typed.
    println!(
        "{verb} {}#{} into {}",
        field("target"),
        parsed.selector,
        parsed.display.as_deref().unwrap_or(&parsed.page)
    );
    println!("  fingerprint: {}", field("fingerprint"));
    let promoted = pin
        .and_then(|p| p.get("promoted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let anchor = field("anchor");
    if promoted {
        // The WIRE fact's target, not the caller's typed argument — the same
        // source the first line above already uses. Since aliases (§ 4.6a) a
        // typed root may be a lookup spelling that means nothing to whoever
        // reads this line next; the engine's own answer is the canonical one.
        println!(
            "  anchor:      ^{anchor} (written into {})",
            field("target")
        );
    } else {
        println!("  anchor:      ^{anchor} (already present)");
    }
    match pin.and_then(|p| p.get("blob")).and_then(Value::as_str) {
        Some(blob) => println!("  blob:        {blob}"),
        // Git could not answer, so the retrieval plane carries no entry — never a fabricated sha.
        None => println!(
            "  blob:        (none — git could not address {})",
            parsed.target
        ),
    }
    if parsed.dry {
        println!("  dry run: nothing written");
        return;
    }
    if let Some(after) = body.get("fingerprint_after").and_then(Value::as_str) {
        println!("  workspace:   {after}");
    }
}

/// The human summary of a retire: which row left PAGE's lock, and the
/// fingerprint it had recorded.
fn print_retired(parsed: &Pin, body: &Value) {
    let retired = body.get("pin_retired");
    let fingerprint = retired
        .and_then(|r| r.get("fingerprint"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let verb = if parsed.dry {
        "would retire"
    } else {
        "retired"
    };
    println!(
        "{verb} {}#{} from {}",
        parsed.target,
        parsed.selector,
        parsed.display.as_deref().unwrap_or(&parsed.page)
    );
    println!("  recorded fingerprint: {fingerprint}");
    if parsed.dry {
        println!("  dry run: nothing written");
    } else if let Some(after) = body.get("fingerprint_after").and_then(Value::as_str) {
        println!("  workspace:   {after}");
    }
}

/// The parsed `pin` invocation.
#[derive(Debug)]
struct Pin {
    /// The pinning page (workspace-relative) — the drawing end.
    page: String,
    /// The rooted lane's typed spelling (`root:rel`) — the pinning page the
    /// human face echoes. `None` on the ambient lane; the wire carries rel.
    display: Option<String>,
    /// The pinned page.
    target: String,
    /// The selector inside the target.
    selector: String,
    /// `--fingerprint`: the supplied § A.3 proof token, verified engine-side.
    fingerprint: Option<String>,
    vibe: bool,
    /// `--retire`: drop the named row instead of minting one.
    retire: bool,
    dry: bool,
    format: Format,
}

impl Pin {
    fn parse(args: &[String]) -> Result<Self, Fail> {
        let mut positional: Vec<String> = Vec::new();
        let mut fingerprint: Option<String> = None;
        let mut vibe = false;
        let mut retire = false;
        let mut dry = false;
        let mut json = false;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--json" => json = true,
                "--vibe" => vibe = true,
                "--retire" => retire = true,
                "--dry" => dry = true,
                "--fingerprint" => {
                    let value = it
                        .next()
                        .ok_or_else(|| Fail::tool("--fingerprint needs a value".to_owned()))?;
                    fingerprint = Some(value.clone());
                }
                "--accept" => {
                    return Err(Fail::tool(
                        "--accept rides --refresh only — it accepts the drifted rows of a \
                         whole lock: `mrd pin --refresh PAGE --accept`"
                            .to_owned(),
                    ));
                }
                flag if flag.starts_with('-') => {
                    return Err(Fail::tool(format!("unknown flag: {flag}")));
                }
                value => positional.push(value.to_owned()),
            }
        }
        let [page, spec] = positional.as_slice() else {
            return Err(Fail::tool(
                "pin needs PAGE and TARGET#SELECTOR — e.g. \
                 `mrd pin notes/plan.md guide.md#Leaders Guideline`"
                    .to_owned(),
            ));
        };
        // The same `<PATH>[#FRAG]` grammar `mrd read` takes.
        let Some((target, selector)) = spec.split_once('#') else {
            return Err(Fail::tool(format!(
                "pin needs a SECTION to pin: {spec}#<Heading/Path> or {spec}#^<id>. \
                 A page-level pin cannot localize drift — a change anywhere in the page \
                 would redden every dependent, which section-level pins exist to avoid."
            )));
        };
        if target.is_empty() || selector.is_empty() {
            return Err(Fail::tool(format!(
                "pin wants TARGET#SELECTOR (both parts non-empty): {spec}"
            )));
        }
        if retire && (vibe || fingerprint.is_some()) {
            return Err(Fail::tool(
                "--retire drops a lock row and attests nothing — it takes no --fingerprint \
                 and no --vibe: `mrd pin --retire PAGE TARGET#SELECTOR`"
                    .to_owned(),
            ));
        }
        Ok(Pin {
            page: page.clone(),
            display: None,
            target: target.to_owned(),
            selector: selector.to_owned(),
            fingerprint,
            vibe,
            retire,
            dry,
            format: if json { Format::Json } else { Format::Human },
        })
    }
}

#[cfg(test)]
mod tests {
    //! Invocation parsing only — the pin behavior is gated engine-side
    //! (`crates/wire-serve/tests/s7_pin.rs`), where a real workspace and a real read-mint ledger
    //! exist.

    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn the_ref_grammar_splits_target_from_selector() {
        let p = Pin::parse(&argv(&["notes/plan.md", "guide.md#Notes/Q3"])).expect("parses");
        assert_eq!(p.page, "notes/plan.md");
        assert_eq!(p.target, "guide.md");
        assert_eq!(p.selector, "Notes/Q3");
        assert!(!p.vibe && !p.dry);

        let anchor = Pin::parse(&argv(&["a.md", "b.md#^claim"])).expect("parses");
        assert_eq!(anchor.selector, "^claim");
    }

    #[test]
    fn flags_are_recognized_and_unknown_ones_are_loud() {
        let p =
            Pin::parse(&argv(&["a.md", "b.md#A", "--vibe", "--dry", "--json"])).expect("parses");
        assert!(p.vibe && p.dry);
        assert!(p.fingerprint.is_none(), "no token was supplied");
        assert!(matches!(p.format, Format::Json));

        let bad = Pin::parse(&argv(&["a.md", "b.md#A", "--nope"])).expect_err("refused");
        assert_eq!(bad.code, 2);
        assert!(bad.message.contains("--nope"), "{}", bad.message);
    }

    /// `--fingerprint` carries the supplied § A.3 proof token through to the
    /// parsed invocation; a valueless flag refuses exit 2 and names itself.
    #[test]
    fn a_supplied_fingerprint_lands_and_a_valueless_flag_refuses() {
        let token = "fp1.b3:0000000000000000000000000000000000000000000000000000000000000000";
        let p = Pin::parse(&argv(&["a.md", "b.md#A", "--fingerprint", token])).expect("parses");
        assert_eq!(p.fingerprint.as_deref(), Some(token));

        let bad = Pin::parse(&argv(&["a.md", "b.md#A", "--fingerprint"])).expect_err("refused");
        assert_eq!(bad.code, 2);
        assert!(bad.message.contains("--fingerprint"), "{}", bad.message);
    }

    /// A page-level pin cannot localize drift, so the grammar refuses one and says why.
    #[test]
    fn a_bare_page_ref_refuses_and_teaches_the_section_grammar() {
        let err = Pin::parse(&argv(&["a.md", "b.md"])).expect_err("refused");
        assert_eq!(err.code, 2);
        assert!(err.message.contains("needs a SECTION"), "{}", err.message);

        for bad in [["a.md", "#A"], ["a.md", "b.md#"]] {
            let err = Pin::parse(&argv(&bad)).expect_err("both parts required");
            assert!(err.message.contains("non-empty"), "{}", err.message);
        }
    }

    #[test]
    fn missing_positionals_refuse_exit_two() {
        for args in [vec!["a.md"], vec![], vec!["a.md", "b.md#A", "c.md"]] {
            let err = Pin::parse(&argv(&args)).expect_err("refused");
            assert_eq!(err.code, 2);
        }
    }

    /// `--accept` without `--refresh` is not a single-pin flag; the refusal points at the verb
    /// that takes it.
    #[test]
    fn accept_rides_refresh_only() {
        let err = Pin::parse(&argv(&["a.md", "b.md#A", "--accept"])).expect_err("refused");
        assert_eq!(err.code, 2);
        assert!(err.message.contains("--refresh"), "{}", err.message);
    }
}
