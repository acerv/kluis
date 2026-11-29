// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

//! The changed files of the project, on a thread of its own: in a git
//! repository, the ones that differ from its index, as `git diff` shows
//! them, and the ones git does not track yet; elsewhere, the ones that
//! differ from a snapshot taken at the start, which `/undo` uses too.
//!
//! No git command runs: a repository the model can write to may carry a
//! config that runs programs on the host. The files are only read, never
//! through a symbolic link, and only when they are regular files.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_core::tools::{count_lines, diff_lines, Diff};
use ignore::WalkBuilder;
use tokio::sync::{mpsc, oneshot};

mod git;
mod undo;

use git::GitIndex;
use undo::Checkpoints;
pub use undo::{Undo, UndoPlan, MAX_CHECKPOINTS};

/// Most files looked at, in the snapshot and in each scan.
pub const MAX_FILES: usize = 50_000;

/// Largest file whose text the snapshot keeps.
pub const MAX_TEXT_BYTES: u64 = 1024 * 1024;

/// Most bytes of text the snapshot keeps in all.
pub const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;

/// Why the text of a file that cannot be read is not known.
const UNREADABLE: &str = "cannot be read";

/// Why the text of a file over [`MAX_TEXT_BYTES`] is not known.
const TOO_LARGE: &str = "too large to diff";

/// How often the files are looked at while followed.
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// How a file differs from the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// A file the session changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Path relative to the project folder.
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// Lines added and removed, unknown when either version is not text
    /// kept in full.
    pub lines: Option<(usize, usize)>,
}

/// What the watcher found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangesUpdate {
    /// The changed files, sorted by path, and whether the project has more
    /// than [`MAX_FILES`] files, the ones after it not being looked at.
    Files {
        files: Vec<FileChange>,
        truncated: bool,
    },
    /// The diff of `path`, or why there is none.
    Diff {
        path: PathBuf,
        diff: Result<Diff, &'static str>,
    },
}

/// What a file holds, as far as it can be diffed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    Text(Arc<str>),
    /// Not diffed, for this reason.
    Opaque(&'static str),
}

/// What tells that a file changed: its size, and when its inode changed,
/// which no program can set back. Its permissions are kept with them, to
/// make the file again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    ctime: (i64, i64),
    mode: u32,
}

impl Stamp {
    fn of(meta: &Metadata) -> Self {
        Self {
            len: meta.len(),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            mode: meta.mode(),
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    stamp: Stamp,
    content: Content,
}

/// The files of a folder at a point in time.
pub struct Snapshot {
    root: PathBuf,
    files: HashMap<PathBuf, Entry>,
    /// See [`recent`]: from the start of the snapshot.
    recent: i64,
}

impl Snapshot {
    /// Read the files of `root`, as `git` would list them, but keeping the
    /// hidden ones and the ones not committed: what `.gitignore` leaves
    /// out is not looked at, even outside a git repository.
    pub fn take(root: &Path) -> Self {
        let recent = recent();
        let mut files = HashMap::new();
        let mut budget = MAX_SNAPSHOT_BYTES;
        walk(root, |path, stamp| {
            let entry = if stamp.len > MAX_TEXT_BYTES || stamp.len > budget {
                Entry {
                    stamp,
                    content: Content::Opaque(TOO_LARGE),
                }
            } else {
                let Some((stamp, content)) = read(&root.join(&path)) else {
                    return;
                };
                if let Content::Text(text) = &content {
                    budget -= (text.len() as u64).min(budget);
                }
                Entry { stamp, content }
            };
            files.insert(path, entry);
        });
        Self {
            root: root.to_owned(),
            files,
            recent,
        }
    }

    /// Whether a file still holds what `old` was read with, telling by its
    /// `stamp` now. Not for one changed while the snapshot was taken, whose
    /// text is known: it could have changed again since, in the same tick.
    fn unchanged(&self, old: &Entry, stamp: Stamp) -> bool {
        old.stamp == stamp
            && (old.stamp.ctime.0 < self.recent || matches!(old.content, Content::Opaque(_)))
    }

    /// The files that differ from the snapshot now.
    pub fn changes(&self) -> ChangesUpdate {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let truncated = walk(&self.root, |path, stamp| {
            let old = self.files.get(&path);
            if old.is_some() {
                seen.insert(path.clone());
            }
            if old.is_some_and(|old| self.unchanged(old, stamp)) {
                return;
            }
            // Gone since the walk: left for the next scan.
            let Some((_, new)) = read(&self.root.join(&path)) else {
                return;
            };
            let old = old.map(|old| &old.content);
            files.extend(file_change(path, old, Some(&new)));
        });
        // Past the limit, a file not seen may still be there.
        if !truncated {
            for (path, entry) in &self.files {
                if !seen.contains(path) {
                    files.extend(file_change(path.clone(), Some(&entry.content), None));
                }
            }
        }
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        ChangesUpdate::Files { files, truncated }
    }

    /// The diff of `path`, relative to the folder, from the snapshot to now.
    pub fn diff(&self, path: &Path) -> Result<Diff, &'static str> {
        let old = self.files.get(path).map(|entry| &entry.content);
        let new = read(&self.root.join(path)).map(|(_, content)| content);
        diff_contents(old, new.as_ref())
    }
}

/// The time, in seconds, from which a file whose inode changed may change
/// again in the same tick of the clock, keeping the same stamp.
fn recent() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs() as i64 - 1
}

