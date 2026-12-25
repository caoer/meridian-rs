//! Non-refusing writing-desk warning for direct CLI writes (`put`, `new`, `rm`, `move`, `pin`).
//!
//! A workspace may declare an optional writing-desk resolver in its `<workspace>/MERIDIAN.md`
//! frontmatter:
//!
//! - `writing-desk-cmd`: argv list (YAML flow or block sequence of strings, or a scalar string
//!   split on ASCII whitespace as a fallback). `{root}` and `{path}` placeholders are substituted
//!   in every argv element before direct execution (no shell).
//! - `writing-desk-hint`: optional scalar string appended to the warning; supports `{desk}`,
//!   `{host}`, and `{path}` placeholders.
//!
//! Strictly non-refusing and fail-open: stdout and exit code are never altered, rehearsals
//! (`--dry` / `--validate`) skip the check, missing `MERIDIAN.md` or absent `writing-desk-cmd`
//! spawns nothing, and any execution fault (missing binary, non-zero exit, timeout, empty stdout)
//! stays silent.

use std::io::{Read, Write as _};
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DECLARATION_FILENAME: &str = config::mount::DECLARATION_FILENAME;
const CMD_KEY: &str = "writing-desk-cmd";
const HINT_KEY: &str = "writing-desk-hint";
const HOST_ENV: &str = "MRD_HOST";
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1500);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_GRACE: Duration = Duration::from_millis(200);
const MAX_LINE_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WritingDeskConfig {
    cmd: Vec<String>,
    hint: Option<String>,
}

/// Emit a non-refusing stderr warning when `rel_path` belongs to a different writing desk than
/// the current host. Silent on matching desk, absent config, or any resolver failure.
pub(crate) fn warn_if_wrong_desk(workspace: &Path, rel_path: &str) {
    warn_if_wrong_desk_many(workspace, &[rel_path]);
}

/// Check multiple workspace-relative paths (e.g. `mrd move`'s source and destination), loading
/// `<workspace>/MERIDIAN.md` once and deduplicating repeated paths or repeated remote desks.
pub(crate) fn warn_if_wrong_desk_many(workspace: &Path, rel_paths: &[&str]) {
    let Some(cfg) = load_config(workspace) else {
        return;
    };
    let Some(host) = current_host() else {
        return;
    };
    for warning in collect_warnings(workspace, rel_paths, &cfg, &host, DEFAULT_TIMEOUT) {
        let _ = writeln!(std::io::stderr(), "{warning}");
    }
}

fn load_config(workspace: &Path) -> Option<WritingDeskConfig> {
    let raw = std::fs::read_to_string(workspace.join(DECLARATION_FILENAME)).ok()?;
    parse_config(&raw)
}

fn collect_warnings(
    workspace: &Path,
    rel_paths: &[&str],
    cfg: &WritingDeskConfig,
    host_raw: &str,
    timeout: Duration,
) -> Vec<String> {
    let host = short_host(host_raw);
    if host.is_empty() {
        return Vec::new();
    }
    let root_str = workspace.to_string_lossy();
    let mut seen_paths: Vec<&str> = Vec::new();
    let mut warned_desks: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for &rel_path in rel_paths {
        if rel_path.is_empty() || seen_paths.contains(&rel_path) {
            continue;
        }
        seen_paths.push(rel_path);

        let argv: Vec<String> = cfg
            .cmd
            .iter()
            .map(|arg| {
                expand_placeholders(arg, &[("{root}", root_str.as_ref()), ("{path}", rel_path)])
            })
            .collect();
        let Some(raw_desk) = run_desk_cmd(&argv, timeout) else {
            continue;
        };
        let desk = short_host(&raw_desk);
        if desk.is_empty() || desk.eq_ignore_ascii_case(host) {
            continue;
        }
        let desk_key = desk.to_ascii_lowercase();
        if warned_desks.contains(&desk_key) {
            continue;
        }
        warned_desks.push(desk_key);
        warnings.push(format_warning(desk, host, rel_path, cfg.hint.as_deref()));
    }

    warnings
}

