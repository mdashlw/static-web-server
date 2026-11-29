// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Parallel walk of the root directories that sums the size of every directory below them.
//!
//! Workers share a queue of directories. Each reads a directory to the end, closes it, and
//! queues its subdirectories, so a worker holds one open directory at a time however deep
//! the tree is. Directories are told apart from files by the entry type the OS returns with
//! the entry, so only files cost a `stat`. Symlinks to directories are not followed: their
//! target is counted where it is, once, and a listing shows the target's size for the link.

use std::ffi::OsStr;
use std::fs::{self, DirEntry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::DirSizesOpts;
use super::tree::{self, DirTree, NodeId, WalkedDir};
use crate::Result;

/// Upper bound of the walk threads, which share the CPUs with the server.
const MAX_WORKERS: usize = 8;

/// Computes the size trees of the canonical `roots`.
///
/// Fails only when a root has more directories than a tree can index.
pub(super) fn compute(roots: &[PathBuf], opts: DirSizesOpts) -> Result<Vec<DirTree>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get() / 2)
        .clamp(1, MAX_WORKERS);
    roots
        .iter()
        .map(|root| walk_root(root, opts, workers))
        .collect()
}

fn walk_root(root: &Path, opts: DirSizesOpts, workers: usize) -> Result<DirTree> {
    run(Walk::new(root, opts), workers)
}

fn run(walk: Walk<'_>, workers: usize) -> Result<DirTree> {
    let root = walk.root;
    // Every worker runs on a thread of its own, so a panic in any of them is a failed join
    let found = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for i in 0..workers {
            let spawned = std::thread::Builder::new()
                .name(format!("sws-dir-sizes-{i}"))
                .spawn_scoped(scope, || walk.work());
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(err) if i == 0 => {
                    return Err(anyhow!(err).context("unable to start a directory sizes worker"));
                }
                Err(err) => {
                    tracing::warn!("directory sizes: walking with {i} threads: {:?}", err);
                    break;
                }
            }
        }
        let mut found = Vec::with_capacity(handles.len());
        for handle in handles {
            // A worker that panicked lost the directories it found, so no tree is right
            let Ok(dirs) = handle.join() else {
                bail!(
                    "a directory sizes worker panicked while walking {}",
                    root.display()
                );
            };
            found.push(dirs);
        }
        Ok(found)
    })?;

    if walk.too_many.load(Ordering::Relaxed) {
        bail!(
            "more than {} directories below {}",
            NodeId::MAX,
            root.display()
        );
    }
    let len = walk.next_id.load(Ordering::Relaxed);
    let mut dirs: Vec<WalkedDir> = (0..len)
        .map(|_| WalkedDir {
            parent: 0,
            name: Box::default(),
            own_size: None,
        })
        .collect();
    for found in found {
        for (id, dir) in found.dirs {
            if let Some(slot) = dirs.get_mut(id as usize) {
                slot.parent = dir.parent;
                slot.name = dir.name;
            }
        }
        for (id, size) in found.sizes {
            if let Some(slot) = dirs.get_mut(id as usize) {
                slot.own_size = Some(size);
            }
        }
    }
    tree::build(root.to_path_buf(), dirs)
}

struct Job {
    id: NodeId,
    dir: PathBuf,
}

struct Queue {
    jobs: Vec<Job>,
    /// Jobs queued or being read; the walk ends when it reaches `0`.
    pending: usize,
}

/// What one worker found: directories by walk id, and the size of the files in each read.
#[derive(Default)]
struct Found {
    dirs: Vec<(NodeId, FoundDir)>,
    sizes: Vec<(NodeId, u64)>,
}

struct FoundDir {
    parent: NodeId,
    name: Box<OsStr>,
}

/// The entries of one directory that matter to its size.
struct DirContents {
    files_size: u64,
    subdirs: Vec<Box<OsStr>>,
}

/// Finishes a job when dropped, so a worker that panics mid-directory still releases it and
/// the other workers stop instead of waiting for it forever.
///
/// A worker never holds the queue lock while a guard is alive: `next_job` runs before the
/// guard exists and `finish_job` only from its `drop`. Otherwise the drop would deadlock.
struct JobGuard<'w, 'a> {
    walk: &'w Walk<'a>,
    jobs: Vec<Job>,
}

impl Drop for JobGuard<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.walk.failed.store(true, Ordering::Relaxed);
        }
        self.walk.finish_job(std::mem::take(&mut self.jobs));
    }
}

struct Walk<'a> {
    root: &'a Path,
    opts: DirSizesOpts,
    queue: Mutex<Queue>,
    ready: Condvar,
    next_id: AtomicUsize,
    too_many: AtomicBool,
    /// Set by a worker that panicked, so the others stop instead of waiting for its job.
    failed: AtomicBool,
    /// Test hook: panic while reading the directory that holds an entry of this name.
    #[cfg(test)]
    panic_on: Option<&'static OsStr>,
}

