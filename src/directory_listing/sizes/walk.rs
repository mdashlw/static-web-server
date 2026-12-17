// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Parallel walk of the root directories that sums the size of every directory below them.
//!
//! Workers share a queue of directories. Each reads a directory to the end, closes it, and
//! queues its subdirectories, so a worker holds one open directory at a time however deep
//! the tree is. Directories are told apart from files by the entry type the OS returns with
//! the entry, so only files cost a `stat`. When `follow_symlinks` is set, symlinks to
//! directories inside the root are followed (including targets under hidden directories),
//! deduplicated by canonical path, and included in their parent's size without double-counting
//! shared targets or following direct ancestor cycles. Symlinks to files inside the root are
//! recorded by target, so a file is counted once however many links reach it.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, DirEntry};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::DirSizesOpts;
use super::tree::{self, DirTree, FileLink, NodeId, WalkedDir};
use crate::Result;

/// Upper bound of the walk threads, which share the CPUs with the server.
const MAX_WORKERS: usize = 8;
/// Direct children stored as a linear list before promoting a directory to a hash map.
const CHILD_MAP_THRESHOLD: usize = 16;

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
    if walk.opts.follow_symlinks {
        return build_with_symlinks(walk, found);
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

fn build_with_symlinks(walk: Walk<'_>, found: Vec<Found>) -> Result<DirTree> {
    let root = walk.root;
    let trie = walk
        .queue
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .trie;
    let mut dirs = trie.into_walked_dirs();
    let mut symlink_edges = Vec::new();
    let mut file_links = Vec::new();
    for found in found {
        for (id, size) in found.sizes {
            if let Some(slot) = dirs.get_mut(id as usize) {
                slot.own_size = Some(size);
            }
        }
        symlink_edges.extend(found.symlink_edges);
        file_links.extend(found.file_links);
    }
    tree::build_with_symlinks(root.to_path_buf(), dirs, &symlink_edges, &file_links)
}

struct Job {
    id: NodeId,
    dir: PathBuf,
}

struct Queue {
    jobs: Vec<Job>,
    /// Jobs queued or being read; the walk ends when it reaches `0`.
    pending: usize,
    /// Compact path trie populated only when `follow_symlinks` is set so real paths and
    /// symlink targets reaching the same directory are walked once without storing whole paths.
    trie: PathTrie,
}

/// Compact trie of canonical paths below the root, storing each directory name once.
///
/// Every node's parent is inserted before its children, so `parent < id` always holds.
#[derive(Default)]
struct PathTrie {
    nodes: Vec<TrieNode>,
    children: Vec<ChildIndex>,
}

struct TrieNode {
    parent: NodeId,
    name: Box<OsStr>,
    /// Whether this directory was queued to be walked (false for unwalked bridge ancestors).
    queued: bool,
}

/// Boxed behind `ChildIndex::Map` so leaves and small directories stay 24 bytes.
struct ChildMap(HashMap<Box<OsStr>, NodeId>);

enum ChildIndex {
    Empty,
    List(Vec<NodeId>),
    Map(Box<ChildMap>),
}

impl PathTrie {
    fn new_rooted() -> Self {
        Self {
            nodes: vec![TrieNode {
                parent: 0,
                name: Box::default(),
                queued: true,
            }],
            children: vec![ChildIndex::Empty],
        }
    }

    fn find_child(&self, parent: NodeId, name: &OsStr) -> Option<NodeId> {
        match &self.children[parent as usize] {
            ChildIndex::Empty => None,
            ChildIndex::List(ids) => ids
                .iter()
                .copied()
                .find(|&id| self.nodes[id as usize].name.as_ref() == name),
            ChildIndex::Map(map) => map.0.get(name).copied(),
        }
    }

    fn insert_child(&mut self, parent: NodeId, name: Box<OsStr>, queued: bool) -> Option<NodeId> {
        let id = NodeId::try_from(self.nodes.len()).ok()?;
        let parent_idx = parent as usize;
        match &mut self.children[parent_idx] {
            ChildIndex::Empty => {
                self.children[parent_idx] = ChildIndex::List(vec![id]);
            }
            ChildIndex::List(ids) if ids.len() < CHILD_MAP_THRESHOLD => {
                ids.push(id);
            }
            ChildIndex::List(ids) => {
                let mut map = HashMap::with_capacity(ids.len() + 1);
                for &existing in ids.iter() {
                    map.insert(self.nodes[existing as usize].name.clone(), existing);
                }
                map.insert(name.clone(), id);
                self.children[parent_idx] = ChildIndex::Map(Box::new(ChildMap(map)));
            }
            ChildIndex::Map(map) => {
                map.0.insert(name.clone(), id);
            }
        }
        self.nodes.push(TrieNode {
            parent,
            name,
            queued,
        });
        self.children.push(ChildIndex::Empty);
        Some(id)
    }

    /// Interns a direct subdirectory `name` of `parent` and marks it queued.
    ///
    /// Returns `(id, newly_queued)`, or `None` when the node limit is reached.
    fn intern_child(&mut self, parent: NodeId, name: Box<OsStr>) -> Option<(NodeId, bool)> {
        if let Some(id) = self.find_child(parent, &name) {
            let slot = &mut self.nodes[id as usize];
            let newly_queued = !slot.queued;
            slot.queued = true;
            return Some((id, newly_queued));
        }
        let id = self.insert_child(parent, name, true)?;
        Some((id, true))
    }

    /// Interns a canonical directory path under `root`, creating unqueued bridge nodes for
    /// missing ancestors, and marks the directory itself queued when `queue` is set.
    ///
    /// Returns `(id, newly_queued)`, `(0, false)` for `root` itself or a path that is not a
    /// canonical descendant of `root`, or `None` when the node limit is reached.
    fn intern_path(&mut self, root: &Path, dir: &Path, queue: bool) -> Option<(NodeId, bool)> {
        let Ok(rel) = dir.strip_prefix(root) else {
            return Some((0, false));
        };
        let mut cur: NodeId = 0;
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Some((0, false));
            };
            cur = match self.find_child(cur, name) {
                Some(id) => id,
                None => self.insert_child(cur, name.into(), false)?,
            };
        }
        if !queue || cur == 0 {
            return Some((cur, false));
        }
        let slot = &mut self.nodes[cur as usize];
        let newly_queued = !slot.queued;
        slot.queued = true;
        Some((cur, newly_queued))
    }

    /// Moves all nodes into `WalkedDir` entries, dropping the child lookup tables.
    fn into_walked_dirs(self) -> Vec<WalkedDir> {
        drop(self.children);
        self.nodes
            .into_iter()
            .map(|node| WalkedDir {
                parent: node.parent,
                name: node.name,
                own_size: None,
            })
            .collect()
    }
}

