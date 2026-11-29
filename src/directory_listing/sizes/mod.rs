// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Recursive sizes of the directories shown in listings.
//!
//! A background worker computes the sizes once on startup and saves them to a binary cache
//! file. The next start loads that file first, so listings show sizes before the walk ends.
//! Sizes are keyed by canonical directory path, so a directory reached through a symlink
//! shares the size of its target. The served root directories themselves are never stored.

mod file;
mod walk;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use crate::handler_opts::RequestHandlerOpts;
use crate::{Context, Result};

/// Directory sizes in bytes by canonical directory path.
pub(crate) type SizeMap = HashMap<PathBuf, u64>;

/// Options that decide which entries count towards a directory size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirSizesOpts {
    /// Count hidden files and directories (dotfiles).
    pub include_hidden: bool,
    /// Count the targets of symlinks that resolve inside the root directory.
    pub follow_symlinks: bool,
}

/// Recursive directory sizes shared by the directory listings.
///
/// The size of a directory is the sum of the lengths of the regular files below it, counting
/// the entries a listing would show under the same `DirSizesOpts`.
#[derive(Default)]
pub struct DirSizes {
    sizes: RwLock<Arc<SizeMap>>,
}

impl DirSizes {
    /// Computes the sizes of the directories below each of `roots`, without the roots.
    ///
    /// Each root must be canonical. It walks the whole tree on the calling thread.
    pub fn compute(roots: &[PathBuf], opts: DirSizesOpts) -> Self {
        let sizes = Self::default();
        sizes.replace(Arc::new(walk::compute(roots, opts)));
        sizes
    }

    /// Returns the size of the directory at the canonical path `dir`, `None` when unknown.
    pub fn get(&self, dir: &Path) -> Option<u64> {
        self.snapshot().get(dir).copied()
    }

    /// Returns the sizes known now, unaffected by a later `replace`.
    pub(crate) fn snapshot(&self) -> Arc<SizeMap> {
        Arc::clone(&self.sizes.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn replace(&self, sizes: Arc<SizeMap>) {
        *self.sizes.write().unwrap_or_else(PoisonError::into_inner) = sizes;
    }
}

/// Sizes of the subdirectories of one listed directory.
pub(crate) struct ListingSizes {
    sizes: Arc<SizeMap>,
    dir: PathBuf,
}

impl ListingSizes {
    /// Resolves the listed directory `dir`, `None` when no size is known or it can't be resolved.
    pub(crate) fn new(dir_sizes: Option<&DirSizes>, dir: &Path) -> Option<Self> {
        let sizes = dir_sizes?.snapshot();
        if sizes.is_empty() {
            return None;
        }
        // Keys are canonical: resolve the listed directory once, not every entry
        match dir.canonicalize() {
            Ok(dir) => Some(Self { sizes, dir }),
            Err(err) => {
                tracing::debug!("unable to resolve listed directory {:?}: {:?}", dir, err);
                None
            }
        }
    }

    /// Returns the size of the subdirectory `name`, which must not be a symlink.
    pub(crate) fn of_child(&self, name: &OsStr) -> Option<u64> {
        self.sizes.get(&self.dir.join(name)).copied()
    }

    /// Returns the size of the directory at the canonical path `dir`.
    pub(crate) fn of(&self, dir: &Path) -> Option<u64> {
        self.sizes.get(dir).copied()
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

/// Returns the canonical root directory and virtual host roots, sorted and without duplicates.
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
    // A root sorts before the roots nested in it, which its walk then covers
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

        let start = Instant::now();
        let computed = Arc::new(walk::compute(&self.roots, self.opts));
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
        let a = root.join("a").canonicalize().unwrap();
        wait_for(|| sizes.get(&a).is_some() && cache_file.exists());

        assert_eq!(sizes.get(&a), Some(64));
        assert_eq!(sizes.get(&a.join("b")), Some(64));
        assert_eq!(sizes.get(&root.canonicalize().unwrap()), None);

        let roots = served_roots(&handler_opts(&root)).unwrap();
        let key = file::CacheKey {
            roots: &roots,
            opts: DirSizesOpts {
                include_hidden: false,
                follow_symlinks: false,
            },
        };
        let saved = file::read(&cache_file, &key).unwrap().expect("cache saved");
        assert_eq!(saved, *sizes.snapshot());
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
}