fn format_warning(desk: &str, host: &str, path: &str, hint: Option<&str>) -> String {
    let base = format!(
        "mrd: warning: writing to `{path}` on host `{host}`, but its writing desk is `{desk}`"
    );
    match hint {
        Some(raw_hint) => {
            let rendered = expand_placeholders(
                raw_hint,
                &[("{desk}", desk), ("{host}", host), ("{path}", path)],
            );
            let rendered = rendered.trim();
            if rendered.is_empty() {
                base
            } else {
                format!("{base} — {rendered}")
            }
        }
        None => base,
    }
}

/// Normalize a hostname to its trimmed short form (before the first `.`).
fn short_host(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.split_once('.') {
        Some((head, _)) => head.trim(),
        None => trimmed,
    }
}

fn current_host() -> Option<String> {
    if let Ok(overridden) = std::env::var(HOST_ENV) {
        let trimmed = overridden.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    system_hostname()
}

fn system_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid writable byte array of length `buf.len()`, and `gethostname`
    // writes at most `buf.len()` bytes into it.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = std::str::from_utf8(&buf[..len]).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Single-pass placeholder substitution so a replacement value containing another placeholder
/// token is never re-expanded.
fn expand_placeholders(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(&(needle, value)) = replacements.iter().find(|(k, _)| rest.starts_with(k)) {
            out.push_str(value);
            rest = &rest[needle.len()..];
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn kill_and_wait(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(child.id())
        && pgid > 0
    {
        // SAFETY: `child` was spawned in its own process group (`process_group(0)`) and has not
        // been reaped yet, so `-pgid` targets only `child` and any grandchildren it spawned.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_desk_cmd(argv: &[String], timeout: Duration) -> Option<String> {
    let (program, rest) = argv.split_first()?;
    if program.is_empty() {
        return None;
    }
    let mut cmd = Command::new(program);
    cmd.args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().ok()?;

    let Some(stdout) = child.stdout.take() else {
        kill_and_wait(&mut child);
        return None;
    };
    let (tx, rx) = mpsc::channel();
    if thread::Builder::new()
        .spawn(move || {
            read_and_drain_stdout(stdout, tx);
        })
        .is_err()
    {
        kill_and_wait(&mut child);
        return None;
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_and_wait(&mut child);
                    return None;
                }
                let sleep_for = (deadline - now).min(POLL_INTERVAL);
                thread::sleep(sleep_for);
            }
            Err(_) => {
                kill_and_wait(&mut child);
                return None;
            }
        }
    };

    if !status.success() {
        return None;
    }

    rx.recv_timeout(READ_GRACE).ok().flatten()
}

/// Read the first non-empty line from `reader`, send it as soon as it is complete, and keep
/// draining the pipe to EOF so the child cannot deadlock on a full pipe buffer.
fn read_and_drain_stdout<R: Read>(mut reader: R, tx: mpsc::Sender<Option<String>>) {
    let mut tx = Some(tx);
    let mut buf = [0u8; 4096];
    let mut line_buf: Vec<u8> = Vec::new();

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.is_none() {
                    continue;
                }
                for &byte in &buf[..n] {
                    if byte == b'\n' {
                        if let Some(text) = finish_line(&mut line_buf) {
                            if let Some(sender) = tx.take() {
                                let _ = sender.send(Some(text));
                            }
                            break;
                        }
                    } else if line_buf.len() < MAX_LINE_BYTES {
                        line_buf.push(byte);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }

    if let Some(sender) = tx.take() {
        let _ = sender.send(finish_line(&mut line_buf));
    }
}

fn finish_line(buf: &mut Vec<u8>) -> Option<String> {
    let text = String::from_utf8_lossy(buf).trim().to_owned();
    buf.clear();
    (!text.is_empty()).then_some(text)
}

// ---------------------------------------------------------------------------
// MERIDIAN.md frontmatter parsing
// ---------------------------------------------------------------------------

fn parse_config(raw: &str) -> Option<WritingDeskConfig> {
    let fm_block = extract_frontmatter_block(raw)?;
    if !fm_block.contains(CMD_KEY) {
        return None;
    }
    let lines: Vec<&str> = fm_block.lines().collect();
    let cmd = parse_cmd(&lines)?;
    let hint = parse_hint(fm_block, &lines);
    Some(WritingDeskConfig { cmd, hint })
}

/// Return the slice of `raw` from the opening `---` line through the closing `---` (or `...`)
/// fence line, inclusive. Returns `None` if no closed frontmatter block opens the file.
fn extract_frontmatter_block(raw: &str) -> Option<&str> {
    let body = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let first_nl = body.find('\n')?;
    let first_line = body[..first_nl].trim_end_matches('\r');
    if first_line.trim() != "---" {
        return None;
    }
    let mut offset = first_nl + 1;
    while offset < body.len() {
        let rest = &body[offset..];
        let (line, line_len) = match rest.find('\n') {
            Some(nl) => (&rest[..nl], nl + 1),
            None => (rest, rest.len()),
        };
        let stripped = line.trim_end_matches('\r');
        if !stripped.starts_with([' ', '\t']) && matches!(stripped.trim(), "---" | "...") {
            return Some(&body[..offset + line_len]);
        }
        offset += line_len;
    }
    None
}

fn find_key_line<'a>(lines: &[&'a str], key: &str) -> Option<(usize, &'a str)> {
    // Skip opening and closing fence lines (first and last lines).
    let end = lines.len().saturating_sub(1);
    for (idx, &line) in lines.iter().enumerate().take(end).skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
            continue;
        }
        if is_block_item_line(trimmed) {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        if lhs.trim().trim_matches(['"', '\'']) == key {
            return Some((idx, rhs));
        }
    }
    None
}

