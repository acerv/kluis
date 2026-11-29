// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

//! The files of a git work tree that differ from its index, as `git diff`
//! shows them, and the ones git does not track yet.
//!
//! The repository is read with gix, apart from the configuration of the
//! user and of the system and from the environment. Nothing it names runs:
//! no filter, hook nor file system monitor. So files are compared byte for
//! byte with what git stored, without the conversions git could apply.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::bstr::{BString, ByteSlice};
use gix::index::entry::{stat, Flags, Mode, Stage, Stat};
use gix::index::{Entry, State};
use gix::ObjectId;
use harness_core::tools::Diff;

use super::{
    content_of, diff_contents, file_change, read, recent, walk, ChangesUpdate, Content, FileChange,
    Stamp, MAX_TEXT_BYTES, TOO_LARGE, UNREADABLE,
};

/// The git repository a folder is in, to compare its files with the index.
pub(super) struct GitIndex {
    repo: gix::Repository,
    root: PathBuf,
    /// Where the folder is in the work tree, as the paths of the index
    /// are written: empty at its top, else ending with `/`.
    prefix: BString,
    /// What each file was found to be at the last scan: a file whose stamp
    /// and entry stay the same is not read again.
    cache: HashMap<PathBuf, Cached>,
}

/// The stamp of a file, `None` when there is none, and the blob of its
/// entry, `None` when git does not track it.
type Key = (Option<Stamp>, Option<ObjectId>);

struct Cached {
    key: Key,
    change: Option<FileChange>,
}

/// What a scan found so far.
struct Scan {
    cache: HashMap<PathBuf, Cached>,
    /// See [`recent`]: a file whose inode changed since is not cached.
    recent: i64,
}

impl GitIndex {
    /// The repository `root` is in, `None` outside one or in a bare one.
    pub(super) fn open(root: &Path) -> Option<Self> {
        let options = gix::open::Options::isolated();
        let repo = gix::discover_opts(root, Default::default(), options).ok()?;
        let workdir = std::fs::canonicalize(repo.workdir()?).ok()?;
        let root_canon = std::fs::canonicalize(root).ok()?;
        let rel = root_canon.strip_prefix(&workdir).ok()?;
        let mut prefix = BString::from(rel.as_os_str().as_bytes());
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        Some(Self {
            repo,
            root: root.to_owned(),
            prefix,
            cache: HashMap::new(),
        })
    }

    /// The files that differ from the index now, `None` when it cannot be
    /// read.
    pub(super) fn changes(&mut self) -> Option<ChangesUpdate> {
        let index = self.repo.index_or_empty().ok()?;
        let tracked = Tracked::new(&index, &self.prefix);
        let mut scan = Scan {
            cache: HashMap::new(),
            recent: recent(),
        };
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let truncated = walk(&self.root, |path, stamp| {
            if tracked.submodules.iter().any(|dir| path.starts_with(dir)) {
                return;
            }
            let entry = tracked.files.get(&path).copied();
            if entry.is_some() {
                seen.insert(path.clone());
            }
            files.extend(self.check(&index, path, Some(stamp), entry, &mut scan));
        });
        // The walk leaves out the ones gone, ignored, or past the limit.
        for (path, entry) in &tracked.files {
            if !seen.contains(path) {
                let stamp = std::fs::symlink_metadata(self.root.join(path))
                    .ok()
                    .filter(|meta| meta.is_file())
                    .map(|meta| Stamp::of(&meta));
                files.extend(self.check(&index, path.clone(), stamp, Some(entry), &mut scan));
            }
        }
        self.cache = scan.cache;
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Some(ChangesUpdate::Files { files, truncated })
    }

