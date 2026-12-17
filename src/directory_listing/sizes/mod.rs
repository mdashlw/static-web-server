// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Recursive sizes of the directories shown in listings.
//!
//! A background worker computes the sizes once on startup and saves them to a binary cache
//! file. The next start loads that file first, so listings show sizes before the walk ends.
//! Sizes are kept in one compact tree per root, walked with that root's containment, and a
//! listing looks them up in the tree of the root it is served from by canonical path, so a
//! symlink to a directory shows the size of its target. The root directories' own sizes are
//! never exposed.

mod file;
mod reach;
mod tree;
mod walk;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use crate::handler_opts::RequestHandlerOpts;
use crate::{Context, Result};

use tree::{NodeId, SizeIndex};

/// Options that decide which entries count towards a directory size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirSizesOpts {
    /// Count hidden files and directories (dotfiles).
    pub include_hidden: bool,
    /// Follow symlinks to files and directories inside the root directory.
    pub follow_symlinks: bool,
}

/// Recursive directory sizes shared by the directory listings.
///
/// The size of a directory is the sum of the lengths of the regular files reachable below it
/// under the same `DirSizesOpts`. With `follow_symlinks`, symlinks to directories inside the
/// root are followed (including targets under hidden directories), counted once per ancestor,
/// and shown with their target's size.
#[derive(Default)]
pub struct DirSizes {
    index: RwLock<Arc<SizeIndex>>,
}

impl DirSizes {
    /// Computes the sizes of the directories below each of `roots`, without the roots.
    ///
    /// Each root must be canonical. It walks the whole tree before returning. Fails only when
    /// a root has more than `u32::MAX` directories.
    pub fn compute(roots: &[PathBuf], opts: DirSizesOpts) -> Result<Self> {
        let sizes = Self::default();
        sizes.replace(Arc::new(SizeIndex::new(walk::compute(roots, opts)?)));
        Ok(sizes)
    }

    /// Returns the size of the directory at the canonical path `dir` below the canonical root
    /// directory `root`, `None` when unknown or `dir` is `root`.
    pub fn get(&self, root: &Path, dir: &Path) -> Option<u64> {
        self.snapshot().size(root, dir)
    }

    /// Returns the sizes known now, unaffected by a later `replace`.
    fn snapshot(&self) -> Arc<SizeIndex> {
        Arc::clone(&self.index.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn replace(&self, index: Arc<SizeIndex>) {
        *self.index.write().unwrap_or_else(PoisonError::into_inner) = index;
    }
}

/// Sizes of the subdirectories of one listed directory.
pub(crate) struct ListingSizes {
    index: Arc<SizeIndex>,
    tree: usize,
    node: NodeId,
}

impl ListingSizes {
    /// Finds the directory `dir` listed from the root directory `root`, `None` when no size
    /// is known below it.
    ///
    /// The root directory is canonical and, without `--follow-symlinks`, the security checks
    /// refuse paths through a symlink, so both are usually found as written. Otherwise they
    /// are resolved on disk: a root kept relative, a directory reached through a symlink or
    /// created after the walk.
    pub(crate) fn new(dir_sizes: Option<&DirSizes>, root: &Path, dir: &Path) -> Option<Self> {
        let index = dir_sizes?.snapshot();
        if index.is_empty() {
            return None;
        }
        let tree = match index.position(root) {
            Some(tree) => tree,
            None => index.position(&resolve(root)?)?,
        };
        let found = index.trees().get(tree)?;
        let node = match found.find(dir) {
            Some(node) => node,
            None => found.find(&resolve(dir)?)?,
        };
        Some(Self { index, tree, node })
    }

    /// Returns the size of the subdirectory `name`, which must not be a symlink.
    pub(crate) fn of_child(&self, name: &OsStr) -> Option<u64> {
        let tree = self.index.trees().get(self.tree)?;
        tree.size(tree.child(self.node, name)?)
    }

    /// Returns the size of the directory at the canonical path `dir` below the listing's root.
    pub(crate) fn of(&self, dir: &Path) -> Option<u64> {
        let tree = self.index.trees().get(self.tree)?;
        tree.size(tree.find(dir)?)
    }
}

/// Resolves a listing path not found as written.
#[cold]
fn resolve(path: &Path) -> Option<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Some(path),
        Err(err) => {
            tracing::debug!(
                "unable to resolve {:?} for directory sizes: {:?}",
                path,
                err
            );
            None
        }
    }
}

