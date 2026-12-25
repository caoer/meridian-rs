//! The in-process move door (`docs/move.md` §8–§9): the one composed
//! multi-file write — planned before the write flock and brought current under
//! it, one atomic replace per referring page, the rename last — beside `create` and `remove`, which the
//! preset lane already calls in-process. Never a wire op
//! (`docs/wire-contract.md` §16).
//!
//! The order is the crash law (`move.md` §9): every referring page is
//! rewritten first, the rename of OLD is the last act, so a crash anywhere
//! leaves a tree the same command converges from.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use query::relocate::{self as planner, FileRewrite, LinkCensus, MovePlan, MoveSpec};
use wire::{ErrorBody, ErrorCode, Path};

use crate::write::{
    acquire_write_lock_within, io_refusal, io_to_wire, path_confined, referential_files,
    stored_form_guard_lazy,
};

/// The caller's request, already through the CLI's own admission (`[root:]path`
/// peeled, the §1 path law at exit 2).
#[derive(Debug, Clone)]
pub struct RelocateArgs {
    /// OLD — a file or directory of the root.
    pub old: Path,
    /// NEW — a full path, or the into-form: a trailing `/` lands OLD under it.
    pub new: Path,
    /// Prefixes never written (`--immutable`).
    pub immutable: Vec<String>,
    /// The names this root answers to (declared name, bound alias).
    pub root_names: Vec<String>,
    pub dry: bool,
}

/// The plan, and — after a real run — what the disk reads back.
#[derive(Debug, Clone)]
pub struct RelocateOutcome {
    pub old: String,
    pub new: String,
    pub is_dir: bool,
    pub plan: MovePlan,
    /// Files under OLD that move with it but are not corpus members
    /// (non-markdown, or outside the hash domain): moved, never rewritten toward.
    pub moved_outside_domain: usize,
    /// The census re-read from disk after the write; `None` on a dry run or a
    /// plan the ambiguity class refused.
    pub read_back: Option<LinkCensus>,
    pub applied: bool,
    pub dry: bool,
}

/// Plans made before the door gives up on a corpus that keeps moving in a way
/// a plan cannot absorb (`move.md` §8).
const MAX_MOVE_ATTEMPTS: usize = 4;

/// Changed members read and planned again under the write lock; past it the
/// lock is released and the plan is made again off it.
const MAX_DRIFT_FILES: usize = 64;

/// How long the landing waits for another writer's hold to end.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Move OLD to NEW and rewrite every reference the plan names.
///
/// # Errors
/// `bad_path` (an unconfined spelling, NEW occupied or inside OLD, OLD and NEW
/// equal, OLD or NEW under an immutable prefix), `file_not_found` (OLD absent),
/// `workspace_busy` (another writer kept the flock, or the corpus kept moving
/// under the plan), `bad_request` (a rewrite would land an agent-plane
/// address), or an I/O failure. A plan the ambiguity class refuses is returned
/// as an outcome with `applied: false` and the pairs in `plan.ambiguous` — the
/// plan IS the refusal's payload; the door writes nothing for it.
pub fn relocate(
    root: &fs::WorkspaceRoot,
    args: &RelocateArgs,
) -> Result<RelocateOutcome, Box<ErrorBody>> {
    relocate_inner(root, args, &mut |_| {})
}

/// The moments another writer can land in, which the tests stand at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// A plan is made and staged; the write lock is not taken yet.
    Planned,
    /// Under the lock, the plan is current and nothing has landed.
    Landing,
    /// Every rewrite has landed; OLD is about to be renamed.
    Renaming,
    /// OLD is at NEW; the read-back has not run.
    Renamed,
}

/// [`relocate`], calling `at` at every [`Step`].
fn relocate_inner(
    root: &fs::WorkspaceRoot,
    args: &RelocateArgs,
    at: &mut dyn FnMut(Step),
) -> Result<RelocateOutcome, Box<ErrorBody>> {
    let ops = Operands::admit(root, args)?;
    let spec = MoveSpec {
        old: ops.old.clone(),
        new: ops.new.clone(),
        is_dir: ops.is_dir,
        immutable: args
            .immutable
            .iter()
            .map(|p| p.trim_end_matches('/').to_owned())
            .collect(),
        root_names: args.root_names.clone(),
    };
    if args.dry {
        let (index, docs, _unserved) = fs::build_corpus(referential_files(root)?);
        let canvases = canvas_carriers(root, &fs::Listings::none())?;
        return ops.unapplied(planner::plan(&index, &docs, &canvases, &spec), true);
    }

    let mut world = World::new();
    for _ in 0..MAX_MOVE_ATTEMPTS {
        world.settle(root)?;
        let canvases = world.canvases(root)?;
        let planning = timing::phase("move.plan");
        let mut prepared = planner::prepare(&world.at.index, &world.at.docs, &canvases, &spec);
        if !prepared.plan.ambiguous.is_empty() {
            return ops.unapplied(prepared.plan, false);
        }
        let staged = Staged::of(root, &prepared.plan, &world.at.docs, &canvases)?;
        planning.stop();
        at(Step::Planned);

        let flock = acquire_write_lock_within(root, LOCK_WAIT)?;
        ops.check(root)?;
        let plan = (&mut prepared, &canvases);
        let landed = land(root, &ops, &spec, &mut world, plan, staged, at)?;
        drop(flock);
        let Some(landed) = landed else { continue };

        let census = timing::phase("move.census");
        // A plan the lock found current is the receipt; one it brought current
        // is made again whole, over the corpus the lock saw.
        let plan = if landed.current {
            prepared.plan
        } else {
            planner::plan(&world.at.index, &world.at.docs, &canvases, &spec)
        };
        let read_back = landed.read.census(
            &world.at,
            &ops,
            &plan,
            &canvas_carriers(root, &world.cache.kept_listings().open(root))
                .map_err(|e| ops.moved_but(&e))?,
        );
        census.stop();
        return Ok(RelocateOutcome {
            old: ops.old,
            new: ops.new,
            is_dir: ops.is_dir,
            moved_outside_domain: landed.on_disk.saturating_sub(plan.renames.len()),
            plan,
            read_back: Some(read_back),
            applied: true,
            dry: false,
        });
    }

    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
    busy.message = Some(format!(
        "the corpus kept moving across {MAX_MOVE_ATTEMPTS} plans of this move — transient, retry. \
         Nothing was moved."
    ));
    Err(Box::new(busy))
}