/// How the file at `path` changed from `old` to `new`, `None` standing for
/// no file: `None` when it holds the same text.
fn file_change(path: PathBuf, old: Option<&Content>, new: Option<&Content>) -> Option<FileChange> {
    let kind = match (old, new) {
        (None, None) => return None,
        (Some(Content::Text(old)), Some(Content::Text(new))) if old == new => return None,
        (None, Some(_)) => ChangeKind::Added,
        (Some(_), None) => ChangeKind::Deleted,
        (Some(_), Some(_)) => ChangeKind::Modified,
    };
    let lines = match (text_of(old), text_of(new)) {
        (Ok(old), Ok(new)) => Some(count_lines(old, new)),
        _ => None,
    };
    Some(FileChange { path, kind, lines })
}

/// The diff from `old` to `new`, `None` standing for no file, or why
/// there is none.
fn diff_contents(old: Option<&Content>, new: Option<&Content>) -> Result<Diff, &'static str> {
    Ok(diff_lines(text_of(old)?, text_of(new)?))
}

/// The text of `content`, empty for no file, or why it is not known.
fn text_of(content: Option<&Content>) -> Result<&str, &'static str> {
    match content {
        None => Ok(""),
        Some(Content::Text(text)) => Ok(text),
        Some(Content::Opaque(reason)) => Err(reason),
    }
}

/// Call `f` with the path, relative to `root`, and the stamp of each
/// regular file of `root`, up to [`MAX_FILES`]: returns whether there were
/// more.
fn walk(root: &Path, mut f: impl FnMut(PathBuf, Stamp)) -> bool {
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    let mut count = 0;
    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if count == MAX_FILES {
            return true;
        }
        count += 1;
        let (Ok(path), Ok(meta)) = (entry.path().strip_prefix(root), entry.metadata()) else {
            continue;
        };
        f(path.to_owned(), Stamp::of(&meta));
    }
    false
}

/// The stamp and content of the regular file at `path`, `None` when it is
/// gone or is not one. Never follows a symbolic link, nor blocks on a FIFO
/// put in place of the file.
fn read(path: &Path) -> Option<(Stamp, Content)> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let mut file = match file {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        // There, but not to read: taken for a missing file, undoing would
        // delete it once it can be read.
        Err(_) => {
            let meta = std::fs::symlink_metadata(path).ok()?;
            return meta
                .is_file()
                .then(|| (Stamp::of(&meta), Content::Opaque(UNREADABLE)));
        }
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let stamp = Stamp::of(&meta);
    if meta.len() > MAX_TEXT_BYTES {
        return Some((stamp, Content::Opaque(TOO_LARGE)));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let content = match file
        .by_ref()
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        Err(_) => Content::Opaque(UNREADABLE),
        Ok(_) => content_of(&bytes),
    };
    Some((stamp, content))
}