/// Initializes directory sizes and starts the worker that computes them.
///
/// It is disabled when `cache_file` is `None`. Fails when `cache_file` names a directory, its
/// directory or a root directory can't be resolved, or the worker thread can't be started.
pub fn init(cache_file: Option<&Path>, handler_opts: &mut RequestHandlerOpts) -> Result {
    let Some(cache_file) = cache_file else {
        tracing::info!(enabled = false, "directory listing sizes");
        return Ok(());
    };
    if !handler_opts.dir_listing {
        tracing::warn!("directory listing sizes ignored: directory listing is disabled");
        return Ok(());
    }

    if cache_file.file_name().is_none() || cache_file.is_dir() {
        bail!(
            "directory listing size cache {} is not a file path",
            cache_file.display()
        );
    }
    let cache_dir = match cache_file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if !cache_dir.is_dir() {
        bail!(
            "directory of the directory listing size cache {} was not found",
            cache_file.display()
        );
    }

    let roots = served_roots(handler_opts)?;
    let cache_dir = cache_dir.canonicalize().with_context(|| {
        format!(
            "unable to resolve directory of the directory listing size cache {}",
            cache_file.display()
        )
    })?;
    if roots.iter().any(|root| cache_dir.starts_with(root)) {
        tracing::warn!(
            "directory listing size cache {} is inside a root directory and may be served",
            cache_file.display()
        );
    }

    let sizes = Arc::new(DirSizes::default());
    let worker = Worker {
        sizes: Arc::clone(&sizes),
        cache_file: cache_file.to_owned(),
        roots,
        opts: DirSizesOpts {
            include_hidden: handler_opts.include_hidden,
            follow_symlinks: handler_opts.follow_symlinks,
        },
    };
    std::thread::Builder::new()
        .name("sws-dir-sizes".into())
        .spawn(move || worker.run())
        .with_context(|| "unable to start the directory listing sizes worker")?;

    handler_opts.dir_listing_sizes = Some(sizes);
    tracing::info!(
        enabled = true,
        cache_file = %cache_file.display(),
        "directory listing sizes"
    );
    Ok(())
}