/// OLD and NEW as the door resolved them.
struct Operands {
    old: String,
    new: String,
    is_dir: bool,
    old_abs: PathBuf,
    new_abs: PathBuf,
}

impl Operands {
    /// Resolve the into-form and refuse every path-level case (`move.md` §2).
    fn admit(root: &fs::WorkspaceRoot, args: &RelocateArgs) -> Result<Self, Box<ErrorBody>> {
        let old = args.old.0.trim_end_matches('/').to_owned();
        let into = args.new.0.ends_with('/');
        let new_spelled = args.new.0.trim_end_matches('/').to_owned();
        path_confined(root, &Path(old.clone()))?;
        path_confined(root, &Path(new_spelled.clone()))?;

        let old_abs = root.0.join(&old);
        let is_dir = kind_of(&old, &old_abs)?.is_dir();
        check_old_spelling(root, &old)?;

        let new = if into || root.0.join(&new_spelled).is_dir() {
            let base = old.rsplit('/').next().unwrap_or(&old);
            format!("{new_spelled}/{base}")
        } else {
            new_spelled
        };
        if new == old {
            return Err(bad_path(
                &new,
                format!("{old} and {new} are the same path. Nothing was moved."),
            ));
        }
        if is_dir && planner::under_prefix(&old, &new) {
            return Err(bad_path(
                &new,
                format!(
                    "{new} lies inside {old} — a directory cannot move into itself. Nothing was \
                     moved."
                ),
            ));
        }
        let new_abs = root.0.join(&new);
        let ops = Operands {
            old,
            new,
            is_dir,
            old_abs,
            new_abs,
        };
        ops.check(root)?;
        for prefix in &args.immutable {
            for (which, path) in [("OLD", &ops.old), ("NEW", &ops.new)] {
                if planner::under_prefix(prefix, path) {
                    return Err(bad_path(
                        path,
                        format!(
                            "{which} {path} lies under the immutable prefix {prefix} — a move \
                             into, out of, or across a frozen tree is a write to it. Nothing was \
                             moved."
                        ),
                    ));
                }
            }
        }
        Ok(ops)
    }

