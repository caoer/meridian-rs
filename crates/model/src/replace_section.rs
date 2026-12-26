//! The `replace_section` lowering of a heading section — wire-contract § A.3
//! (containment law, splice hygiene, the heading's own block id) — and its
//! only owner. The splice (`wire_serve::plan`) and the `check_write`
//! candidate (`policy::defs::rebuild`) both build the section's new content
//! bytes here, so the pre-flight judges the bytes the splice commits.

use std::ops::Range;

use crate::heading_anchor::{heading_anchor_run, strip_heading_anchor_echo};

/// Payload edge normalization (§ A.3 hygiene: boundaries are the engine's,
/// interior bytes the caller's): leading blank lines dropped, trailing
/// whitespace collapsed to one terminator. Empty in, empty out.
#[must_use]
pub fn normalize_payload(body: &str) -> String {
    let mut s = body;
    while let Some(nl) = s.find('\n') {
        if s[..nl].trim().is_empty() {
            s = &s[nl + 1..];
        } else {
            break;
        }
    }
    let s = s.trim_end();
    if s.is_empty() {
        String::new()
    } else {
        format!("{s}\n")
    }
}

/// One payload heading as the dialect parse sees it (ATX only; `#`-lines
/// inside fences are fence content and never reach here — the containment
/// law's "judged on the PARSED payload, never line-regex").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadHeading {
    /// 1-based line in the caller's own payload — refusals speak the caller's
    /// coordinates, so this is computed on the original body.
    pub line: usize,
    pub level: u32,
    pub text: String,
}

/// The payload's headings, in order.
pub fn payload_headings(body: &str) -> impl Iterator<Item = PayloadHeading> + '_ {
    syntax::parse(body).into_iter().filter_map(move |n| {
        if let syntax::DialectKind::Heading { level, text } = n.kind {
            Some(PayloadHeading {
                line: 1 + body[..n.span.start].matches('\n').count(),
                level: u32::from(level),
                text,
            })
        } else {
            None
        }
    })
}

/// A payload heading at or above the target's level: the payload cannot nest
/// under the target, and the write refuses whole (`payload_escapes_section`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadEscape {
    pub heading: PayloadHeading,
    /// The heading carries the target's own level and raw title: it would
    /// mint a duplicate sibling.
    pub own_name: bool,
}

/// The containment gate and the first-line address echo for a payload aimed
/// at a heading of `level` whose raw heading text is `title`. Returns the
/// body to compose — the original, or its remainder after a first line that
/// repeats the target's own heading (same level, same raw text).
///
/// # Errors
/// The first payload heading at or above `level`, other than that echo.
pub fn contain_payload<'b>(
    level: u32,
    title: &str,
    body: &'b str,
) -> Result<&'b str, PayloadEscape> {
    let mut echo = false;
    for h in payload_headings(body) {
        let own_name = h.level == level && h.text == title;
        if own_name && h.line == 1 {
            echo = true;
            continue;
        }
        if h.level <= level {
            return Err(PayloadEscape {
                heading: h,
                own_name,
            });
        }
    }
    Ok(if echo {
        body.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        body
    })
}

/// The new content bytes for `raw[content]`, a heading section's content span
/// (heading line excluded, subtree included), from a contained `body`.
///
/// Own-line `^id` lines flush under the heading are its address: kept
/// byte-exact, with their echo in the payload's leading run of anchor lines
/// dropped. The payload composes after one blank line under the heading (or
/// its ids), ends with one blank line before a following heading and a bare
/// terminator at end of file; an empty payload keeps the boundary blank
/// alone.
#[must_use]
pub fn compose_content(raw: &str, content: Range<usize>, body: &str) -> String {
    let (cs, e) = (content.start, content.end);
    let bytes = raw.as_bytes();
    let (kept, ids) = heading_anchor_run(raw, cs, e);
    let mut payload = normalize_payload(body);
    if !ids.is_empty() {
        payload = normalize_payload(&strip_heading_anchor_echo(&payload, &ids));
    }
    let mut text = String::with_capacity(kept - cs + payload.len() + 3);
    // A bare, unterminated heading line needs its own terminator first.
    if cs == e && cs > 0 && bytes[cs - 1] != b'\n' {
        text.push('\n');
    }
    text.push_str(&raw[cs..kept]);
    if kept > cs && !text.ends_with('\n') {
        text.push('\n');
    }
    if !payload.is_empty() {
        text.push('\n');
        text.push_str(&payload);
    }
    if e < bytes.len() {
        text.push('\n');
    }
    text
}

/// [`contain_payload`] then [`compose_content`]: the whole lowering of
/// `replace_section(body)` on a heading section of `level` and raw heading
/// text `title`, whose content span is `raw[content]`.
///
/// # Errors
/// [`PayloadEscape`] from the containment gate.
pub fn replace_section_content(
    raw: &str,
    content: Range<usize>,
    level: u32,
    title: &str,
    body: &str,
) -> Result<String, PayloadEscape> {
    let body = contain_payload(level, title, body)?;
    Ok(compose_content(raw, content, body))
}