fn is_block_item_line(trimmed: &str) -> bool {
    trimmed == "-" || trimmed.starts_with("- ") || trimmed.starts_with("-\t")
}

fn parse_cmd(lines: &[&str]) -> Option<Vec<String>> {
    let (at, raw_rem) = find_key_line(lines, CMD_KEY)?;
    let trimmed_start = raw_rem.trim_start();
    let argv = if trimmed_start.starts_with('[') {
        let rem = strip_flow_inline_comment(trimmed_start).trim();
        let joined = join_flow_sequence(lines, at, rem);
        parse_flow_sequence(&joined)?
    } else {
        let rem = strip_scalar_inline_comment(raw_rem).trim();
        if rem.is_empty() {
            if let Some((flow_idx, flow_start)) = next_indented_flow(lines, at) {
                let joined = join_flow_sequence(lines, flow_idx, flow_start);
                parse_flow_sequence(&joined)?
            } else {
                parse_block_sequence(lines, at)
            }
        } else {
            let decoded = model::scalar::decode(rem).into_text();
            decoded
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect()
        }
    };

    if argv.first().is_some_and(|prog| !prog.is_empty()) {
        Some(argv)
    } else {
        None
    }
}

fn parse_hint(fm_block: &str, lines: &[&str]) -> Option<String> {
    let (_, raw_rem) = find_key_line(lines, HINT_KEY)?;
    let rem = raw_rem.trim();
    let value = if is_block_scalar_header(rem) {
        model::fm_value(fm_block, HINT_KEY)?
    } else {
        let cleaned = strip_scalar_inline_comment(raw_rem).trim();
        if cleaned.is_empty() {
            return None;
        }
        model::scalar::decode(cleaned).into_text()
    };
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_block_scalar_header(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    if !matches!(chars.next(), Some('|' | '>')) {
        return false;
    }
    for ch in chars {
        if ch == '#' {
            break;
        }
        if !matches!(ch, '-' | '+' | '0'..='9' | ' ' | '\t') {
            return false;
        }
    }
    true
}

fn next_indented_flow<'a>(lines: &[&'a str], at: usize) -> Option<(usize, &'a str)> {
    let end = lines.len().saturating_sub(1);
    for (idx, &line) in lines.iter().enumerate().take(end).skip(at + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) && trimmed.starts_with('[') {
            return Some((idx, strip_flow_inline_comment(trimmed).trim()));
        }
        return None;
    }
    None
}