    /// The operand facts another writer can change: OLD is still what it was
    /// (and still reached at its on-disk spelling with no symlinked ancestor),
    /// NEW is still free. Asked again under the write lock.
    fn check(&self, root: &fs::WorkspaceRoot) -> Result<(), Box<ErrorBody>> {
        if kind_of(&self.old, &self.old_abs)?.is_dir() != self.is_dir {
            return Err(bad_path(
                &self.old,
                format!(
                    "{} stopped being a {} while the move was planned. Nothing was moved.",
                    self.old,
                    if self.is_dir { "directory" } else { "file" }
                ),
            ));
        }
        check_old_spelling(root, &self.old)?;
        match std::fs::symlink_metadata(&self.new_abs) {
            Ok(_) => Err(bad_path(
                &self.new,
                format!(
                    "{} is occupied — the destination of a move must not exist. Nothing was moved.",
                    self.new
                ),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Err(bad_path(
                &self.new,
                format!(
                    "{} lies below a file — only a directory can hold it. Nothing was moved.",
                    self.new
                ),
            )),
            Err(e) => Err(io_to_wire(&e)),
        }
    }

    /// NEW was free when the landing began and is not at the rename: a writer
    /// outside the lock put something there, and it stays.
    fn taken_while_landing(&self, rewritten: usize) -> Box<ErrorBody> {
        bad_path(
            &self.new,
            if rewritten == 0 {
                format!(
                    "{} is occupied — it was taken while the move was landing. Nothing was moved.",
                    self.new
                )
            } else {
                format!(
                    "{new} is occupied — it was taken while the move was landing. {old} is not \
                     renamed, and {rewritten} file(s) that named it already name {new}. Move what \
                     is at {new} away and run the same move again to finish it.",
                    new = self.new,
                    old = self.old
                )
            },
        )
    }

    /// A failure after the rename: the move stands, and the caller must not run
    /// it again.
    fn moved_but(&self, e: &ErrorBody) -> Box<ErrorBody> {
        let why = e.cause.as_deref().or(e.message.as_deref());
        io_refusal(format!(
            "{} was moved to {} and every reference is rewritten; only the check after the move \
             failed ({}). Do not run the move again",
            self.old,
            self.new,
            why.unwrap_or("no reason given")
        ))
    }

    /// The path the corpus walk finds the moved file or directory at: NEW with
    /// every symlinked directory above it resolved. The walk follows none, so
    /// behind one this is not NEW, and a link that names NEW dangles. `None`
    /// when the walk has no name for it.
    fn landed_at(&self, root: &fs::WorkspaceRoot) -> std::io::Result<Option<String>> {
        let (Some(parent), Some(name)) = (self.new_abs.parent(), self.new_abs.file_name()) else {
            return Ok(None);
        };
        let real = parent.canonicalize()?.join(name);
        Ok(real
            .strip_prefix(root.0.canonicalize()?)
            .ok()
            .and_then(|rel| rel.to_str())
            .map(str::to_owned))
    }

    /// The outcome that wrote nothing: a dry run, or a refused plan.
    fn unapplied(self, plan: MovePlan, dry: bool) -> Result<RelocateOutcome, Box<ErrorBody>> {
        let on_disk = self.count(&self.old_abs)?;
        Ok(RelocateOutcome {
            moved_outside_domain: on_disk.saturating_sub(plan.renames.len()),
            old: self.old,
            new: self.new,
            is_dir: self.is_dir,
            plan,
            read_back: None,
            applied: false,
            dry,
        })
    }

    /// How many files the move carries, counted where they are now.
    fn count(&self, at: &FsPath) -> Result<usize, Box<ErrorBody>> {
        if self.is_dir {
            count_files(at).map_err(|e| io_to_wire(&e))
        } else {
            Ok(1)
        }
    }
}

/// The corpus as this process holds it, brought current by one stat sweep and
/// the bytes of what moved ([`fs::DomainCache`], [`fs::update_corpus`]).
struct World {
    cache: fs::DomainCache,
    at: fs::CorpusUpdate,
}

impl World {
    fn new() -> Self {
        World {
            cache: fs::DomainCache::new(),
            at: fs::CorpusUpdate {
                index: Arc::default(),
                docs: model::Docs::new(),
                unserved: std::collections::BTreeMap::new(),
                leaves: model::Leaves::new(),
                root: model::MerkleRoot(String::new()),
                parsed: 0,
                indexed: 0,
                touched: Vec::new(),
            },
        }
    }

    /// The members that moved since this corpus was current, and the fold they
    /// lead to. One stat sweep; a member another writer takes away under it is
    /// one that moved.
    fn moves(
        &mut self,
        root: &fs::WorkspaceRoot,
    ) -> Result<(model::MerkleRoot, Vec<fs::LeafMove>), Box<ErrorBody>> {
        let fold = self
            .cache
            .moving_root(root)
            .map_err(|e| io_refusal(e.to_string()))?;
        let moves = self
            .cache
            .leaf_delta_plan(Some(&self.at.root), &self.at.leaves)
            .into_moves(&self.at.leaves);
        Ok((fold, moves))
    }

    /// The canvas carriers of the tree the last [`Self::moves`] walked, read
    /// now.
    fn canvases(&self, root: &fs::WorkspaceRoot) -> Result<planner::Canvases, Box<ErrorBody>> {
        Ok(fs::canvas::canvas_files_at(root, &self.cache)
            .map_err(|e| io_refusal(e.to_string()))?
            .into_iter()
            .collect())
    }

    /// Read `moves` in; answers the corpus as it was before them.
    fn absorb(
        &mut self,
        root: &fs::WorkspaceRoot,
        fold: &model::MerkleRoot,
        moves: &[fs::LeafMove],
    ) -> Result<fs::CorpusUpdate, Box<ErrorBody>> {
        let prior = fs::CorpusPrior {
            docs: &self.at.docs,
            unserved: &self.at.unserved,
            leaves: &self.at.leaves,
            // The first pass builds the index once, over the finished map.
            index: (!self.at.leaves.is_empty()).then_some(&self.at.index),
        };
        let next = fs::update_corpus(root, &prior, moves, Some(fold))
            .map_err(|e| io_refusal(e.to_string()))?;
        Ok(std::mem::replace(&mut self.at, next))
    }

    /// Catch up until a pass finds few members moved, so the sweep under the
    /// lock has as little as possible left to read. A corpus that never settles
    /// is planned as it stands; the lock's own bound answers for it.
    fn settle(&mut self, root: &fs::WorkspaceRoot) -> Result<(), Box<ErrorBody>> {
        for _ in 0..MAX_MOVE_ATTEMPTS {
            let phase = timing::phase("move.world");
            let (fold, moves) = self.moves(root)?;
            if !moves.is_empty() {
                self.absorb(root, &fold, &moves)?;
            }
            phase.stop();
            if moves.len() <= MAX_DRIFT_FILES {
                break;
            }
        }
        Ok(())
    }
}

/// Every rewrite of a plan, composed, guarded and staged beside its
/// destination. Nothing at a destination has changed; dropping it removes the
/// staged files.
struct Staged {
    pages: Vec<(String, fs::StagedReplace)>,
    /// A canvas carries no document to seal: its bytes land raw (`move.md` §4
    /// class 5).
    canvases: Vec<(String, fs::StagedReplace)>,
}

impl Staged {
    fn of(
        root: &fs::WorkspaceRoot,
        plan: &MovePlan,
        docs: &model::Docs,
        canvases: &planner::Canvases,
    ) -> Result<Self, Box<ErrorBody>> {
        let mut pages = Vec::with_capacity(plan.rewrites.len());
        for file in &plan.rewrites {
            pages.push((file.path.clone(), stage_page(root, file, docs)?));
        }
        let mut raw = Vec::with_capacity(plan.canvases.len());
        for file in &plan.canvases {
            let planned = canvases
                .get(&file.path)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .ok_or_else(|| {
                    io_refusal(format!(
                        "{} stopped reading as a canvas while the plan was being composed",
                        file.path
                    ))
                })?;
            let staged = fs::stage_replace_bytes(
                root,
                FsPath::new(&file.path),
                planned.as_bytes(),
                file.apply(planned).as_bytes(),
            )
            .map_err(|e| io_to_wire(&e))?;
            raw.push((file.path.clone(), staged));
        }
        Ok(Staged {
            pages,
            canvases: raw,
        })
    }
}

/// One page's rewrite, passed through the stored-form guard and staged against
/// the bytes its spans index.
fn stage_page(
    root: &fs::WorkspaceRoot,
    file: &FileRewrite,
    docs: &model::Docs,
) -> Result<fs::StagedReplace, Box<ErrorBody>> {
    let Some(doc) = docs.get(&file.path) else {
        return Err(io_refusal(format!(
            "{} left the corpus while the plan was being composed",
            file.path
        )));
    };
    let candidate = model::candidate_of_body(&file.path, file.apply(&doc.raw));
    stored_form_guard_lazy(Some(doc), &candidate, &Path(file.path.clone()))?;
    fs::stage_replace(
        root,
        FsPath::new(&file.path),
        doc.raw.as_bytes(),
        &candidate,
    )
    .map_err(|e| io_to_wire(&e))
}

/// What the lock's hold leaves for the receipt.
struct Landed {
    /// No member moved after the plan was made.
    current: bool,
    read: ReadBack,
    /// Files the rename carried, corpus members or not.
    on_disk: usize,
}

/// The landing, under the write lock: bring the plan current, land every
/// referring page, rename OLD last (`move.md` §9), read back what was touched.
/// `None` lands nothing: the plan has to be made again.
fn land(
    root: &fs::WorkspaceRoot,
    ops: &Operands,
    spec: &MoveSpec,
    world: &mut World,
    (prepared, canvases): (&mut planner::Prepared, &planner::Canvases),
    mut staged: Staged,
    at: &mut dyn FnMut(Step),
) -> Result<Option<Landed>, Box<ErrorBody>> {
    let verify = timing::phase("move.verify");
    let (fold, moves) = world.moves(root)?;
    if moves.len() > MAX_DRIFT_FILES {
        return Ok(None);
    }
    let current = moves.is_empty();
    if !current {
        let was = world.absorb(root, &fold, &moves)?;
        let now = &world.at;
        let Some(pages) = prepared.refresh(spec, &was.docs, &now.index, &now.docs, &now.touched)
        else {
            return Ok(None);
        };
        for (path, rewrite) in pages {
            staged.pages.retain(|(staged, _)| *staged != path);
            if let Some(file) = rewrite {
                staged
                    .pages
                    .push((path, stage_page(root, &file, &now.docs)?));
            }
        }
        staged.pages.sort_by(|a, b| a.0.cmp(&b.0));
    }
    // The sweep above compared the pages. A canvas is no corpus member: one
    // written, added or removed since the plan is a carrier it did not see.
    if world.canvases(root)? != *canvases {
        return Ok(None);
    }
    verify.stop();
    // NEW's directory is made before the first page names NEW: a move that
    // cannot have one has rewritten nothing.
    if let Some(parent) = ops.new_abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_to_wire(&e))?;
    }
    at(Step::Landing);

