//! meridian-rs patch: which stream events reach a watched path, apart from the
//! FSEvents backend so that it compiles and is tested on every platform.

use std::path::Path;

/// Whether an event on `path` concerns the watch on `watched`. An ordinary
/// event does when it is on `watched`, on its direct child, or, for a
/// `recursive` watch, anywhere under it. A `rescan` of a directory above
/// `watched` does too: events folded upward, or dropped, are reported on the
/// ancestor, and upstream discards them there.
pub fn reaches(watched: &Path, recursive: bool, path: &Path, rescan: bool) -> bool {
    let under = path.starts_with(watched)
        && (recursive || path == watched || path.parent() == Some(watched));
    under || (rescan && watched.starts_with(path))
}