fn join_flow_sequence(lines: &[&str], start_idx: usize, initial: &str) -> String {
    let mut joined = initial.to_owned();
    if has_closing_bracket(&joined) {
        return joined;
    }
    let end = lines.len().saturating_sub(1);
    for &line in lines.iter().take(end).skip(start_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with([' ', '\t']) && !trimmed.starts_with(']') {
            break;
        }
        joined.push(' ');
        joined.push_str(strip_flow_inline_comment(trimmed).trim());
        if has_closing_bracket(&joined) {
            break;
        }
    }
    joined
}

fn is_flow_quote_start(bytes: &[u8], i: usize) -> bool {
    i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'[' | b',')
}

fn has_closing_bracket(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (None, b'"' | b'\'') if is_flow_quote_start(bytes, i) => quote = Some(bytes[i]),
            (None, b']') => return true,
            (Some(b'"'), b'\\') => i += 1,
            (Some(b'"'), b'"') => quote = None,
            (Some(b'\''), b'\'') => {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    quote = None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Parse a YAML flow sequence (`[a, "b", 'c']`) into its decoded string elements.
fn parse_flow_sequence(input: &str) -> Option<Vec<String>> {
    let s = input.trim();
    let rest = s.strip_prefix('[')?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut items = Vec::new();

    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b']' {
            let tail = strip_flow_inline_comment(&rest[i + 1..]).trim();
            return tail.is_empty().then_some(items);
        }

        let item = match bytes[i] {
            b'"' => parse_double_quoted_token(rest, &mut i)?,
            b'\'' => parse_single_quoted_token(rest, &mut i)?,
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b',' && bytes[i] != b']' {
                    i += 1;
                }
                let raw = rest[start..i].trim();
                if raw.is_empty() {
                    return None;
                }
                raw.to_owned()
            }
        };
        items.push(item);

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        match bytes[i] {
            b',' => i += 1,
            b']' => {
                let tail = strip_flow_inline_comment(&rest[i + 1..]).trim();
                return tail.is_empty().then_some(items);
            }
            _ => return None,
        }
    }
}

fn parse_double_quoted_token(src: &str, idx: &mut usize) -> Option<String> {
    let bytes = src.as_bytes();
    let start = *idx;
    *idx += 1; // opening `"`
    while *idx < bytes.len() {
        match bytes[*idx] {
            b'\\' => *idx += 2,
            b'"' => {
                *idx += 1;
                return Some(model::scalar::decode(&src[start..*idx]).into_text());
            }
            _ => *idx += 1,
        }
    }
    None
}

fn parse_single_quoted_token(src: &str, idx: &mut usize) -> Option<String> {
    let bytes = src.as_bytes();
    let start = *idx;
    *idx += 1; // opening `'`
    while *idx < bytes.len() {
        if bytes[*idx] == b'\'' {
            if bytes.get(*idx + 1) == Some(&b'\'') {
                *idx += 2;
                continue;
            }
            *idx += 1;
            return Some(model::scalar::decode(&src[start..*idx]).into_text());
        }
        *idx += 1;
    }
    None
}

fn parse_block_sequence(lines: &[&str], at: usize) -> Vec<String> {
    let end = lines.len().saturating_sub(1);
    let mut items = Vec::new();
    let mut idx = at + 1;

    while idx < end {
        let line = lines[idx];
        idx += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with([' ', '\t']) && !is_block_item_line(trimmed) {
            break;
        }
        let Some(after_dash) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("-\t"))
            .or_else(|| (trimmed == "-").then_some(""))
        else {
            break;
        };
        let cleaned = strip_scalar_inline_comment(after_dash).trim();
        if !cleaned.is_empty() {
            items.push(model::scalar::decode(cleaned).into_text());
            continue;
        }
        // Bare `-` followed by indented scalar lines.
        let dash_indent = line.len() - line.trim_start().len();
        let mut parts = Vec::new();
        while idx < end {
            let below = lines[idx];
            let below_trimmed = below.trim();
            let below_indent = below.len() - below.trim_start().len();
            if below_trimmed.is_empty()
                || below_trimmed.starts_with('#')
                || below_indent <= dash_indent
            {
                break;
            }
            parts.push(strip_scalar_inline_comment(below_trimmed).trim());
            idx += 1;
        }
        if !parts.is_empty() {
            let joined = parts.join(" ");
            items.push(model::scalar::decode(&joined).into_text());
        }
    }

    items
}