/// What one worker found: directories by walk id, sizes of each directory read, and, when
/// following symlinks, symlink-to-directory edges `(from, target)` and symlinks to files.
#[derive(Default)]
struct Found {
    dirs: Vec<(NodeId, FoundDir)>,
    sizes: Vec<(NodeId, u64)>,
    symlink_edges: Vec<(NodeId, NodeId)>,
    file_links: Vec<FileLink>,
}

struct FoundDir {
    parent: NodeId,
    name: Box<OsStr>,
}

/// The entries of one directory that matter to its size.
struct DirContents {
    files_size: u64,
    subdirs: Vec<Box<OsStr>>,
    symlink_dirs: Vec<PathBuf>,
    /// Canonical targets of symlinks to files, with their lengths.
    symlink_files: Vec<(PathBuf, u64)>,
}

/// Finishes a job when dropped, so a worker that panics mid-directory still releases it and
/// the other workers stop instead of waiting for it forever.
///
/// A worker never holds the queue lock while a guard is alive: `next_job` runs before the
/// guard exists and `finish_job` only when the guard finishes or drops. Otherwise the drop
/// would deadlock.
struct JobGuard<'w, 'a> {
    walk: &'w Walk<'a>,
    jobs: Vec<Job>,
    done: bool,
}

impl Drop for JobGuard<'_, '_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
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
        let trie = if opts.follow_symlinks {
            PathTrie::new_rooted()
        } else {
            PathTrie::default()
        };
        Self {
            root,
            opts,
            queue: Mutex::new(Queue {
                jobs: vec![Job {
                    id: 0,
                    dir: root.to_path_buf(),
                }],
                pending: 1,
                trie,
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
                done: false,
            };
            let Some(contents) = self.read(&job.dir) else {
                continue;
            };
            found.sizes.push((job.id, contents.files_size));
            if self.opts.follow_symlinks {
                self.finish_job_with_symlinks(&job, contents, &mut found);
                guard.done = true;
            } else {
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

    fn finish_job_with_symlinks(&self, job: &Job, contents: DirContents, found: &mut Found) {
        let mut queue = self.lock();
        let mut added = 0usize;
        for name in contents.subdirs {
            let path = job.dir.join(&*name);
            let Some((id, newly_queued)) = queue.trie.intern_child(job.id, name) else {
                self.too_many.store(true, Ordering::Relaxed);
                break;
            };
            if newly_queued {
                queue.jobs.push(Job { id, dir: path });
                added += 1;
            }
        }
        for target in contents.symlink_dirs {
            let Some((id, newly_queued)) = queue.trie.intern_path(self.root, &target, true) else {
                self.too_many.store(true, Ordering::Relaxed);
                break;
            };
            if newly_queued {
                queue.jobs.push(Job { id, dir: target });
                added += 1;
            }
            found.symlink_edges.push((job.id, id));
        }
        for (target, len) in contents.symlink_files {
            let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
                continue;
            };
            let Some((dir, _)) = queue.trie.intern_path(self.root, dir, false) else {
                self.too_many.store(true, Ordering::Relaxed);
                break;
            };
            found.file_links.push(FileLink {
                from: job.id,
                dir,
                name: name.into(),
                len,
                is_counted_in_dir: self.opts.include_hidden || !is_hidden(name),
            });
        }
        queue.pending = queue.pending - 1 + added;
        let wake = added > 0 || queue.pending == 0 || self.failed.load(Ordering::Relaxed);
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
            symlink_dirs: Vec::new(),
            symlink_files: Vec::new(),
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
        if !self.opts.include_hidden && is_hidden(&name) {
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
            self.visit_symlink(&entry.path(), contents);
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

    /// Records the target of a symlink to a file or directory inside the root.
    fn visit_symlink(&self, link: &Path, contents: &mut DirContents) {
        let target = match link.canonicalize() {
            Ok(target) => target,
            Err(err) => {
                tracing::debug!("unable to resolve symlink {:?}: {:?}", link, err);
                return;
            }
        };
        if !target.starts_with(self.root) {
            return;
        }
        match fs::metadata(&target) {
            Ok(meta) if meta.is_file() => {
                contents.symlink_files.push((target, meta.len()));
            }
            Ok(meta) if meta.is_dir() => {
                if target != self.root {
                    contents.symlink_dirs.push(target);
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!("unable to read metadata of {:?}: {:?}", target, err);
            }
        }
    }
}

/// Returns whether `name` is a dotfile, which is left out unless hidden files are included.
fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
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
        for follow_symlinks in [false, true] {
            let (tmp, root) = tree();
            for i in 0..20 {
                fs::create_dir_all(root.join(format!("many/d{i}"))).unwrap();
            }
            let (send, recv) = std::sync::mpsc::channel();
            // A hung walk would block the test forever, so wait for it from here
            std::thread::spawn(move || {
                let opts = DirSizesOpts {
                    follow_symlinks,
                    ..OPTS
                };
                let walk = Walk {
                    panic_on: Some(OsStr::new("b")),
                    ..Walk::new(&root, opts)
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
    }

    #[test]
    fn dir_sizes_deep_and_wide_tree_with_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        // Deep chain (60 levels)
        let mut deep = root.join("deep");
        for i in 0..60 {
            deep = deep.join(format!("l{i}"));
        }
        write(&deep.join("leaf.bin"), 1234);

        // Wide directory (> CHILD_MAP_THRESHOLD to exercise HashMap promotion)
        let wide = root.join("wide");
        for i in 0..40 {
            write(&wide.join(format!("c{i:03}/f.bin")), i + 1);
        }

        #[cfg(unix)]
        {
            write(&root.join(".hidden/bucket/item.bin"), 500);
            std::os::unix::fs::symlink(root.join(".hidden/bucket"), deep.join("link")).unwrap();
        }

        let opts = DirSizesOpts {
            include_hidden: false,
            follow_symlinks: true,
        };
        let tree = walk(&root, opts, MAX_WORKERS);
        let expected_wide: u64 = (1..=40).sum();
        assert_eq!(size(&tree, &wide), Some(expected_wide));
        assert_eq!(size(&tree, &wide.join("c025")), Some(26));
        #[cfg(unix)]
        {
            assert_eq!(size(&tree, &root.join("deep")), Some(1734));
            assert_eq!(size(&tree, &deep), Some(1734));
            assert_eq!(size(&tree, &root.join(".hidden")), None);
        }
        #[cfg(not(unix))]
        {
            assert_eq!(size(&tree, &root.join("deep")), Some(1234));
            assert_eq!(size(&tree, &deep), Some(1234));
        }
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
        // Both file and directory links inside root count; links outside root do not
        assert_eq!(size(&tree, &root.join("c")), Some(101));
        assert_eq!(size(&tree, &root.join("a/b")), Some(100));
        assert_eq!(size(&tree, &root.join("c/to-b")), None);

        let tree = walk(&root, OPTS, 2);
        assert_eq!(size(&tree, &root.join("c")), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_follow_symlinks_walks_targets_under_hidden_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join(".backing/store/data/file.bin"), 1000);
        write(&root.join(".backing/store/data/sub/part.bin"), 500);
        write(&root.join(".backing/store/data/.secret.txt"), 9999);
        write(&root.join(".backing/store/unlinked/skip.bin"), 8888);
        fs::create_dir(root.join("public")).unwrap();
        std::os::unix::fs::symlink(root.join(".backing/store/data"), root.join("public/data"))
            .unwrap();

        let opts = DirSizesOpts {
            include_hidden: false,
            follow_symlinks: true,
        };
        for workers in [1, 4] {
            let tree = walk(&root, opts, workers);
            assert_eq!(size(&tree, &root.join("public")), Some(1500));
            assert_eq!(size(&tree, &root.join(".backing/store/data")), Some(1500));
            assert_eq!(
                size(&tree, &root.join(".backing/store/data/sub")),
                Some(500)
            );
            // Hidden ancestors are structural bridges only; unlinked hidden dirs are never walked
            assert_eq!(size(&tree, &root.join(".backing")), None);
            assert_eq!(size(&tree, &root.join(".backing/store")), None);
            assert_eq!(size(&tree, &root.join(".backing/store/unlinked")), None);
            assert_eq!(tree.len(), 3);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_follow_symlinks_handles_nested_chained_and_diamond_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join(".hidden/x/top.bin"), 10);
        write(&root.join(".hidden/x/y/sub.bin"), 20);
        write(&root.join(".hidden/z/deep.bin"), 30);
        std::os::unix::fs::symlink(root.join(".hidden/z"), root.join(".hidden/x/y/to-z")).unwrap();

        fs::create_dir(root.join("cat")).unwrap();
        std::os::unix::fs::symlink(root.join(".hidden/x"), root.join("cat/l1")).unwrap();
        std::os::unix::fs::symlink(root.join(".hidden/x/y"), root.join("cat/l2")).unwrap();
        std::os::unix::fs::symlink(root.join(".hidden/x"), root.join("cat/l3")).unwrap();

        let opts = DirSizesOpts {
            include_hidden: false,
            follow_symlinks: true,
        };
        for workers in [1, 4] {
            let tree = walk(&root, opts, workers);
            // Diamond and overlapping targets are counted once
            assert_eq!(size(&tree, &root.join("cat")), Some(60));
            assert_eq!(size(&tree, &root.join(".hidden/x")), Some(60));
            assert_eq!(size(&tree, &root.join(".hidden/x/y")), Some(50));
            assert_eq!(size(&tree, &root.join(".hidden/z")), Some(30));
            assert_eq!(size(&tree, &root.join(".hidden")), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_mutual_symlink_cycle_terminates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join("x/fx.txt"), 10);
        write(&root.join("y/fy.txt"), 20);
        std::os::unix::fs::symlink(root.join("y"), root.join("x/to-y")).unwrap();
        std::os::unix::fs::symlink(root.join("x"), root.join("y/to-x")).unwrap();

        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        let tree = walk(&root, opts, 2);
        assert_eq!(size(&tree, &root.join("x")), Some(30));
        assert_eq!(size(&tree, &root.join("y")), Some(30));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_unreadable_symlink_target_has_no_size() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join(".hidden/locked/secret.txt"), 50);
        write(&root.join("pub/ok.txt"), 7);
        std::os::unix::fs::symlink(root.join(".hidden/locked"), root.join("pub/to-locked"))
            .unwrap();
        let locked = root.join(".hidden/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&locked).is_ok();
        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        let tree = walk(&root, opts, 2);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        assert_eq!(size(&tree, &locked), None);
        assert_eq!(size(&tree, &root.join("pub")), Some(7));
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

    #[cfg(unix)]
    #[test]
    fn dir_sizes_follow_symlinks_counts_each_linked_file_once() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root.join("d/sub/f.bin"), 10);
        symlink(root.join("d/sub/f.bin"), root.join("d/to-f")).unwrap();
        write(&root.join("files/x.bin"), 7);
        fs::create_dir_all(root.join("p/a")).unwrap();
        fs::create_dir_all(root.join("p/b")).unwrap();
        symlink(root.join("files/x.bin"), root.join("p/a/to-x")).unwrap();
        symlink(root.join("files/x.bin"), root.join("p/b/to-x")).unwrap();
        symlink(root.join("files/x.bin"), root.join("p/b/again")).unwrap();
        write(&root.join(".store/secret.bin"), 5);
        fs::create_dir_all(root.join("g/sub")).unwrap();
        symlink(root.join(".store/secret.bin"), root.join("g/to-secret")).unwrap();
        symlink(root.join(".store/secret.bin"), root.join("g/sub/to-secret")).unwrap();
        write(&root.join("h/.dot"), 3);
        symlink(root.join("h/.dot"), root.join("h/to-dot")).unwrap();

        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        for workers in [1, 4] {
            let tree = walk(&root, opts, workers);
            // A link to a file the directory already holds adds nothing
            assert_eq!(size(&tree, &root.join("d")), Some(10));
            assert_eq!(size(&tree, &root.join("d/sub")), Some(10));
            // Links to one file from several directories count it once in their parent
            assert_eq!(size(&tree, &root.join("p/b")), Some(7));
            assert_eq!(size(&tree, &root.join("p")), Some(7));
            // Files under a hidden directory that is never walked
            assert_eq!(size(&tree, &root.join("g")), Some(5));
            assert_eq!(size(&tree, &root.join("g/sub")), Some(5));
            // A hidden file is not counted by its directory, only through the link
            assert_eq!(size(&tree, &root.join("h")), Some(3));
        }
    }
}