impl<'a> Walk<'a> {
    fn new(root: &'a Path, opts: DirSizesOpts) -> Self {
        Self {
            root,
            opts,
            queue: Mutex::new(Queue {
                jobs: vec![Job {
                    id: 0,
                    dir: root.to_path_buf(),
                }],
                pending: 1,
            }),
            ready: Condvar::new(),
            next_id: AtomicUsize::new(1),
            too_many: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            panic_on: None,
        }
    }
}

impl Walk<'_> {
    fn work(&self) -> Found {
        let mut found = Found::default();
        while let Some(job) = self.next_job() {
            let mut guard = JobGuard {
                walk: self,
                jobs: Vec::new(),
            };
            if let Some(contents) = self.read(&job.dir) {
                found.sizes.push((job.id, contents.files_size));
                for name in contents.subdirs {
                    let Some(id) = self.new_id() else {
                        break;
                    };
                    guard.jobs.push(Job {
                        id,
                        dir: job.dir.join(&*name),
                    });
                    found.dirs.push((
                        id,
                        FoundDir {
                            parent: job.id,
                            name,
                        },
                    ));
                }
            }
        }
        found
    }

    /// Waits for a queued directory, `None` once every directory was read or a worker
    /// panicked.
    fn next_job(&self) -> Option<Job> {
        let mut queue = self.lock();
        loop {
            if self.failed.load(Ordering::Relaxed) || queue.pending == 0 {
                return None;
            }
            if let Some(job) = queue.jobs.pop() {
                return Some(job);
            }
            queue = self
                .ready
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn finish_job(&self, jobs: Vec<Job>) {
        let mut queue = self.lock();
        // `pending` counts the job just read until here, so it is at least 1
        queue.pending = queue.pending - 1 + jobs.len();
        let wake = !jobs.is_empty() || queue.pending == 0 || self.failed.load(Ordering::Relaxed);
        queue.jobs.extend(jobs);
        drop(queue);
        if wake {
            self.ready.notify_all();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn new_id(&self) -> Option<NodeId> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = NodeId::try_from(id).ok();
        if id.is_none() {
            self.too_many.store(true, Ordering::Relaxed);
        }
        id
    }

    /// Reads `dir`, `None` when it can't be opened.
    fn read(&self, dir: &Path) -> Option<DirContents> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!("unable to read directory {:?}: {:?}", dir, err);
                return None;
            }
        };
        let mut contents = DirContents {
            files_size: 0,
            subdirs: Vec::new(),
        };
        for entry in entries {
            match entry {
                Ok(entry) => self.visit(&entry, &mut contents),
                Err(err) => tracing::debug!("unable to read entry of {:?}: {:?}", dir, err),
            }
        }
        Some(contents)
    }

    fn visit(&self, entry: &DirEntry, contents: &mut DirContents) {
        let name = entry.file_name();
        self.panic_hook(&name);
        if !self.opts.include_hidden && name.as_encoded_bytes().first() == Some(&b'.') {
            return;
        }
        // From the directory entry itself on most file systems, without a `stat`
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                tracing::debug!("unable to read type of {:?}: {:?}", entry.path(), err);
                return;
            }
        };

        if file_type.is_dir() {
            contents.subdirs.push(name.into_boxed_os_str());
        } else if file_type.is_file() {
            match entry.metadata() {
                Ok(meta) => contents.files_size = contents.files_size.saturating_add(meta.len()),
                Err(err) => tracing::debug!("unable to read size of {:?}: {:?}", entry.path(), err),
            }
        } else if self.opts.follow_symlinks && file_type.is_symlink() {
            let len = self.symlinked_file_len(&entry.path());
            contents.files_size = contents.files_size.saturating_add(len);
        }
    }

    #[cfg(test)]
    fn panic_hook(&self, name: &OsStr) {
        if self.panic_on == Some(name) {
            panic!("directory sizes test hook: {name:?}");
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    fn panic_hook(&self, _name: &OsStr) {}

    /// Returns the length of the file a symlink points to inside the root, as a listing
    /// shows it, or `0` for anything else.
    fn symlinked_file_len(&self, link: &Path) -> u64 {
        let target = match link.canonicalize() {
            Ok(target) => target,
            Err(err) => {
                tracing::debug!("unable to resolve symlink {:?}: {:?}", link, err);
                return 0;
            }
        };
        if !target.starts_with(self.root) {
            return 0;
        }
        match fs::metadata(&target) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => 0,
            Err(err) => {
                tracing::debug!("unable to read metadata of {:?}: {:?}", target, err);
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTS: DirSizesOpts = DirSizesOpts {
        include_hidden: false,
        follow_symlinks: false,
    };

    fn write(path: &Path, len: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; len]).unwrap();
    }

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join("top.txt"), 1);
        write(&root.join("a/one.txt"), 10);
        write(&root.join("a/b/two.txt"), 100);
        write(&root.join("a/.hidden/three.txt"), 1000);
        write(&root.join("c/.dot.txt"), 10000);
        fs::create_dir(root.join("empty")).unwrap();
        (tmp, root)
    }

    fn size(tree: &DirTree, dir: &Path) -> Option<u64> {
        tree.size(tree.find(dir)?)
    }

    fn walk(root: &Path, opts: DirSizesOpts, workers: usize) -> DirTree {
        walk_root(root, opts, workers).unwrap()
    }

    #[test]
    fn dir_sizes_sum_nested_files_without_root() {
        let (_tmp, root) = tree();
        for workers in [1, 4] {
            let tree = walk(&root, OPTS, workers);
            assert_eq!(size(&tree, &root.join("a")), Some(110));
            assert_eq!(size(&tree, &root.join("a/b")), Some(100));
            assert_eq!(size(&tree, &root.join("c")), Some(0));
            assert_eq!(size(&tree, &root.join("empty")), Some(0));
            assert_eq!(size(&tree, &root.join("a/.hidden")), None);
            assert_eq!(size(&tree, &root), None);
            assert_eq!(tree.len(), 4);
        }
    }

    #[test]
    fn dir_sizes_include_hidden_counts_dotfiles() {
        let (_tmp, root) = tree();
        let opts = DirSizesOpts {
            include_hidden: true,
            ..OPTS
        };
        let tree = walk(&root, opts, 2);
        assert_eq!(size(&tree, &root.join("a")), Some(1110));
        assert_eq!(size(&tree, &root.join("a/.hidden")), Some(1000));
        assert_eq!(size(&tree, &root.join("c")), Some(10000));
    }

    #[test]
    fn dir_sizes_many_dirs_with_many_workers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for i in 0..20 {
            for j in 0..20 {
                write(&root.join(format!("d{i}/e{j}/f.txt")), i + j);
            }
        }
        let tree = walk(&root, OPTS, MAX_WORKERS);
        assert_eq!(tree.len(), 20 + 20 * 20);
        assert_eq!(
            size(&tree, &root.join("d3")),
            Some((0..20).map(|j| 3 + j).sum())
        );
        assert_eq!(size(&tree, &root.join("d3/e7")), Some(10));
        assert_eq!(
            tree.nodes()[0].size,
            (0..20)
                .flat_map(|i| (0..20).map(move |j| (i + j) as u64))
                .sum::<u64>()
        );
    }

    #[test]
    fn dir_sizes_worker_panic_fails_the_walk_instead_of_hanging() {
        let (tmp, root) = tree();
        for i in 0..20 {
            fs::create_dir_all(root.join(format!("many/d{i}"))).unwrap();
        }
        let (send, recv) = std::sync::mpsc::channel();
        // A hung walk would block the test forever, so wait for it from here
        std::thread::spawn(move || {
            let walk = Walk {
                panic_on: Some(OsStr::new("b")),
                ..Walk::new(&root, OPTS)
            };
            let failed = run(walk, 4).is_err();
            let _ = send.send(failed);
        });

        let failed = recv
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the walk must end after a worker panics");
        assert!(failed, "a walk that lost a worker must fail");
        drop(tmp);
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_unreadable_dir_has_no_size() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, root) = tree();
        let locked = root.join("a/b");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // The superuser reads it anyway, which leaves nothing to check
        let readable = fs::read_dir(&locked).is_ok();
        let tree = walk(&root, OPTS, 2);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        assert_eq!(size(&tree, &locked), None);
        assert_eq!(size(&tree, &root.join("a")), Some(10));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_follow_symlinks_counts_files_inside_root_only() {
        let (_tmp, root) = tree();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("far.txt"), 7);
        std::os::unix::fs::symlink(root.join("a/b"), root.join("c/to-b")).unwrap();
        std::os::unix::fs::symlink(root.join("top.txt"), root.join("c/to-top")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("c/to-outside")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("far.txt"), root.join("c/to-far")).unwrap();

        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        let tree = walk(&root, opts, 2);
        // The file link counts, the directory link is counted where its target is
        assert_eq!(size(&tree, &root.join("c")), Some(1));
        assert_eq!(size(&tree, &root.join("a/b")), Some(100));
        assert_eq!(size(&tree, &root.join("c/to-b")), None);

        let tree = walk(&root, OPTS, 2);
        assert_eq!(size(&tree, &root.join("c")), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_symlink_cycle_terminates() {
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink(&root, root.join("a/b/to-root")).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("a/b/to-a")).unwrap();

        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        let tree = walk(&root, opts, 2);
        assert_eq!(size(&tree, &root.join("a")), Some(110));
        assert_eq!(size(&tree, &root.join("a/b")), Some(100));
    }
}