/// Strip a trailing YAML inline comment (` # ...`) from a YAML scalar.
///
/// Only enters quote mode when the first non-whitespace byte of `s` is `'` or `"`, so apostrophes
/// inside unquoted scalars (e.g. `Don't edit here # note`) never suppress comment stripping.
fn strip_scalar_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        let quote = bytes[i];
        i += 1;
        while i < bytes.len() {
            match (quote, bytes[i]) {
                (b'"', b'\\') => i += 2,
                (b'"', b'"') => {
                    i += 1;
                    break;
                }
                (b'\'', b'\'') => {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                }
                _ => i += 1,
            }
        }
    }
    while i < bytes.len() {
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &s[..i];
        }
        i += 1;
    }
    s
}

/// Strip a trailing YAML inline comment (` # ...`) from a YAML flow-sequence fragment, opening
/// quote mode only at token boundaries (`[`, `,`, or whitespace).
fn strip_flow_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (None, b'"' | b'\'') if is_flow_quote_start(bytes, i) => quote = Some(bytes[i]),
            (None, b'#') if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                return &s[..i];
            }
            (Some(b'"'), b'\\') => i += 1,
            (Some(b'"'), b'"') => quote = None,
            (Some(b'\''), b'\'') => {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    quote = None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_flow_list_with_quotes_and_hint() {
        let md = r#"---
type: meridian-root
version: 1
name: sessions
writing-desk-cmd: [cccd, desk-of, --root, "{root}", "{path}"]
writing-desk-hint: "Switch to {desk} before editing {path}."
---

# Root
"#;
        let cfg = parse_config(md).expect("parses flow sequence");
        assert_eq!(
            cfg.cmd,
            vec!["cccd", "desk-of", "--root", "{root}", "{path}"]
        );
        assert_eq!(
            cfg.hint.as_deref(),
            Some("Switch to {desk} before editing {path}.")
        );
    }

    #[test]
    fn parse_multiline_flow_list_with_commas_and_spaces_inside_quotes() {
        let md = r#"---
type: meridian-root
version: 1
name: sessions
writing-desk-cmd: [
  "/opt/my tools/resolver",
  "desk-of",
  '--fmt',
  "{root},{path}", # inline comment
]
---
"#;
        let cfg = parse_config(md).expect("parses multiline flow sequence");
        assert_eq!(
            cfg.cmd,
            vec![
                "/opt/my tools/resolver",
                "desk-of",
                "--fmt",
                "{root},{path}"
            ]
        );
        assert_eq!(cfg.hint, None);
    }

    #[test]
    fn parse_block_list_and_block_scalar_hint() {
        let md = r#"---
type: meridian-root
version: 1
name: sessions
writing-desk-cmd:
  - cccd
  - desk-of
  - --root
  - "{root}"
  - '{path}'
writing-desk-hint: >
  Write from {desk}
  (currently on {host}).
---
"#;
        let cfg = parse_config(md).expect("parses block sequence");
        assert_eq!(
            cfg.cmd,
            vec!["cccd", "desk-of", "--root", "{root}", "{path}"]
        );
        assert_eq!(
            cfg.hint.as_deref(),
            Some("Write from {desk} (currently on {host}).")
        );
    }

    #[test]
    fn parse_scalar_cmd_fallback() {
        let md = "---\ntype: meridian-root\nversion: 1\nname: ws\nwriting-desk-cmd: \"resolver --root {root} {path}\"\n---\n";
        let cfg = parse_config(md).expect("parses scalar cmd");
        assert_eq!(cfg.cmd, vec!["resolver", "--root", "{root}", "{path}"]);

        let bare = "---\nwriting-desk-cmd: resolver --root {root} {path} # comment\n---\n";
        let cfg_bare = parse_config(bare).expect("parses bare scalar cmd");
        assert_eq!(cfg_bare.cmd, vec!["resolver", "--root", "{root}", "{path}"]);
    }

    #[test]
    fn parse_absent_or_empty_cmd_returns_none() {
        assert!(parse_config("# no frontmatter\n").is_none());
        assert!(parse_config("---\ntype: meridian-root\nversion: 1\nname: ws\n---\n").is_none());
        assert!(parse_config("---\nwriting-desk-cmd: []\n---\n").is_none());
        assert!(parse_config("---\nwriting-desk-cmd:\n---\n").is_none());
    }

    #[test]
    fn meridian_root_declaration_accepts_writing_desk_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let md = r#"---
type: meridian-root
version: 1
name: test-root
writing-desk-cmd: [cccd, desk-of, --root, "{root}", "{path}"]
writing-desk-hint: "Use {desk} instead of {host}."
---

# test-root
"#;
        std::fs::write(tmp.path().join("MERIDIAN.md"), md).expect("write MERIDIAN.md");

        let Ok(decl) = config::mount::read_root_declaration(tmp.path()) else {
            panic!("read_root_declaration must accept writing-desk keys");
        };
        assert_eq!(decl.name, "test-root");

        let cfg = load_config(tmp.path()).expect("load_config parses writing-desk keys");
        assert_eq!(
            cfg.cmd,
            vec!["cccd", "desk-of", "--root", "{root}", "{path}"]
        );
    }

    #[test]
    fn apostrophes_in_plain_scalars_and_flow_items_keep_comment_stripping() {
        let md = r"---
type: meridian-root
version: 1
name: sessions
writing-desk-cmd: [don't, foo] # maintainer note
writing-desk-hint: Don't edit here # drop this comment
---
";
        let cfg = parse_config(md).expect("parses flow sequence with mid-word apostrophe");
        assert_eq!(cfg.cmd, vec!["don't", "foo"]);
        assert_eq!(cfg.hint.as_deref(), Some("Don't edit here"));

        let md_plain_leading_quote = r"---
writing-desk-cmd: echo
writing-desk-hint: use 'desk' # drop this too
---
";
        let cfg2 = parse_config(md_plain_leading_quote).expect("parses plain hint");
        assert_eq!(cfg2.hint.as_deref(), Some("use 'desk'"));

        let md_quoted_hash = r#"---
writing-desk-cmd: ['it''s', "a # b"] # drop trailing
writing-desk-hint: "Don't # keep this" # drop trailing
---
"#;
        let cfg3 = parse_config(md_quoted_hash).expect("parses quoted hash");
        assert_eq!(cfg3.cmd, vec!["it's", "a # b"]);
        assert_eq!(cfg3.hint.as_deref(), Some("Don't # keep this"));
    }

    #[test]
    fn placeholder_substitution_is_single_pass() {
        let out = expand_placeholders(
            "--root={root} --path={path}",
            &[("{root}", "/tmp/{path}/ws"), ("{path}", "notes/a.md")],
        );
        assert_eq!(out, "--root=/tmp/{path}/ws --path=notes/a.md");
    }

    #[test]
    fn short_host_normalization() {
        assert_eq!(short_host("zmax"), "zmax");
        assert_eq!(short_host("  zmax.local \n"), "zmax");
        assert_eq!(
            short_host("devstation-lax-1.tailnet.ts.net"),
            "devstation-lax-1"
        );
        assert_eq!(short_host("   "), "");
    }

    #[test]
    fn matching_desk_is_silent_and_mismatched_desk_warns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "printf '\\n  zmax.local \\nignored\\n'".to_owned(),
            ],
            hint: Some("Write from {desk} instead of {host} for {path}.".to_owned()),
        };

        let same = collect_warnings(
            tmp.path(),
            &["notes/a.md"],
            &cfg,
            "ZMAX.lan",
            DEFAULT_TIMEOUT,
        );
        assert!(same.is_empty(), "matching desk must be silent: {same:?}");

        let diff = collect_warnings(
            tmp.path(),
            &["notes/a.md"],
            &cfg,
            "devstation-lax-1.tailnet.ts.net",
            DEFAULT_TIMEOUT,
        );
        assert_eq!(diff.len(), 1);
        assert_eq!(
            diff[0],
            "mrd: warning: writing to `notes/a.md` on host `devstation-lax-1`, but its writing desk is `zmax` — Write from zmax instead of devstation-lax-1 for notes/a.md."
        );
    }

    #[test]
    fn deduplicates_identical_paths_and_same_remote_desk_on_move() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Both paths resolve to `zmax` -> only 1 warning.
        let same_desk_cfg = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "echo zmax".to_owned(),
            ],
            hint: None,
        };
        let warnings = collect_warnings(
            tmp.path(),
            &["a.md", "b.md", "a.md"],
            &same_desk_cfg,
            "devstation-lax-1",
            DEFAULT_TIMEOUT,
        );
        assert_eq!(
            warnings.len(),
            1,
            "same remote desk should deduplicate: {warnings:?}"
        );

        // Distinct remote desks (`zmax` and `devstation-nyc-1`) -> 2 warnings.
        let split_desk_cfg = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "case \"$1\" in a.md) echo zmax ;; *) echo devstation-nyc-1 ;; esac".to_owned(),
                "_".to_owned(),
                "{path}".to_owned(),
            ],
            hint: None,
        };
        let two = collect_warnings(
            tmp.path(),
            &["a.md", "b.md"],
            &split_desk_cfg,
            "devstation-lax-1",
            DEFAULT_TIMEOUT,
        );
        assert_eq!(
            two.len(),
            2,
            "distinct remote desks should both warn: {two:?}"
        );
        assert!(two[0].contains("`zmax`"), "{two:?}");
        assert!(two[1].contains("`devstation-nyc-1`"), "{two:?}");
    }

    #[test]
    fn fail_open_on_missing_binary_nonzero_exit_empty_output_and_timeout() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let missing = WritingDeskConfig {
            cmd: vec!["/definitely/not/a/real/binary-mrd-test".to_owned()],
            hint: None,
        };
        assert_eq!(
            collect_warnings(tmp.path(), &["a.md"], &missing, "lax", DEFAULT_TIMEOUT),
            Vec::<String>::new(),
        );

        let nonzero = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "echo zmax; exit 1".to_owned(),
            ],
            hint: None,
        };
        assert_eq!(
            collect_warnings(tmp.path(), &["a.md"], &nonzero, "lax", DEFAULT_TIMEOUT),
            Vec::<String>::new(),
        );

        let empty = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "printf '  \\n'".to_owned(),
            ],
            hint: None,
        };
        assert_eq!(
            collect_warnings(tmp.path(), &["a.md"], &empty, "lax", DEFAULT_TIMEOUT),
            Vec::<String>::new(),
        );

        let slow = WritingDeskConfig {
            cmd: vec!["/bin/sh".to_owned(), "-c".to_owned(), "sleep 5".to_owned()],
            hint: None,
        };
        let started = Instant::now();
        let timed_out = collect_warnings(
            tmp.path(),
            &["a.md"],
            &slow,
            "lax",
            Duration::from_millis(120),
        );
        assert!(timed_out.is_empty(), "timeout must fail open silently");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must bound execution tightly (including grandchildren), took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn large_stdout_does_not_deadlock_pipe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Emit `zmax\n` followed by >128 KiB of noise to exceed OS pipe buffers.
        let noisy = WritingDeskConfig {
            cmd: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "printf 'zmax\\n'; dd if=/dev/zero bs=4096 count=40 2>/dev/null | tr '\\0' 'x'"
                    .to_owned(),
            ],
            hint: None,
        };
        let warnings = collect_warnings(tmp.path(), &["a.md"], &noisy, "lax", DEFAULT_TIMEOUT);
        assert_eq!(
            warnings.len(),
            1,
            "noisy stdout should still resolve cleanly: {warnings:?}"
        );
        assert!(warnings[0].contains("`zmax`"), "{warnings:?}");
    }
}