/// Returns the canonical root directory and virtual host roots, sorted, without duplicates.
///
/// A root nested in another is kept: it is served with its own containment and hidden-file
/// checks, so the walk of the outer root can't stand in for its own.
fn served_roots(handler_opts: &RequestHandlerOpts) -> Result<Vec<PathBuf>> {
    let vhosts = handler_opts
        .advanced_opts
        .as_ref()
        .and_then(|advanced| advanced.virtual_hosts.as_deref())
        .unwrap_or_default();
    let mut roots = std::iter::once(&handler_opts.root_dir)
        .chain(vhosts.iter().map(|vhost| &vhost.root))
        .map(|root| {
            root.canonicalize().with_context(|| {
                format!(
                    "unable to resolve root directory {} for directory sizes",
                    root.display()
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// Background job that loads the cache file, computes the sizes, and saves them.
struct Worker {
    sizes: Arc<DirSizes>,
    cache_file: PathBuf,
    roots: Vec<PathBuf>,
    opts: DirSizesOpts,
}

impl Worker {
    fn run(self) {
        let key = file::CacheKey {
            roots: &self.roots,
            opts: self.opts,
        };

        match file::read(&self.cache_file, &key) {
            Ok(Some(cached)) => {
                tracing::info!(
                    "directory sizes loaded from {}: {} directories",
                    self.cache_file.display(),
                    cached.len()
                );
                self.sizes.replace(Arc::new(cached));
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(
                "directory size cache {} ignored: {:#}",
                self.cache_file.display(),
                err
            ),
        }

        tracing::info!(
            "directory sizes: walking {} root directories",
            self.roots.len()
        );
        let start = Instant::now();
        let computed = match walk::compute(&self.roots, self.opts) {
            Ok(trees) => Arc::new(SizeIndex::new(trees)),
            Err(err) => {
                tracing::error!("unable to compute directory sizes: {:#}", err);
                return;
            }
        };
        tracing::info!(
            "directory sizes computed in {:?}: {} directories",
            start.elapsed(),
            computed.len()
        );
        self.sizes.replace(Arc::clone(&computed));

        if let Err(err) = file::write(&self.cache_file, &key, &computed) {
            tracing::error!(
                "unable to save directory size cache {}: {:#}",
                self.cache_file.display(),
                err
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn handler_opts(root: &Path) -> RequestHandlerOpts {
        RequestHandlerOpts {
            root_dir: root.to_path_buf(),
            dir_listing: true,
            include_hidden: false,
            follow_symlinks: false,
            ..Default::default()
        }
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "worker timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn dir_sizes_init_computes_and_saves_cache_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("public");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/file.txt"), [0; 64]).unwrap();
        let cache_file = tmp.path().join("sizes.bin");

        let mut opts = handler_opts(&root);
        init(Some(&cache_file), &mut opts).unwrap();
        let sizes = opts.dir_listing_sizes.expect("sizes enabled");
        let canonical = root.canonicalize().unwrap();
        let a = canonical.join("a");
        wait_for(|| sizes.get(&canonical, &a).is_some() && cache_file.exists());

        assert_eq!(sizes.get(&canonical, &a), Some(64));
        assert_eq!(sizes.get(&canonical, &a.join("b")), Some(64));
        assert_eq!(sizes.get(&canonical, &canonical), None);

        let roots = served_roots(&handler_opts(&root)).unwrap();
        let key = file::CacheKey {
            roots: &roots,
            opts: DirSizesOpts {
                include_hidden: false,
                follow_symlinks: false,
            },
        };
        let saved = file::read(&cache_file, &key).unwrap().expect("cache saved");
        assert_eq!(saved.size(&canonical, &a), Some(64));
        assert_eq!(saved.size(&canonical, &a.join("b")), Some(64));
        assert_eq!(saved.len(), 2);
    }

    /// Sizes for `root`, which is not on disk: `a` (7 bytes) holding `b` (7 bytes).
    fn sizes_of_missing_root(root: &Path) -> DirSizes {
        let walked = |parent, name: &str, own_size| tree::WalkedDir {
            parent,
            name: OsStr::new(name).into(),
            own_size: Some(own_size),
        };
        let tree = tree::build(
            root.to_path_buf(),
            vec![walked(0, "", 0), walked(0, "a", 0), walked(1, "b", 7)],
        )
        .unwrap();
        let sizes = DirSizes::default();
        sizes.replace(Arc::new(SizeIndex::new(vec![tree])));
        sizes
    }

    #[test]
    fn dir_sizes_listing_lookup_does_not_resolve_known_dirs() {
        // A lookup that resolved the path on disk would miss here
        let root = PathBuf::from("/sws-dir-sizes-test-missing-root");
        let sizes = sizes_of_missing_root(&root);
        let listing = ListingSizes::new(Some(&sizes), &root, &root.join("a"));
        let listing = listing.expect("known directory is found without touching the disk");
        assert_eq!(listing.of_child(OsStr::new("b")), Some(7));
        assert_eq!(listing.of_child(OsStr::new("c")), None);
    }

    #[test]
    fn dir_sizes_init_without_cache_file_is_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut opts = handler_opts(tmp.path());
        init(None, &mut opts).unwrap();
        assert!(opts.dir_listing_sizes.is_none());
    }

    #[test]
    fn dir_sizes_init_without_dir_listing_is_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut opts = RequestHandlerOpts {
            dir_listing: false,
            ..handler_opts(tmp.path())
        };
        init(Some(&tmp.path().join("sizes.bin")), &mut opts).unwrap();
        assert!(opts.dir_listing_sizes.is_none());
    }

    #[test]
    fn dir_sizes_init_missing_cache_dir_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let mut opts = handler_opts(tmp.path());
        let cache_file = tmp.path().join("missing/sizes.bin");
        let err = init(Some(&cache_file), &mut opts).unwrap_err();
        assert!(format!("{err:#}").contains("was not found"), "{err:#}");
        assert!(opts.dir_listing_sizes.is_none());
    }

    #[test]
    fn dir_sizes_init_directory_as_cache_file_fails() {
        let tmp = tempfile::tempdir().unwrap();
        for cache_file in [tmp.path(), &tmp.path().join("..")] {
            let mut opts = handler_opts(tmp.path());
            let err = init(Some(cache_file), &mut opts).unwrap_err();
            assert!(format!("{err:#}").contains("is not a file path"), "{err:#}");
            assert!(opts.dir_listing_sizes.is_none());
        }
    }

    #[test]
    fn dir_sizes_served_roots_keep_nested_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("www");
        let nested = root.join("docs");
        let sibling = tmp.path().join("www-other");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let vhost = |root: &Path| crate::settings::VirtualHosts {
            host: crate::url_rules::RuleHost::parse("example.com").unwrap(),
            name: "example.com".into(),
            root: root.to_path_buf(),
        };
        let opts = RequestHandlerOpts {
            advanced_opts: Some(crate::settings::Advanced {
                virtual_hosts: Some(vec![vhost(&nested), vhost(&sibling)]),
                ..Default::default()
            }),
            ..handler_opts(&root)
        };

        let roots = served_roots(&opts).unwrap();
        assert_eq!(
            roots,
            [
                root.canonicalize().unwrap(),
                nested.canonicalize().unwrap(),
                sibling.canonicalize().unwrap()
            ]
        );
    }

    #[test]
    fn dir_sizes_served_roots_include_virtual_hosts_sorted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("b");
        let vhost_root = tmp.path().join("a");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&vhost_root).unwrap();

        let vhost = |root: &Path| crate::settings::VirtualHosts {
            host: crate::url_rules::RuleHost::parse("example.com").unwrap(),
            name: "example.com".into(),
            root: root.to_path_buf(),
        };
        let opts = RequestHandlerOpts {
            advanced_opts: Some(crate::settings::Advanced {
                virtual_hosts: Some(vec![vhost(&vhost_root), vhost(&root)]),
                ..Default::default()
            }),
            ..handler_opts(&root)
        };

        let roots = served_roots(&opts).unwrap();
        assert_eq!(
            roots,
            [
                vhost_root.canonicalize().unwrap(),
                root.canonicalize().unwrap()
            ]
        );
    }

    /// Options serving `root`, with a virtual host for each of `vhost_roots`.
    fn with_vhosts(root: &Path, vhost_roots: &[&Path]) -> RequestHandlerOpts {
        let vhosts = vhost_roots
            .iter()
            .enumerate()
            .map(|(i, vhost_root)| crate::settings::VirtualHosts {
                host: crate::url_rules::RuleHost::parse(&format!("site{i}.example")).unwrap(),
                name: format!("site{i}.example"),
                root: vhost_root.to_path_buf(),
            })
            .collect();
        RequestHandlerOpts {
            advanced_opts: Some(crate::settings::Advanced {
                virtual_hosts: Some(vhosts),
                ..Default::default()
            }),
            ..handler_opts(root)
        }
    }

    #[test]
    fn dir_sizes_init_sizes_nested_root_under_hidden_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("www");
        let vhost_root = root.join(".sites/a");
        std::fs::create_dir_all(vhost_root.join("x")).unwrap();
        std::fs::write(vhost_root.join("x/f.txt"), [0; 10]).unwrap();
        let cache_file = tmp.path().join("sizes.bin");

        let mut opts = with_vhosts(&root, &[&vhost_root]);
        init(Some(&cache_file), &mut opts).unwrap();
        let sizes = opts.dir_listing_sizes.expect("sizes enabled");
        wait_for(|| cache_file.exists());

        // The walk of `www` skips the hidden `.sites`, which the virtual host still serves
        let vhost_root = vhost_root.canonicalize().unwrap();
        assert_eq!(sizes.get(&vhost_root, &vhost_root.join("x")), Some(10));
    }

    #[cfg(unix)]
    #[test]
    fn dir_sizes_nested_root_counts_only_links_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("www");
        let site = root.join("site");
        std::fs::create_dir_all(site.join("z")).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::write(root.join("shared/s.bin"), [0; 100]).unwrap();
        std::os::unix::fs::symlink(root.join("shared"), site.join("z/to-shared")).unwrap();

        let roots = served_roots(&with_vhosts(&root, &[&site])).unwrap();
        let opts = DirSizesOpts {
            include_hidden: false,
            follow_symlinks: true,
        };
        let sizes = DirSizes::compute(&roots, opts).unwrap();

        let (root, site) = (root.canonicalize().unwrap(), site.canonicalize().unwrap());
        assert_eq!(sizes.get(&root, &site.join("z")), Some(100));
        // The virtual host refuses the link, which leaves its root
        assert_eq!(sizes.get(&site, &site.join("z")), Some(0));
    }
}
