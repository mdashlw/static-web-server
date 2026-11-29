// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Walk of the root directories that sums the size of every directory below them.
//!
//! The walk keeps its own stack rather than recursing, so a deep tree can't overflow the
//! worker thread's stack. Each canonical directory is read once: a directory reached again,
//! through a symlink or a nested root, reuses its size.

use std::fs::{self, DirEntry, ReadDir};
use std::path::{Path, PathBuf};

use super::{DirSizesOpts, SizeMap};

/// Computes the sizes of the directories below each of the canonical `roots`, without them.
pub(super) fn compute(roots: &[PathBuf], opts: DirSizesOpts) -> SizeMap {
    let mut sizes = SizeMap::new();
    for root in roots {
        // A root nested in another root was already walked as one of its directories
        if sizes.contains_key(root) {
            continue;
        }
        Walk {
            root,
            opts,
            sizes: &mut sizes,
            stack: Vec::new(),
        }
        .run();
    }
    sizes
}

/// A directory being read and the size of its entries read so far.
struct Frame {
    dir: PathBuf,
    entries: ReadDir,
    size: u64,
}

struct Walk<'a> {
    root: &'a Path,
    opts: DirSizesOpts,
    sizes: &'a mut SizeMap,
    stack: Vec<Frame>,
}

impl Walk<'_> {
    fn run(&mut self) {
        self.enter(self.root.to_path_buf());
        while let Some(frame) = self.stack.last_mut() {
            match frame.entries.next() {
                Some(Ok(entry)) => self.visit(&entry),
                Some(Err(err)) => {
                    tracing::debug!("unable to read entry of {:?}: {:?}", frame.dir, err);
                }
                None => self.leave(),
            }
        }
    }

    fn visit(&mut self, entry: &DirEntry) {
        let name = entry.file_name();
        if !self.opts.include_hidden && name.as_encoded_bytes().first() == Some(&b'.') {
            return;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) => {
                tracing::debug!("unable to read metadata of {:?}: {:?}", entry.path(), err);
                return;
            }
        };

        if meta.is_file() {
            self.add(meta.len());
        } else if meta.is_dir() {
            // The parent is canonical and the entry is no symlink, so the joined path is too
            if let Some(frame) = self.stack.last() {
                let dir = frame.dir.join(&name);
                self.enter(dir);
            }
        } else if self.opts.follow_symlinks && meta.file_type().is_symlink() {
            self.visit_symlink(&entry.path());
        }
    }

    /// Counts the target of a symlink as the listing shows it: only inside the root.
    fn visit_symlink(&mut self, link: &Path) {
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
        let meta = match fs::metadata(&target) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::debug!("unable to read metadata of {:?}: {:?}", target, err);
                return;
            }
        };

        if meta.is_file() {
            self.add(meta.len());
        } else if meta.is_dir() && !self.stack.iter().any(|frame| frame.dir == target) {
            // A link to a directory being read would loop forever, so it counts nothing
            self.enter(target);
        }
    }

    /// Starts reading the canonical directory `dir`, or counts its size when already known.
    fn enter(&mut self, dir: PathBuf) {
        if let Some(&size) = self.sizes.get(&dir) {
            self.add(size);
            return;
        }
        match fs::read_dir(&dir) {
            Ok(entries) => self.stack.push(Frame {
                dir,
                entries,
                size: 0,
            }),
            Err(err) => tracing::debug!("unable to read directory {:?}: {:?}", dir, err),
        }
    }

    /// Finishes the directory on top of the stack and adds its size to its parent.
    fn leave(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        // The root itself is never stored
        if self.stack.is_empty() {
            return;
        }
        self.add(frame.size);
        self.sizes.insert(frame.dir, frame.size);
    }

    fn add(&mut self, len: u64) {
        if let Some(frame) = self.stack.last_mut() {
            frame.size = frame.size.saturating_add(len);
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

    #[test]
    fn dir_sizes_sum_nested_files_without_root() {
        let (_tmp, root) = tree();
        let sizes = compute(std::slice::from_ref(&root), OPTS);

        assert_eq!(sizes.get(&root.join("a")), Some(&110));
        assert_eq!(sizes.get(&root.join("a/b")), Some(&100));
        assert_eq!(sizes.get(&root.join("c")), Some(&0));
        assert_eq!(sizes.get(&root.join("empty")), Some(&0));
        assert_eq!(sizes.get(&root.join("a/.hidden")), None);
        assert_eq!(sizes.get(&root), None);
        assert_eq!(sizes.len(), 4);
    }

    #[test]
    fn dir_sizes_include_hidden_counts_dotfiles() {
        let (_tmp, root) = tree();
        let opts = DirSizesOpts {
            include_hidden: true,
            ..OPTS
        };
        let sizes = compute(std::slice::from_ref(&root), opts);

        assert_eq!(sizes.get(&root.join("a")), Some(&1110));
        assert_eq!(sizes.get(&root.join("a/.hidden")), Some(&1000));
        assert_eq!(sizes.get(&root.join("c")), Some(&10000));
    }

    #[test]
    fn dir_sizes_nested_root_is_walked_once() {
        let (_tmp, root) = tree();
        let nested = root.join("a");
        let sizes = compute(&[root.clone(), nested.clone()], OPTS);

        assert_eq!(sizes.get(&nested), Some(&110));
        assert_eq!(sizes.get(&root), None);
    }

    #[test]
    fn dir_sizes_nested_root_alone_is_excluded() {
        let (_tmp, root) = tree();
        let nested = root.join("a");
        let sizes = compute(std::slice::from_ref(&nested), OPTS);

        assert_eq!(sizes.get(&nested), None);
        assert_eq!(sizes.get(&nested.join("b")), Some(&100));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_follow_symlinks_inside_root_only() {
        let (_tmp, root) = tree();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("far.txt"), 7);
        std::os::unix::fs::symlink(root.join("a/b"), root.join("c/to-b")).unwrap();
        std::os::unix::fs::symlink(root.join("top.txt"), root.join("c/to-top")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("c/to-outside")).unwrap();

        let opts = DirSizesOpts {
            follow_symlinks: true,
            ..OPTS
        };
        let sizes = compute(std::slice::from_ref(&root), opts);
        assert_eq!(sizes.get(&root.join("c")), Some(&101));
        assert_eq!(sizes.get(&root.join("a/b")), Some(&100));
        assert_eq!(sizes.get(&root.join("c/to-b")), None);

        let sizes = compute(std::slice::from_ref(&root), OPTS);
        assert_eq!(sizes.get(&root.join("c")), Some(&0));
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
        let sizes = compute(std::slice::from_ref(&root), opts);
        assert_eq!(sizes.get(&root.join("a")), Some(&110));
        assert_eq!(sizes.get(&root.join("a/b")), Some(&100));
        assert_eq!(sizes.get(&root), None);
    }
}
