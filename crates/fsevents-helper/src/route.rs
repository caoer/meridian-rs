//! Which wire records one subscriber gets for one device event.

use crate::device::Event;
use crate::fse;
use crate::wire::{self, Node};

/// What [`records_for`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// At least one record was appended.
    Sent,
    /// The event is outside the subscription.
    Nothing,
    /// The subscription's root was deleted or renamed away: its prefix no
    /// longer names the tree, so the subscriber is dropped.
    RootGone,
}

/// `path` relative to `prefix`: `Some(b"")` for the root itself, `Some(rest)`
/// when `path` is under it by whole segments, else `None`.
#[must_use]
pub fn relative<'a>(prefix: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() || prefix.ends_with(b"/") {
        return Some(rest);
    }
    rest.strip_prefix(b"/")
}

/// True when `path_with_trailing_slash` is under a directory the kernel
/// withholds from a watcher that is not an Apple system service.
#[must_use]
pub fn ignored(path_with_trailing_slash: &[u8]) -> bool {
    [
        &b"/.Spotlight-V100/"[..],
        b"/.MobileBackups/",
        b"/Backups.backupdb/",
    ]
    .iter()
    .any(|needle| {
        path_with_trailing_slash
            .windows(needle.len())
            .any(|w| w == *needle)
    })
}

/// Whether an event the kernel flagged as lost can concern the subscriber of
/// `prefix`. The kernel gives such an event the path of a directory above its
/// object, or a path cut short, so what changed is under the parent of the
/// path given. A record without a path concerns everyone.
fn loss_reaches(prefix: &[u8], ev: &Event<'_>) -> bool {
    let mut given = ev.paths.iter().flatten().peekable();
    if given.peek().is_none() {
        return true;
    }
    given.any(|(path, _)| {
        let parent = match path.iter().rposition(|&b| b == b'/') {
            Some(slash) => &path[..slash.max(1)],
            // Not a path (the kernel's "NOPATH").
            None => return true,
        };
        relative(prefix, parent).is_some() || relative(parent, prefix).is_some()
    })
}