    let commit = timing::phase("move.commit");
    let total = staged.pages.len() + staged.canvases.len();
    let rewritten: Vec<String> = staged.pages.iter().map(|(path, _)| path.clone()).collect();
    for (landed, (path, file)) in staged.pages.into_iter().chain(staged.canvases).enumerate() {
        let Err(e) = file.commit() else { continue };
        if !fs::is_write_conflict(&e) {
            return Err(io_to_wire(&e));
        }
        if landed == 0 {
            return Ok(None);
        }
        return Err(io_refusal(format!(
            "{path} was changed by a writer outside .meridian/write.lock while the move was \
             landing: {landed} of {total} files are rewritten and {} is not renamed. Run the same \
             move again to finish it",
            ops.old
        )));
    }

    // The rename is the last act (`move.md` §9).
    at(Step::Renaming);
    fs::rename_new(&ops.old_abs, &ops.new_abs).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            ops.taken_while_landing(total)
        } else {
            io_to_wire(&e)
        }
    })?;
    at(Step::Renamed);
    for dir in [ops.old_abs.parent(), ops.new_abs.parent()]
        .into_iter()
        .flatten()
    {
        sync_dir(dir).map_err(|e| ops.moved_but(&io_to_wire(&e)))?;
    }
    let landed = Landed {
        current,
        read: ReadBack::take(root, ops, &world.at.docs, &rewritten)
            .map_err(|e| ops.moved_but(&e))?,
        on_disk: ops.count(&ops.new_abs).map_err(|e| ops.moved_but(&e))?,
    };
    commit.stop();
    Ok(Some(landed))
}

/// What the disk held, under the lock, at every path the move touched.
struct ReadBack {
    /// `(path now, path before, bytes)`: every corpus member under NEW and
    /// every rewritten page. `bytes` is `None` for a page the rename carried
    /// unchanged, whose document is the corpus's own.
    pages: Vec<(String, String, Option<Vec<u8>>)>,
}

impl ReadBack {
    fn take(
        root: &fs::WorkspaceRoot,
        ops: &Operands,
        docs: &model::Docs,
        rewritten: &[String],
    ) -> Result<Self, Box<ErrorBody>> {
        let read = |path: &str| {
            fs::read_member_nofollow(&root.0, FsPath::new(path)).map_err(|e| io_to_wire(&e))
        };
        let domain = fs::domain::Domain::load(root).map_err(|e| io_refusal(e.to_string()))?;
        let new = ops.landed_at(root).map_err(|e| io_to_wire(&e))?;
        let members = match &new {
            Some(new) => fs::hash_domain_under(root, &domain, FsPath::new(new))
                .map_err(|e| io_refusal(e.to_string()))?,
            None => Vec::new(),
        };
        let new = new.as_deref().unwrap_or(&ops.new);
        let mut pages = Vec::with_capacity(members.len() + rewritten.len());
        for member in members {
            let Some(now) = member.to_str() else { continue };
            let before = format!("{}{}", ops.old, &now[new.len()..]);
            let carried = docs.contains_key(&before) && rewritten.binary_search(&before).is_err();
            let bytes = if carried {
                None
            } else {
                let Some(bytes) = read(now)? else { continue };
                Some(bytes)
            };
            pages.push((now.to_owned(), before, bytes));
        }
        for path in rewritten {
            if planner::under_prefix(&ops.old, path) {
                continue;
            }
            if let Some(bytes) = read(path)? {
                pages.push((path.clone(), path.clone(), Some(bytes)));
            }
        }
        Ok(ReadBack { pages })
    }

    /// The census of the corpus `at`, the one the lock saw, with every page
    /// `plan` moved or rewrote (and every member at or under `ops.old`)
    /// replaced by what was read back.
    fn census(
        self,
        at: &fs::CorpusUpdate,
        ops: &Operands,
        plan: &MovePlan,
        canvases: &planner::Canvases,
    ) -> LinkCensus {
        let mut docs = at.docs.clone();
        let mut index = model::CorpusIndex::clone(&at.index);
        let mut under_old: Vec<&String> = Vec::new();
        if ops.is_dir {
            let prefix = format!("{}/", ops.old);
            for path in at.docs.keys() {
                if path.starts_with(&prefix) {
                    under_old.push(path);
                }
            }
        } else if at.docs.contains_key(&ops.old) {
            under_old.push(&ops.old);
        }
        let touched = plan
            .renames
            .iter()
            .map(|(old, _)| old)
            .chain(under_old)
            .chain(plan.rewrites.iter().map(|f| &f.path));
        for path in touched {
            if let Some(doc) = docs.remove(path) {
                index.remove(path, &doc);
            }
        }
        for (now, before, bytes) in self.pages {
            let doc = match bytes {
                None => at.docs.get(&before).cloned(),
                // Not UTF-8: a member with no links (`fs::build_corpus`).
                Some(bytes) => String::from_utf8(bytes).ok().map(|text| {
                    let nodes = syntax::parse(&text);
                    Arc::new(model::build(text, nodes))
                }),
            };
            if let Some(doc) = doc {
                index.insert_ordered(&now, &doc);
                docs.insert(now, doc);
            }
        }
        planner::link_census(&index, &docs, canvases)
    }
}

/// The `ambiguous_ref` refusal a plan with §5 pairs carries: every pair named,
/// nothing written.
#[must_use]
pub fn ambiguity_refusal(plan: &MovePlan) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::AmbiguousRef);
    let pairs: Vec<String> = plan
        .ambiguous
        .iter()
        .map(|a| {
            format!(
                "{}: [[{}]] would resolve between {}",
                a.source,
                a.linkpath,
                a.candidates.join(" and ")
            )
        })
        .collect();
    e.message = Some(format!(
        "refused: the move would leave {} bare link(s) resolving between two files of one name — \
         {}. Nothing was moved. Rename the destination, qualify those links, or move the twin \
         first.",
        pairs.len(),
        pairs.join("; ")
    ));
    Box::new(e)
}