    /// The diff of `path`, relative to the folder, from the index to now,
    /// `None` when the index cannot be read.
    pub(super) fn diff(&self, path: &Path) -> Option<Result<Diff, &'static str>> {
        let index = self.repo.index_or_empty().ok()?;
        let mut full = self.prefix.clone();
        full.extend_from_slice(path.as_os_str().as_bytes());
        let entry = [Stage::Unconflicted, Stage::Ours]
            .into_iter()
            .find_map(|stage| index.entry_by_path_and_stage(full.as_bstr(), stage))
            .filter(|entry| is_tracked_file(entry));
        let old = entry.map(|entry| self.blob(entry.id));
        let new = read(&self.root.join(path)).map(|(_, content)| content);
        Some(diff_contents(old.as_ref(), new.as_ref()))
    }

    /// How the file at `path`, with `stamp` unless there is none, differs
    /// from its `entry`, `None` when git does not track it: kept in the
    /// cache of `scan` for the next one.
    fn check(
        &self,
        index: &State,
        path: PathBuf,
        stamp: Option<Stamp>,
        entry: Option<&Entry>,
        scan: &mut Scan,
    ) -> Option<FileChange> {
        let key = (stamp, entry.map(|entry| entry.id));
        let change = match self.cache.get(&path) {
            Some(cached) if cached.key == key => cached.change.clone(),
            _ => self.compare(index, &path, stamp.is_some(), entry),
        };
        if stamp.is_none_or(|stamp| stamp.ctime.0 < scan.recent) {
            let cached = Cached {
                key,
                change: change.clone(),
            };
            scan.cache.insert(path, cached);
        }
        change
    }

    fn compare(
        &self,
        index: &State,
        path: &Path,
        exists: bool,
        entry: Option<&Entry>,
    ) -> Option<FileChange> {
        let file = self.root.join(path);
        if exists && entry.is_some_and(|entry| self.unchanged(index, &file, entry)) {
            return None;
        }
        let old = entry.map(|entry| self.blob(entry.id));
        let new = exists.then(|| read(&file)).flatten().map(|(_, c)| c);
        file_change(path.to_owned(), old.as_ref(), new.as_ref())
    }

    /// Whether `file` holds what `entry` stored: as git does, told by its
    /// stat when the index can tell, else by its hash.
    fn unchanged(&self, index: &State, file: &Path, entry: &Entry) -> bool {
        let options = stat::Options::default();
        let Ok(meta) = gix::index::fs::Metadata::from_path_no_follow(file) else {
            return false;
        };
        // Kept modulo 2^32 as git does, and unknown when 0.
        if !meta.is_file() || entry.stat.size != 0 && entry.stat.size != meta.len() as u32 {
            return false;
        }
        let same_stat = Stat::from_fs(&meta).is_ok_and(|now| entry.stat.matches(&now, options));
        if same_stat && !entry.stat.is_racy(index.timestamp(), options) {
            return true;
        }
        self.hash(file) == Some(entry.id)
    }

    /// The id git gives the regular file at `path`, never followed if it
    /// is a symbolic link, nor waited for if it is a FIFO.
    fn hash(&self, path: &Path) -> Option<ObjectId> {
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        gix::objs::compute_stream_hash(
            self.repo.object_hash(),
            gix::objs::Kind::Blob,
            &mut file,
            meta.len(),
            &mut gix::progress::Discard,
            &AtomicBool::new(false),
        )
        .ok()
    }

    /// What the blob `id` holds, as far as it can be diffed: a large one
    /// is not loaded.
    fn blob(&self, id: ObjectId) -> Content {
        match self.repo.find_header(id) {
            Ok(header) if header.size() > MAX_TEXT_BYTES => return Content::Opaque(TOO_LARGE),
            Ok(_) => {}
            Err(_) => return Content::Opaque(UNREADABLE),
        }
        match self.repo.find_blob(id) {
            Ok(blob) => content_of(&blob.data),
            Err(_) => Content::Opaque(UNREADABLE),
        }
    }
}

/// The entries of the index below the folder that are regular files, by
/// path relative to it.
struct Tracked<'a> {
    files: HashMap<PathBuf, &'a Entry>,
    /// Submodules: the files below them are theirs.
    submodules: Vec<PathBuf>,
}

impl<'a> Tracked<'a> {
    fn new(index: &'a State, prefix: &[u8]) -> Self {
        let mut files = HashMap::new();
        let mut submodules = Vec::new();
        for entry in index.entries() {
            let Some(path) = entry.path(index).strip_prefix(prefix) else {
                continue;
            };
            let path = PathBuf::from(OsStr::from_bytes(path));
            if entry.mode.is_submodule() {
                submodules.push(path);
            } else if is_tracked_file(entry)
                && matches!(entry.stage(), Stage::Unconflicted | Stage::Ours)
            {
                files.insert(path, entry);
            }
        }
        Self { files, submodules }
    }
}

/// Whether `entry` is a regular file the work tree should hold. One only
/// meant to be added holds nothing yet: the file shows as untracked.
fn is_tracked_file(entry: &Entry) -> bool {
    (entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE)
        && !entry
            .flags
            .intersects(Flags::SKIP_WORKTREE | Flags::INTENT_TO_ADD)
}