/// Append to `out` the records the subscriber of `prefix` gets for `ev`.
pub fn records_for(prefix: &[u8], ev: &Event<'_>, out: &mut Vec<u8>) -> Outcome {
    if ev.lost {
        if !loss_reaches(prefix, ev) {
            return Outcome::Nothing;
        }
        wire::encode(fse::DROPPED, Node::Unknown, b"", out);
        return Outcome::Sent;
    }
    let [first, second] = ev.paths;
    let gone =
        |p: &[u8]| p == prefix || prefix.strip_prefix(p).is_some_and(|r| r.starts_with(b"/"));
    match (ev.kind, first) {
        (fse::DELETE, Some((p, _))) if p == prefix => return Outcome::RootGone,
        (fse::RENAME, Some((p, _))) if gone(p) => return Outcome::RootGone,
        _ => {}
    }
    let subjects = match ev.kind {
        fse::RENAME => {
            // POSIX rename preserves node type (and EISDIR forbids a non-dir
            // from replacing a dir); XNU /dev/fsevents omits ARG_MODE on the
            // destination path, so inherit `first`'s known node kind when
            // `second` carries `Node::Unknown`.
            let second = match (first, second) {
                (Some((_, node)), Some((p, Node::Unknown))) if node != Node::Unknown => {
                    Some((p, node))
                }
                _ => second,
            };
            [first, second]
        }
        fse::EXCHANGE => [first, second],
        fse::CLONE => [second, None],
        _ => [first, None],
    };
    let mut outcome = Outcome::Nothing;
    for (path, node) in subjects.into_iter().flatten() {
        if let Some(rel) = relative(prefix, path) {
            if !wire::encode(ev.kind, node, rel, out) {
                wire::encode(fse::DROPPED, Node::Unknown, b"", out);
            }
            outcome = Outcome::Sent;
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::{Outcome, records_for, relative};
    use crate::device::Event;
    use crate::fse;
    use crate::wire::{Decoder, Node, Record};

    fn route(prefix: &str, kind: u8, a: &str, b: Option<&str>) -> (Outcome, Vec<(u8, String)>) {
        let ev = Event {
            kind,
            pid: 1,
            lost: false,
            paths: [
                Some((a.as_bytes(), Node::File)),
                b.map(|b| (b.as_bytes(), Node::File)),
            ],
        };
        let mut out = Vec::new();
        let outcome = records_for(prefix.as_bytes(), &ev, &mut out);
        let mut d = Decoder::default();
        d.push(&out);
        let recs = std::iter::from_fn(|| d.next_record())
            .map(|Record { kind, path, .. }| (kind, String::from_utf8(path).unwrap()))
            .collect();
        (outcome, recs)
    }

    #[test]
    fn a_loss_with_a_path_reaches_only_the_roots_it_can_touch() {
        let hit = |paths: [Option<&str>; 2]| {
            let ev = Event {
                kind: fse::CREATE_FILE,
                pid: 1,
                lost: true,
                paths: paths.map(|p| p.map(|p| (p.as_bytes(), Node::Unknown))),
            };
            let mut out = Vec::new();
            let sent = records_for(b"/a/b", &ev, &mut out) == Outcome::Sent;
            assert_eq!(sent, !out.is_empty());
            sent
        };
        assert!(hit([None, None]), "the kernel's own loss record");
        assert!(hit([Some("NOPATH"), None]));
        assert!(hit([Some("/"), None]));
        assert!(hit([Some("/a"), None]), "a directory above the root");
        assert!(hit([Some("/a/b/deep/dir"), None]));
        assert!(
            hit([Some("/a/bui"), None]),
            "a cut path: its parent holds the root"
        );
        assert!(
            !hit([Some("/a/build/deep"), None]),
            "a tree beside the root"
        );
        assert!(!hit([Some("/z/x/y"), None]));
        assert!(
            hit([Some("/z/x/y"), Some("/a/b/x")]),
            "a rename's other path"
        );
    }

    #[test]
    fn routing_matches_by_segment_and_drops_a_vanished_root() {
        assert_eq!(relative(b"/a/b", b"/a/bc"), None);
        assert_eq!(relative(b"/a/b", b"/a/b"), Some(&b""[..]));
        assert_eq!(relative(b"/", b"/x/y"), Some(&b"x/y"[..]));
        let (o, r) = route("/a/b", fse::CREATE_FILE, "/a/bc/x", None);
        assert_eq!((o, r), (Outcome::Nothing, vec![]));
        let (o, r) = route("/a/b", fse::RENAME, "/a/b/x.md", Some("/a/elsewhere/x.md"));
        assert_eq!((o, r), (Outcome::Sent, vec![(fse::RENAME, "x.md".into())]));
        let (o, r) = route("/a/b", fse::RENAME, "/tmp/x", Some("/a/b/d/x"));
        assert_eq!((o, r), (Outcome::Sent, vec![(fse::RENAME, "d/x".into())]));
        let (o, r) = route("/a/b", fse::CLONE, "/a/b/src", Some("/a/b/dst"));
        assert_eq!((o, r), (Outcome::Sent, vec![(fse::CLONE, "dst".into())]));
        assert_eq!(
            route("/a/b", fse::DELETE, "/a/b", None).0,
            Outcome::RootGone
        );
        assert_eq!(route("/a/b", fse::DELETE, "/a/b/x", None).0, Outcome::Sent);
        assert_eq!(
            route("/a/b", fse::RENAME, "/a", Some("/z")).0,
            Outcome::RootGone
        );
        assert_eq!(
            route("/a/b", fse::RENAME, "/a/bc", Some("/z")).0,
            Outcome::Nothing
        );
    }

    #[test]
    fn rename_propagates_source_node_to_unknown_destination() {
        let ev = Event {
            kind: fse::RENAME,
            pid: 1,
            lost: false,
            paths: [
                Some((b"/a/b/tmp.md", Node::File)),
                Some((b"/a/b/dest.md", Node::Unknown)),
            ],
        };
        let mut out = Vec::new();
        assert_eq!(records_for(b"/a/b", &ev, &mut out), Outcome::Sent);
        let mut d = Decoder::default();
        d.push(&out);
        let recs: Vec<_> = std::iter::from_fn(|| d.next_record())
            .map(|Record { kind, node, path }| (kind, node, String::from_utf8(path).unwrap()))
            .collect();
        assert_eq!(
            recs,
            vec![
                (fse::RENAME, Node::File, "tmp.md".into()),
                (fse::RENAME, Node::File, "dest.md".into()),
            ]
        );
    }
}