/// The workspace's `.canvas` carriers (`move.md` §4 class 5), keyed by path.
/// A carrier the walk found but could not read fails the whole move: the door
/// is about to rewrite references, and it promises nothing it did not read.
/// `kept` spares the listing of a directory that has not moved.
fn canvas_carriers(
    root: &fs::WorkspaceRoot,
    kept: &fs::Listings,
) -> Result<planner::Canvases, Box<ErrorBody>> {
    let domain = fs::domain::Domain::load(root).map_err(|e| io_refusal(e.to_string()))?;
    Ok(fs::canvas::canvas_files_from(root, &domain, kept)
        .map_err(|e| io_refusal(e.to_string()))?
        .into_iter()
        .collect())
}

fn bad_path(path: &str, message: String) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::BadPath);
    e.path = Some(Path(path.to_owned()));
    e.message = Some(message);
    Box::new(e)
}

/// What is at OLD, itself: a symlink is not followed.
fn kind_of(old: &str, old_abs: &FsPath) -> Result<std::fs::FileType, Box<ErrorBody>> {
    match std::fs::symlink_metadata(old_abs) {
        Ok(meta) => Ok(meta.file_type()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(file_not_found(old)),
        Err(e) => Err(io_to_wire(&e)),
    }
}

/// How OLD's spelling compares to the path the corpus walk knows it by: no
/// symlinked ancestor directory and exact on-disk casing on every segment.
/// The leaf itself is never followed so a symlink leaf moves as a symlink.
enum OldSpelling {
    Exact,
    Respelled { real: String, via_symlink: bool },
    OutsideRoot,
}

/// Refuse `bad_path` when OLD crosses a symlinked directory or differs in
/// letter case from its on-disk directory entries, naming the real path when
/// it lies inside the root (`move.md` §2).
fn check_old_spelling(root: &fs::WorkspaceRoot, old: &str) -> Result<(), Box<ErrorBody>> {
    match inspect_old_spelling(root, old)? {
        OldSpelling::Exact => Ok(()),
        OldSpelling::OutsideRoot => Err(bad_path(
            old,
            format!(
                "{old} resolves outside this workspace through a symlinked directory — a move \
                 stays inside one root. Nothing was moved."
            ),
        )),
        OldSpelling::Respelled {
            real,
            via_symlink: true,
        } => Err(bad_path(
            old,
            format!(
                "{old} is reached through a symlinked directory — the corpus walk follows no \
                 symlinks and knows it as `{real}`. Respell OLD as `{real}`. Nothing was moved."
            ),
        )),
        OldSpelling::Respelled {
            real,
            via_symlink: false,
        } => Err(bad_path(
            old,
            format!(
                "{old} does not match the on-disk spelling `{real}` — the corpus knows it as \
                 `{real}`. Respell OLD as `{real}`. Nothing was moved."
            ),
        )),
    }
}

fn inspect_old_spelling(
    root: &fs::WorkspaceRoot,
    old: &str,
) -> Result<OldSpelling, Box<ErrorBody>> {
    let segments: Vec<&str> = old.split('/').collect();
    let mut cursor = root.0.clone();
    let mut exact = Vec::with_capacity(segments.len());

    for (idx, &seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        let next = cursor.join(seg);
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
            Err(e) => return Err(io_to_wire(&e)),
        };
        if !is_last {
            if meta.file_type().is_symlink() {
                return resolve_symlinked_old(root, old, segments[segments.len() - 1]);
            }
            if !meta.file_type().is_dir() {
                return Err(file_not_found(old));
            }
        }
        let on_disk = exact_entry_name(&cursor, seg, &meta).map_err(|e| io_to_wire(&e))?;
        cursor.push(&on_disk);
        exact.push(on_disk);
    }

    let real = exact.join("/");
    if real == old {
        Ok(OldSpelling::Exact)
    } else {
        Ok(OldSpelling::Respelled {
            real,
            via_symlink: false,
        })
    }
}

/// Resolve OLD when an ancestor directory is a symlink: canonicalize the
/// parent to find the real directory, verify it stays inside `root`, and read
/// each segment's on-disk spelling without following the leaf itself.
fn resolve_symlinked_old(
    root: &fs::WorkspaceRoot,
    old: &str,
    leaf: &str,
) -> Result<OldSpelling, Box<ErrorBody>> {
    let old_abs = root.0.join(old);
    let Some(parent) = old_abs.parent() else {
        return Ok(OldSpelling::OutsideRoot);
    };
    let canon_parent = match parent.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
        Err(e) => return Err(io_to_wire(&e)),
    };
    let root_canon = root.0.canonicalize().map_err(|e| io_to_wire(&e))?;
    let Ok(parent_under_root) = canon_parent.strip_prefix(&root_canon) else {
        return Ok(OldSpelling::OutsideRoot);
    };

    let mut cur = root_canon;
    let mut parts = Vec::new();
    for comp in parent_under_root.components() {
        let std::path::Component::Normal(seg) = comp else {
            return Ok(OldSpelling::OutsideRoot);
        };
        let Some(seg_str) = seg.to_str() else {
            return Ok(OldSpelling::OutsideRoot);
        };
        let meta = std::fs::symlink_metadata(cur.join(seg_str)).map_err(|e| io_to_wire(&e))?;
        let on_disk = exact_entry_name(&cur, seg_str, &meta).map_err(|e| io_to_wire(&e))?;
        cur.push(&on_disk);
        parts.push(on_disk);
    }

    let leaf_meta = match std::fs::symlink_metadata(cur.join(leaf)) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
        Err(e) => return Err(io_to_wire(&e)),
    };
    let leaf_on_disk = exact_entry_name(&cur, leaf, &leaf_meta).map_err(|e| io_to_wire(&e))?;
    parts.push(leaf_on_disk);
    Ok(OldSpelling::Respelled {
        real: parts.join("/"),
        via_symlink: true,
    })
}