/// What `bytes`, all a file holds, are as far as they can be diffed.
fn content_of(bytes: &[u8]) -> Content {
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Content::Opaque(TOO_LARGE);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) if !bytes.contains(&0) => Content::Text(text.into()),
        _ => Content::Opaque("binary file"),
    }
}

enum Request {
    /// Look at the files every [`RESCAN_INTERVAL`], or no longer.
    Follow(bool),
    Scan,
    Diff(PathBuf),
    /// Remember the files as they are, before the prompt that follows
    /// `messages` messages.
    Checkpoint {
        messages: usize,
        tag: u64,
        done: oneshot::Sender<()>,
    },
    /// What putting the files back as at the last checkpoint would do.
    Plan(oneshot::Sender<Option<UndoPlan>>),
    /// Put them back, and forget that checkpoint, if that still does what
    /// this plan says.
    Undo(UndoPlan, oneshot::Sender<Option<Result<Undo, UndoPlan>>>),
    /// The messages and the tag of the last checkpoint.
    Last(oneshot::Sender<Option<(usize, u64)>>),
    /// Forget the last checkpoint, or all of them.
    Forget {
        all: bool,
    },
}

/// Takes a [`Snapshot`] of a folder on a thread of its own, then answers
/// the requests to compare the folder with its git index, or with the
/// snapshot outside a repository. The thread ends once the watcher is
/// dropped.
pub struct Watcher {
    requests: std_mpsc::Sender<Request>,
    updates: mpsc::UnboundedReceiver<ChangesUpdate>,
}

impl Watcher {
    pub fn spawn(root: PathBuf) -> io::Result<Self> {
        let (requests, pending) = std_mpsc::channel();
        let (tx, updates) = mpsc::unbounded_channel();
        thread::Builder::new()
            .name("kl-changes".to_owned())
            .spawn(move || serve(&root, &pending, &tx))?;
        Ok(Self { requests, updates })
    }

    /// Look at the files every [`RESCAN_INTERVAL`] while `on`, telling
    /// the changed files and the diff asked for last when they change.
    pub fn follow(&self, on: bool) {
        let _ = self.requests.send(Request::Follow(on));
    }

    /// Ask for the changed files, told only when they changed since the
    /// last time.
    pub fn scan(&self) {
        let _ = self.requests.send(Request::Scan);
    }

    /// Ask for the diff of `path`, told only when it changed since the
    /// last time.
    pub fn diff(&self, path: PathBuf) {
        let _ = self.requests.send(Request::Diff(path));
    }

    /// Remember the files as they are now, before a prompt joins a
    /// conversation of `messages` messages, the last one told by `tag`.
    /// Checkpoints of prompts that are no longer part of it are forgotten.
    pub async fn checkpoint(&self, messages: usize, tag: u64) {
        let (done, wait) = oneshot::channel();
        let _ = self.requests.send(Request::Checkpoint {
            messages,
            tag,
            done,
        });
        let _ = wait.await;
    }

    /// What [`Self::undo`] would do, `None` without a checkpoint.
    pub async fn undo_plan(&self) -> Option<UndoPlan> {
        let (reply, wait) = oneshot::channel();
        let _ = self.requests.send(Request::Plan(reply));
        wait.await.ok().flatten()
    }

    /// Put the files back as they were at the last checkpoint, which is
    /// forgotten. `None` without a checkpoint. When the files changed
    /// since the plan `shown` was made, nothing is done, and the plan as
    /// it is now is returned.
    pub async fn undo(&self, shown: UndoPlan) -> Option<Result<Undo, UndoPlan>> {
        let (reply, wait) = oneshot::channel();
        let _ = self.requests.send(Request::Undo(shown, reply));
        wait.await.ok().flatten()
    }

