//! A heading's own block id — wire-contract § A.3, "The heading's own block id
//! stays", and its only owner.
//!
//! Own-line `^id` lines flush under a heading line (no blank line between them
//! and the heading, nor between each other) are the heading's address: the id a
//! pin reads as the heading's. They sit inside the section's content span, yet
//! they are not its content. Three readers apply this one rule over raw bytes:
//! the `replace_section` lowering, the `check_write` candidate rebuild, and the
//! def check's emptiness test.

/// The id an own-line block anchor line carries: the line, with ASCII blanks
/// (space, tab, CR, LF — the set the anchor scan accepts) trimmed, is `^id`
/// with `id` non-empty ASCII alphanumerics and `-`. `line` may carry its
/// terminator.
#[must_use]
pub fn own_line_anchor_id(line: &str) -> Option<&str> {
    let rest = line
        .trim_matches([' ', '\t', '\r', '\n'])
        .strip_prefix('^')?;
    (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then_some(rest)
}

/// The heading's own ids in `raw[content_start..content_end]` — `content_start`
/// is the byte after the heading line's terminator — and the offset just past
/// their run (`content_start` when the heading carries none). The run is the
/// own-line anchor lines flush at `content_start`; the first line that is not
/// one, a blank line included, ends it.
#[must_use]
pub fn heading_anchor_run(
    raw: &str,
    content_start: usize,
    content_end: usize,
) -> (usize, Vec<&str>) {
    let mut at = content_start;
    let mut ids = Vec::new();
    for line in raw[content_start..content_end].split_inclusive('\n') {
        let Some(id) = own_line_anchor_id(line) else {
            break;
        };
        ids.push(id);
        at += line.len();
    }
    (at, ids)
}

/// `payload` with its echo of the heading's own `ids` dropped: over the leading
/// run of own-line anchor lines (blank lines among them included), each line
/// whose id is in `ids` goes, in any order and any subset; every other line of
/// the run stays as body. The run ends at the first line that is neither blank
/// nor an own-line anchor; nothing past it is touched.
#[must_use]
pub fn strip_heading_anchor_echo(payload: &str, ids: &[&str]) -> String {
    let mut out = String::with_capacity(payload.len());
    let mut lines = payload.split_inclusive('\n');
    for line in lines.by_ref() {
        if line.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        match own_line_anchor_id(line) {
            Some(id) if ids.contains(&id) => {}
            Some(_) => out.push_str(line),
            None => {
                out.push_str(line);
                break;
            }
        }
    }
    out.extend(lines);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_stops_at_a_blank_line_or_a_non_anchor_line() {
        let raw = "## S\n^a\n^b\n\n^c\nbody\n";
        assert_eq!(heading_anchor_run(raw, 5, raw.len()), (11, vec!["a", "b"]));
        let raw = "## S\n\n^a\n";
        assert_eq!(heading_anchor_run(raw, 5, raw.len()), (5, vec![]));
        let raw = "## S\n^a";
        assert_eq!(heading_anchor_run(raw, 5, raw.len()), (7, vec!["a"]));
    }

    #[test]
    fn only_ascii_blanks_surround_an_own_line_anchor() {
        assert_eq!(own_line_anchor_id(" \t^a\r\n"), Some("a"));
        assert_eq!(own_line_anchor_id("^a\u{a0}\n"), None);
        assert_eq!(own_line_anchor_id("\u{3000}^a\n"), None);
    }

    #[test]
    fn echo_strip_drops_kept_ids_in_any_order_or_subset() {
        let ids = ["a", "b"];
        for (payload, want) in [
            ("^a\n^b\n\nbody\n", "\nbody\n"),
            ("^b\n\nbody\n", "\nbody\n"),
            ("^b\n^a\n\nbody\n", "\nbody\n"),
            ("^a\n\n^b\n\nbody\n", "\n\nbody\n"),
            ("^other\n^a\nbody\n^b\n", "^other\nbody\n^b\n"),
            ("body\n^a\n", "body\n^a\n"),
        ] {
            assert_eq!(
                strip_heading_anchor_echo(payload, &ids),
                want,
                "{payload:?}"
            );
        }
    }
}