/// The exact on-disk directory entry name for `seg` inside `dir`, matching
/// what `read_dir` yields to the corpus walk. On a case-sensitive directory
/// for an ASCII name, one flipped-case `lstat` proves `seg` is exact in O(1)
/// without listing `dir`.
fn exact_entry_name(dir: &FsPath, seg: &str, meta: &std::fs::Metadata) -> std::io::Result<String> {
    if seg.is_ascii() {
        let Some(flipped) = flip_first_ascii_letter(seg) else {
            return Ok(seg.to_owned());
        };
        match std::fs::symlink_metadata(dir.join(&flipped)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(seg.to_owned()),
            Ok(alt) if !same_inode(meta, &alt) => return Ok(seg.to_owned()),
            Ok(_) | Err(_) => {}
        }
    }

    let mut same_ino_ci: Option<String> = None;
    let mut same_ino_any: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == seg {
            return Ok(seg.to_owned());
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let fold_matches = name_str.eq_ignore_ascii_case(seg)
            || (!seg.is_ascii() && name_str.to_lowercase() == seg.to_lowercase());
        if (entry_ino_matches(&entry, meta) || fold_matches)
            && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| same_inode(&m, meta))
        {
            if fold_matches {
                same_ino_ci = Some(name_str.to_owned());
            } else {
                same_ino_any.push(name_str.to_owned());
            }
        }
    }
    if let Some(found) = same_ino_ci {
        return Ok(found);
    }
    if same_ino_any.len() == 1 {
        return Ok(same_ino_any.remove(0));
    }
    Ok(seg.to_owned())
}

fn flip_first_ascii_letter(s: &str) -> Option<String> {
    let mut bytes = s.as_bytes().to_vec();
    let byte = bytes.iter_mut().find(|b| b.is_ascii_alphabetic())?;
    *byte ^= 0x20;
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn entry_ino_matches(entry: &std::fs::DirEntry, target: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    entry.ino() == target.ino()
}

#[cfg(not(unix))]
fn entry_ino_matches(_entry: &std::fs::DirEntry, _target: &std::fs::Metadata) -> bool {
    false
}

fn file_not_found(path: &str) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::FileNotFound);
    e.path = Some(Path(path.to_owned()));
    e.message = Some(format!(
        "{path} does not exist in this workspace. Nothing was moved."
    ));
    Box::new(e)
}

/// Every file under `dir`, recursively — symlinks counted as files.
fn count_files(dir: &FsPath) -> std::io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            count += count_files(&entry.path())?;
        } else {
            count += 1;
        }
    }
    Ok(count)
}