    /// The messages and the tag the last checkpoint was taken with.
    pub async fn last_checkpoint(&self) -> Option<(usize, u64)> {
        let (reply, wait) = oneshot::channel();
        let _ = self.requests.send(Request::Last(reply));
        wait.await.ok().flatten()
    }

    /// Forget the last checkpoint, whose prompt is gone, or `all` of them
    /// when the conversation is another one.
    pub fn forget_checkpoints(&self, all: bool) {
        let _ = self.requests.send(Request::Forget { all });
    }

    /// The next answer, `None` once the thread is gone.
    pub async fn next(&mut self) -> Option<ChangesUpdate> {
        self.updates.recv().await
    }
}

/// Answer `pending` requests until the watcher is dropped, the requests
/// queued meanwhile at once: the ones about checkpoints in order, then a
/// scan and the diff asked for last. While followed, scan without being
/// asked too.
fn serve(
    root: &Path,
    pending: &std_mpsc::Receiver<Request>,
    tx: &mpsc::UnboundedSender<ChangesUpdate>,
) {
    let snapshot = Snapshot::take(root);
    let mut index = GitIndex::open(root);
    let mut checkpoints = Checkpoints::default();
    let mut follow = false;
    // The file whose diff was asked for last, kept up to date with scans.
    let mut diff_path = None;
    let (mut sent_files, mut sent_diff) = (None, None);
    // When to look again while followed, however many requests come.
    let mut next_scan = Instant::now();
    loop {
        let first = if follow {
            let wait = next_scan.saturating_duration_since(Instant::now());
            match pending.recv_timeout(wait) {
                Ok(request) => Some(request),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match pending.recv() {
                Ok(request) => Some(request),
                Err(_) => return,
            }
        };
        let mut scan = follow && Instant::now() >= next_scan;
        let mut diff = false;
        for request in first.into_iter().chain(pending.try_iter()) {
            match request {
                Request::Follow(on) => follow = on,
                Request::Scan => scan = true,
                Request::Diff(path) => {
                    diff_path = Some(path);
                    diff = true;
                }
                Request::Checkpoint {
                    messages,
                    tag,
                    done,
                } => {
                    checkpoints.push(&snapshot, messages, tag);
                    let _ = done.send(());
                }
                Request::Plan(reply) => {
                    let _ = reply.send(checkpoints.plan(&snapshot));
                }
                Request::Undo(shown, reply) => {
                    let _ = reply.send(checkpoints.undo(&snapshot, &shown));
                }
                Request::Last(reply) => {
                    let _ = reply.send(checkpoints.last());
                }
                Request::Forget { all } => checkpoints.forget(all),
            }
        }
        if scan {
            let files = index.as_mut().and_then(GitIndex::changes);
            let files = files.unwrap_or_else(|| snapshot.changes());
            if !send_new(tx, files, &mut sent_files) {
                return;
            }
            next_scan = Instant::now() + RESCAN_INTERVAL;
        }
        if let Some(path) = diff_path.as_ref().filter(|_| scan || diff) {
            let diff = index.as_ref().and_then(|index| index.diff(path));
            let diff = diff.unwrap_or_else(|| snapshot.diff(path));
            let update = ChangesUpdate::Diff {
                path: path.clone(),
                diff,
            };
            if !send_new(tx, update, &mut sent_diff) {
                return;
            }
        }
    }
}

/// Send `update` on `tx` unless it is the one `sent` there last: returns
/// false once nobody listens.
fn send_new(
    tx: &mpsc::UnboundedSender<ChangesUpdate>,
    update: ChangesUpdate,
    sent: &mut Option<ChangesUpdate>,
) -> bool {
    if sent.as_ref() == Some(&update) {
        return true;
    }
    *sent = Some(update.clone());
    tx.send(update).is_ok()
}