fn sync_dir(dir: &FsPath) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &fs::WorkspaceRoot, rel: &str, body: &str) {
        let abs = root.0.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        // A cooperating writer's landing: temp beside, then rename.
        let tmp = abs.with_extension("tmp-test");
        std::fs::write(&tmp, body).unwrap();
        std::fs::rename(&tmp, &abs).unwrap();
    }

    fn read(root: &fs::WorkspaceRoot, rel: &str) -> String {
        std::fs::read_to_string(root.0.join(rel)).unwrap()
    }

    fn corpus(pages: &[(&str, &str)]) -> (tempfile::TempDir, fs::WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(tmp.path().canonicalize().unwrap());
        for (rel, body) in pages {
            write(&root, rel, body);
        }
        (tmp, root)
    }

    fn args(old: &str, new: &str) -> RelocateArgs {
        RelocateArgs {
            old: Path(old.to_owned()),
            new: Path(new.to_owned()),
            immutable: Vec::new(),
            root_names: vec!["wiki".to_owned()],
            dry: false,
        }
    }

    fn staged_temps(root: &fs::WorkspaceRoot) -> usize {
        let mut dirs = vec![root.0.clone()];
        let mut found = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                } else if entry.path().extension().is_some_and(|e| e == "tmp") {
                    found += 1;
                }
            }
        }
        found
    }

    /// Other writers land while the door plans: the lock is free then, and a
    /// page born with a link to OLD, a referrer edited again and OLD itself
    /// edited all come out of the move naming NEW, their own edits kept.
    #[test]
    fn a_link_landed_during_the_plan_is_rewritten() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "first [[a/old]]\n"),
            ("b/still.md", "still [[a/old|kept]]\n"),
        ]);
        let mut plans = 0;
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            plans += 1;
            let lock = fs::WriteLock::acquire(&root).expect("no lock is held while planning");
            write(
                &root,
                "d/born.md",
                "---\nowner: \"[[old]]\"\n---\nsee [[a/old#Old]]\n",
            );
            write(
                &root,
                "b/ref.md",
                "more words, then [[a/old]] twice [[old]]\n",
            );
            write(&root, "a/old.md", "# Old\n\nand [[still]]\n");
            drop(lock);
        })
        .unwrap();
        assert_eq!(
            plans, 1,
            "the lock absorbs changes the plan does not turn on"
        );
        assert!(out.applied);
        assert_eq!(
            read(&root, "d/born.md"),
            "---\nowner: \"[[fresh]]\"\n---\nsee [[c/fresh#Old]]\n"
        );
        assert_eq!(
            read(&root, "b/ref.md"),
            "more words, then [[c/fresh]] twice [[fresh]]\n"
        );
        assert_eq!(read(&root, "b/still.md"), "still [[c/fresh|kept]]\n");
        assert_eq!(read(&root, "c/fresh.md"), "# Old\n\nand [[still]]\n");
        assert!(!root.0.join("a/old.md").exists());
        assert_eq!(out.read_back, Some(out.plan.after), "{:#?}", out.plan);
        assert_eq!(out.plan.after.dangling, 0);
        assert_eq!(staged_temps(&root), 0);
    }

    /// A referrer another writer edited so that it no longer names OLD, or
    /// removed, keeps that writer's result.
    #[test]
    fn a_referrer_that_stops_referring_is_left_as_its_writer_left_it() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "first [[a/old]]\n"),
            ("b/gone.md", "also [[a/old]]\n"),
        ]);
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            write(&root, "b/ref.md", "no link now\n");
            std::fs::remove_file(root.0.join("b/gone.md")).unwrap();
        })
        .unwrap();
        assert_eq!(read(&root, "b/ref.md"), "no link now\n");
        assert!(!root.0.join("b/gone.md").exists());
        assert_eq!(out.plan.rewrites, [] as [FileRewrite; 0]);
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(staged_temps(&root), 0);
    }

    /// A page born during the plan under the name the move is about to mint
    /// makes the bare link ambiguous: the door plans again and refuses, as it
    /// would have with that page there from the start.
    #[test]
    fn a_twin_born_during_the_plan_refuses_the_move() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[old]]\n")]);
        let mut plans = 0;
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            plans += 1;
            write(&root, "z/fresh.md", "# Twin\n");
        })
        .unwrap();
        assert_eq!(plans, 1, "the second plan refuses before it stages");
        assert!(!out.applied);
        assert_eq!(out.plan.ambiguous.len(), 1);
        assert_eq!(read(&root, "b/ref.md"), "[[old]]\n");
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(staged_temps(&root), 0);
    }

    /// NEW taken during the plan refuses as NEW occupied, nothing written.
    #[test]
    fn a_destination_taken_during_the_plan_refuses() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            write(&root, "c/fresh.md", "# Other\n");
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert_eq!(read(&root, "c/fresh.md"), "# Other\n");
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        assert_eq!(staged_temps(&root), 0);
    }

    /// A directory whose member set never settles ends in the retryable
    /// refusal, with nothing written.
    #[test]
    fn a_corpus_that_never_settles_is_workspace_busy() {
        let (_tmp, root) = corpus(&[("a/one.md", "# One\n"), ("b/ref.md", "[[a/one]]\n")]);
        let mut plans = 0;
        let err = relocate_inner(&root, &args("a", "c"), &mut |_| {
            plans += 1;
            write(&root, &format!("a/more{plans}.md"), "# More\n");
        })
        .unwrap_err();
        assert_eq!(plans, MAX_MOVE_ATTEMPTS);
        assert_eq!(err.code, ErrorCode::WorkspaceBusy);
        assert!(root.0.join("a/one.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/one]]\n");
        assert_eq!(staged_temps(&root), 0);
    }

    /// An editor's save, which takes no lock, between the check under the lock
    /// and the first landing: the page and the canvas keep it, and the move
    /// still rewrites their links.
    #[test]
    fn an_outside_save_under_the_landing_is_kept() {
        const CANVAS: &str = "{\"nodes\":[{\"type\":\"text\",\"text\":\"[[old]]\"}]}";
        for saved in ["b/ref.md", "map.canvas"] {
            let (_tmp, root) = corpus(&[
                ("a/old.md", "# Old\n"),
                ("b/ref.md", "[[old]]\n"),
                ("map.canvas", CANVAS),
            ]);
            if saved == "map.canvas" {
                std::fs::remove_file(root.0.join("b/ref.md")).unwrap();
            }
            let mut landings = 0;
            let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
                if step == Step::Landing {
                    landings += 1;
                    if landings == 1 {
                        let abs = root.0.join(saved);
                        let theirs = std::fs::read_to_string(&abs)
                            .unwrap()
                            .replace("[[old]]", "[[old]] saved by an editor");
                        std::fs::write(abs, theirs).unwrap();
                    }
                }
            })
            .unwrap();
            assert_eq!(landings, 2, "{saved}: the first landing wrote nothing");
            assert!(out.applied);
            let now = read(&root, saved);
            assert!(
                now.contains("[[fresh]] saved by an editor"),
                "{saved}: {now}"
            );
            assert_eq!(staged_temps(&root), 0);
        }
    }

    /// The same save after another page has landed: it is kept, OLD is not
    /// renamed, and the refusal's remedy finishes the move.
    #[test]
    fn a_landing_cut_short_is_finished_by_the_same_move() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                std::fs::write(root.0.join("b/two.md"), "[[a/old]] saved\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(read(&root, "b/two.md"), "[[a/old]] saved\n");
        assert_eq!(staged_temps(&root), 0);

        let out = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "b/two.md"), "[[c/old]] saved\n");
    }

    /// A file an editor puts at NEW between the check and the rename is not
    /// replaced; with it moved away, the same move finishes.
    #[test]
    fn a_file_put_at_new_under_the_landing_is_kept() {
        for referrers in [0, 1] {
            let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/other.md", "# Other\n")]);
            if referrers == 1 {
                write(&root, "b/ref.md", "[[a/old]]\n");
            }
            let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
                if step == Step::Renaming {
                    std::fs::write(root.0.join("c/old.md"), "theirs\n").unwrap();
                }
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath);
            let said = err.message.unwrap();
            assert_eq!(said.contains("Nothing was moved"), referrers == 0, "{said}");
            assert_eq!(read(&root, "c/old.md"), "theirs\n");
            assert_eq!(read(&root, "a/old.md"), "# Old\n");

            std::fs::rename(root.0.join("c/old.md"), root.0.join("theirs.md")).unwrap();
            assert!(
                relocate(&root, &args("a/old.md", "c/old.md"))
                    .unwrap()
                    .applied
            );
            assert_eq!(read(&root, "c/old.md"), "# Old\n");
            if referrers == 1 {
                assert_eq!(read(&root, "b/ref.md"), "[[c/old]]\n");
            }
        }
    }

    /// A failure after the rename says that OLD was moved, so nobody retries.
    #[test]
    fn a_failure_after_the_rename_says_old_was_moved() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renamed {
                // Two domain configs refuse every read of the hash domain.
                write(&root, "meridian/domain.md", "---\nversion: 2\n---\n");
                write(&root, "mdfs_config.yaml", "version: 1\n");
            }
        })
        .unwrap_err();
        let said = err.cause.unwrap();
        assert!(said.starts_with("a/old.md was moved to c/old.md"), "{said}");
        assert!(said.contains("two domain configs"), "{said}");
        assert_eq!(read(&root, "c/old.md"), "# Old\n");
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]]\n");
    }

    /// A canvas that gains a link to OLD after the plan read the canvases, one
    /// already there or a new one, comes out of the move naming NEW.
    #[test]
    fn a_canvas_link_landed_during_the_plan_is_rewritten() {
        let canvas = |target: &str| {
            format!(
                "{{\"nodes\":[{{\"id\":\"n\",\"type\":\"file\",\"file\":\"{target}\",\
                 \"x\":0,\"y\":0,\"width\":1,\"height\":1}}],\"edges\":[]}}"
            )
        };
        for late in ["b/there.canvas", "b/new.canvas"] {
            let (_tmp, root) = corpus(&[
                ("a/old.md", "# Old\n"),
                ("b/other.md", "# Other\n"),
                ("b/there.canvas", &canvas("b/other.md")),
            ]);
            let mut written = false;
            let out = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
                if step == Step::Planned && !std::mem::replace(&mut written, true) {
                    write(&root, late, &canvas("a/old.md"));
                }
            })
            .unwrap();
            assert!(out.applied);
            assert_eq!(read(&root, late), canvas("c/old.md"), "{late}");
            assert_eq!(out.read_back, Some(out.plan.after), "{late}");
        }
    }

    /// The corpus walk follows no symlink: behind one the file is found at its
    /// real path, a link that names NEW dangles, and the census read back says
    /// so, exactly as a read of the whole tree does.
    #[test]
    fn a_move_behind_a_symlink_reads_back_as_dangling() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n\n[[other]]\n"),
            ("b/ref.md", "[[a/old]] [[old]]\n"),
            ("real/other.md", "# Other\n"),
        ]);
        std::os::unix::fs::symlink(root.0.join("real"), root.0.join("link")).unwrap();
        let out = relocate(&root, &args("a/old.md", "link/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "real/old.md"), "# Old\n\n[[other]]\n");
        let census = out.read_back.unwrap();
        assert_ne!(census, out.plan.after);

        let (index, docs, _) = fs::build_corpus(referential_files(&root).unwrap());
        let canvases = canvas_carriers(&root, &fs::Listings::none()).unwrap();
        assert_eq!(census, planner::link_census(&index, &docs, &canvases));
    }

    /// NEW below a file, and NEW whose directory cannot be made: refused with
    /// every referring page as it was.
    #[test]
    fn a_new_that_cannot_have_a_directory_rewrites_nothing() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/file.md", "# File\n"),
            ("b/ref.md", "[[a/old]]\n"),
        ]);
        let err = relocate(&root, &args("a/old.md", "b/file.md/")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(err.message.unwrap().contains("lies below a file"));
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");

        // A link to nothing: free by its `stat`, and no directory can be made
        // through it.
        std::os::unix::fs::symlink("nowhere", root.0.join("gone")).unwrap();
        relocate(&root, &args("a/old.md", "gone/old.md")).unwrap_err();
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        assert_eq!(read(&root, "a/old.md"), "# Old\n");
    }

    /// OLD spelled through a symlinked directory refuses `bad_path` and names
    /// the real path the corpus walk knows it by — never moving the real file
    /// with unrewritten links and a clean read-back. A symlink at the leaf
    /// itself (with real ancestor directories) still moves as a symlink.
    #[test]
    fn a_move_with_old_through_a_symlinked_dir_refuses_naming_real_path() {
        let (_tmp, root) = corpus(&[
            ("real/old.md", "# Old\n"),
            ("real/sub/nested.md", "# Nested\n"),
            ("b/ref.md", "[[real/old]] [[real/sub/nested]]\n"),
        ]);
        std::os::unix::fs::symlink(root.0.join("real"), root.0.join("link")).unwrap();

        let err = relocate(&root, &args("link/old.md", "c/old.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/old.md"), "{msg}");
        assert!(root.0.join("real/old.md").exists());
        assert!(!root.0.join("c/old.md").exists());
        assert_eq!(
            read(&root, "b/ref.md"),
            "[[real/old]] [[real/sub/nested]]\n"
        );

        // Directory OLD through a symlinked ancestor refuses too.
        let err = relocate(&root, &args("link/sub", "c/sub")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/sub"), "{msg}");
        assert!(root.0.join("real/sub/nested.md").exists());
        assert!(!root.0.join("c/sub").exists());

        // A symlinked ancestor pointing outside the workspace refuses without
        // moving the outside file.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("ext.md"), "# Outside\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.0.join("escape")).unwrap();
        let err = relocate(&root, &args("escape/ext.md", "c/ext.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(outside.path().join("ext.md").exists());
        assert!(!root.0.join("c/ext.md").exists());

        // Moving a symlink leaf itself (no symlinked ancestor) still moves the
        // symlink, leaving its target untouched.
        std::os::unix::fs::symlink(root.0.join("real/old.md"), root.0.join("leaf-link")).unwrap();
        let out = relocate(&root, &args("leaf-link", "c/leaf-link")).unwrap();
        assert!(out.applied);
        assert!(
            std::fs::symlink_metadata(root.0.join("c/leaf-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(root.0.join("real/old.md").exists());
    }

    /// OLD spelled in another letter case on a case-insensitive filesystem
    /// refuses `bad_path` and names the on-disk spelling the corpus walk knows
    /// it by; retrying with that spelling rewrites every link cleanly.
    /// Compiled everywhere; runs on any case-insensitive filesystem (macOS
    /// APFS, or Linux ext4/tmpfs with `casefold` + `chattr +F`).
    #[test]
    fn a_move_with_old_in_another_letter_case_refuses_naming_real_path() {
        let (_tmp, root) = corpus(&[
            ("real/old.md", "# Old\n"),
            ("real/sub/nested.md", "# Nested\n"),
            ("b/ref.md", "[[real/old]] [[real/sub/nested]]\n"),
        ]);
        let case_insensitive = std::fs::symlink_metadata(root.0.join("REAL/OLD.MD")).is_ok();
        if !case_insensitive {
            assert!(
                std::env::var_os("MRD_REQUIRE_CASEFOLD").is_none(),
                "MRD_REQUIRE_CASEFOLD is set, but {} is case-sensitive",
                root.0.display()
            );
            return;
        }

        for (wrong, expected) in [
            ("REAL/old.md", "real/old.md"),
            ("real/OLD.MD", "real/old.md"),
            ("Real/Old.md", "real/old.md"),
            ("REAL/sub", "real/sub"),
            ("real/SUB", "real/sub"),
        ] {
            let err = relocate(&root, &args(wrong, "c/moved")).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "wrong={wrong}");
            let msg = err.message.unwrap();
            assert!(msg.contains(expected), "wrong={wrong}: {msg}");
            assert!(root.0.join("real/old.md").exists(), "wrong={wrong}");
            assert!(!root.0.join("c/moved").exists(), "wrong={wrong}");
        }
        assert_eq!(
            read(&root, "b/ref.md"),
            "[[real/old]] [[real/sub/nested]]\n"
        );

        // Respelled as the real on-disk path, the move succeeds and rewrites links.
        let out = relocate(&root, &args("real/old.md", "c/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]] [[real/sub/nested]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);
    }

    /// An ancestor directory replaced by a symlink between admission and the
    /// write lock is refused under the lock before anything is rewritten.
    #[test]
    fn a_symlinked_ancestor_swapped_during_the_plan_refuses_under_lock() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Planned {
                std::fs::rename(root.0.join("a"), root.0.join("real")).unwrap();
                std::os::unix::fs::symlink(root.0.join("real"), root.0.join("a")).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/old.md"), "{msg}");
        assert!(root.0.join("real/old.md").exists());
        assert!(!root.0.join("c/old.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
    }
}
