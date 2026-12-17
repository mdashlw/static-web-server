// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Binary cache file of the directory sizes.
//!
//! Layout, integers little-endian:
//!
//! ```text
//! magic    8 bytes  "SWSDSIZE"
//! version  u32      4
//! options  u8       bit 0: include hidden, bit 1: follow symlinks
//! roots    u32 count, then each root as a path
//! trees    one per root: u32 node count, then each node breadth-first as a name,
//!          a u64 size and a u32 child count (the first node is the root, with an empty name),
//!          then a u32 bridge count and that many sorted u32 bridge node ids
//! path     u32 byte length, then the bytes (`as_bytes` on Unix, UTF-16 on Windows, UTF-8 elsewhere)
//! ```
//!
//! Each directory name is stored once, not its whole path. A file computed for other roots
//! or options is ignored. The file is written beside its final path and renamed over it, so a
//! reader never sees a partial file.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use super::DirSizesOpts;
use super::tree::{DirTree, Node, SizeIndex};
use crate::{Context, Result};

const MAGIC: &[u8; 8] = b"SWSDSIZE";
const VERSION: u32 = 4;
/// Nodes allocated up front at most, so a corrupt count can't reserve much memory.
const MAX_PREALLOCATED_NODES: usize = 1 << 16;
/// Upper bound of an encoded path, far above any OS path limit, so a corrupt length fails fast.
const MAX_PATH_LEN: u32 = 1 << 20;

/// What the sizes in a cache file were computed for.
#[derive(Debug)]
pub(super) struct CacheKey<'a> {
    pub(super) roots: &'a [PathBuf],
    pub(super) opts: DirSizesOpts,
}

/// Reads the sizes saved in `path` for `key`.
///
/// Returns `Ok(None)` when the file doesn't exist or was computed for another key.
pub(super) fn read(path: &Path, key: &CacheKey<'_>) -> Result<Option<SizeIndex>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    decode(&mut BufReader::new(file), key)
}

/// Saves `sizes` computed for `key` to `path`, replacing the file atomically.
pub(super) fn write(path: &Path, key: &CacheKey<'_>, sizes: &SizeIndex) -> Result {
    let mut tmp_name = path.file_name().unwrap_or_default().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let result = write_file(&tmp_path, key, sizes)
        .and_then(|()| fs::rename(&tmp_path, path).with_context(|| "unable to replace the file"));
    if result.is_err()
        && let Err(err) = fs::remove_file(&tmp_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!("unable to remove {:?}: {:?}", tmp_path, err);
    }
    result
}

fn write_file(path: &Path, key: &CacheKey<'_>, sizes: &SizeIndex) -> Result {
    let file = File::create(path)
        .with_context(|| format!("unable to create temporary file {}", path.display()))?;
    let mut out = BufWriter::new(file);
    encode(&mut out, key, sizes)?;
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    Ok(())
}

fn encode(out: &mut impl Write, key: &CacheKey<'_>, sizes: &SizeIndex) -> Result {
    let roots: Vec<&Path> = sizes.trees().iter().map(DirTree::root).collect();
    if roots != key.roots {
        bail!("sizes were computed for other root directories");
    }
    out.write_all(MAGIC)?;
    out.write_all(&VERSION.to_le_bytes())?;
    out.write_all(&[encode_opts(key.opts)])?;

    out.write_all(&u32::try_from(roots.len())?.to_le_bytes())?;
    for root in roots {
        encode_path(out, root)?;
    }
    for tree in sizes.trees() {
        out.write_all(&u32::try_from(tree.nodes().len())?.to_le_bytes())?;
        for node in tree.nodes() {
            encode_path(out, Path::new(&node.name))?;
            out.write_all(&node.size.to_le_bytes())?;
            out.write_all(&node.child_count.to_le_bytes())?;
        }
        out.write_all(&u32::try_from(tree.bridge_nodes().len())?.to_le_bytes())?;
        for &id in tree.bridge_nodes() {
            out.write_all(&id.to_le_bytes())?;
        }
    }
    out.flush()?;
    Ok(())
}

fn decode(input: &mut impl Read, key: &CacheKey<'_>) -> Result<Option<SizeIndex>> {
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        bail!("not a directory size cache file");
    }
    let version = u32::from_le_bytes(read_array(input)?);
    if version != VERSION {
        bail!("unsupported version {version}");
    }
    let [opts] = read_array(input)?;
    if opts != encode_opts(key.opts) {
        return Ok(None);
    }

    let roots_len = u32::from_le_bytes(read_array(input)?);
    let mut roots = Vec::new();
    for _ in 0..roots_len {
        roots.push(decode_path(input)?);
    }
    if roots != key.roots {
        return Ok(None);
    }

    let mut trees = Vec::with_capacity(roots.len());
    for root in roots {
        trees.push(decode_tree(input, root)?);
    }

    if input.read(&mut [0])? != 0 {
        bail!("unexpected data after the last directory");
    }
    Ok(Some(SizeIndex::new(trees)))
}

fn decode_tree(input: &mut impl Read, root: PathBuf) -> Result<DirTree> {
    let len = usize::try_from(u32::from_le_bytes(read_array(input)?))?;
    let mut nodes = Vec::with_capacity(len.min(MAX_PREALLOCATED_NODES));
    for _ in 0..len {
        let name = decode_path(input)?.into_os_string().into_boxed_os_str();
        let size = u64::from_le_bytes(read_array(input)?);
        let child_count = u32::from_le_bytes(read_array(input)?);
        nodes.push(Node {
            name,
            size,
            first_child: 0,
            child_count,
        });
    }
    let bridges_len = usize::try_from(u32::from_le_bytes(read_array(input)?))?;
    if bridges_len >= len {
        bail!("bridge directory count {bridges_len} out of range");
    }
    let mut bridge_nodes = Vec::with_capacity(bridges_len.min(MAX_PREALLOCATED_NODES));
    for _ in 0..bridges_len {
        bridge_nodes.push(u32::from_le_bytes(read_array(input)?));
    }
    DirTree::from_breadth_first(root, nodes, bridge_nodes)
        .with_context(|| "directories don't form a valid tree")
}

fn encode_opts(opts: DirSizesOpts) -> u8 {
    u8::from(opts.include_hidden) | u8::from(opts.follow_symlinks) << 1
}

fn encode_path(out: &mut impl Write, path: &Path) -> Result {
    let bytes = path_to_bytes(path)?;
    let len = u32::try_from(bytes.len())
        .ok()
        .filter(|len| *len <= MAX_PATH_LEN)
        .with_context(|| format!("path too long: {}", path.display()))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(&bytes)?;
    Ok(())
}

fn decode_path(input: &mut impl Read) -> Result<PathBuf> {
    let len = u32::from_le_bytes(read_array(input)?);
    if len > MAX_PATH_LEN {
        bail!("path length {len} out of range");
    }
    let mut bytes = vec![0; usize::try_from(len)?];
    input.read_exact(&mut bytes)?;
    path_from_bytes(bytes)
}

fn read_array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Result<std::borrow::Cow<'_, [u8]>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes().into())
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(windows)]
fn path_to_bytes(path: &Path) -> Result<std::borrow::Cow<'_, [u8]>> {
    use std::os::windows::ffi::OsStrExt;
    let bytes = path
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    Ok(bytes.into())
}

#[cfg(windows)]
fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if bytes.len() % 2 != 0 {
        bail!("invalid UTF-16 path length {}", bytes.len());
    }
    let wide = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    Ok(std::ffi::OsString::from_wide(&wide).into())
}

#[cfg(not(any(unix, windows)))]
fn path_to_bytes(path: &Path) -> Result<std::borrow::Cow<'_, [u8]>> {
    let path = path
        .to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))?;
    Ok(path.as_bytes().into())
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf> {
    Ok(String::from_utf8(bytes)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory_listing::sizes::tree::{self, WalkedDir, arbitrary};
    use proptest::prelude::*;
    use std::ffi::OsStr;

    proptest! {
        #[test]
        fn size_cache_decode_arbitrary_bytes_never_panics(
            bytes in proptest::collection::vec(any::<u8>(), 0..512),
        ) {
            let roots = roots();
            let key = CacheKey { roots: &roots, opts: OPTS };
            let _ = decode(&mut bytes.as_slice(), &key);
        }

        #[test]
        fn size_cache_decode_corrupted_file_never_panics(
            edits in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
            cut in any::<prop::sample::Index>(),
        ) {
            let roots = roots();
            let key = CacheKey { roots: &roots, opts: OPTS };
            let mut buf = encoded(&key, &sample());
            for (at, byte) in edits {
                let at = at.index(buf.len());
                buf[at] = byte;
            }
            buf.truncate(cut.index(buf.len() + 1));
            if let Ok(Some(index)) = decode(&mut buf.as_slice(), &key) {
                // A file that still decodes gives a tree that can be searched
                let _ = index.size(Path::new("/srv/www"), Path::new("/srv/www/a/spécial dir"));
                let _ = index.len();
            }
        }

        #[test]
        fn size_cache_round_trips_any_tree(dirs in arbitrary::walk(200)) {
            let root = PathBuf::from("/srv/www");
            let expected: Vec<_> = (1..dirs.len())
                .filter_map(|id| arbitrary::expected(&root, &dirs, id))
                .collect();
            let roots = vec![root.clone()];
            let key = CacheKey { roots: &roots, opts: OPTS };
            let index = SizeIndex::new(vec![tree::build(root, dirs).unwrap()]);

            let buf = encoded(&key, &index);
            let decoded = decode(&mut buf.as_slice(), &key).unwrap().unwrap();
            prop_assert_eq!(decoded.len(), expected.len());
            for (path, size) in expected {
                prop_assert_eq!(decoded.size(&roots[0], &path), Some(size));
            }
        }
    }

    const OPTS: DirSizesOpts = DirSizesOpts {
        include_hidden: false,
        follow_symlinks: true,
    };

    fn walked(parent: u32, name: &str, own_size: u64) -> WalkedDir {
        WalkedDir {
            parent,
            name: OsStr::new(name).into(),
            own_size: Some(own_size),
        }
    }

    fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/srv/other"), PathBuf::from("/srv/www")]
    }

    fn sample() -> SizeIndex {
        let other = tree::build(
            PathBuf::from("/srv/other"),
            vec![walked(0, "", 1), walked(0, "b", 0)],
        )
        .unwrap();
        let www = tree::build(
            PathBuf::from("/srv/www"),
            vec![
                walked(0, "", 5),
                walked(0, "a", 42),
                walked(1, "spécial dir", u64::MAX - 42),
            ],
        )
        .unwrap();
        SizeIndex::new(vec![other, www])
    }

    fn assert_sample(index: &SizeIndex) {
        let www = Path::new("/srv/www");
        assert_eq!(index.size(www, Path::new("/srv/www/a")), Some(u64::MAX));
        assert_eq!(
            index.size(www, Path::new("/srv/www/a/spécial dir")),
            Some(u64::MAX - 42)
        );
        let other = Path::new("/srv/other");
        assert_eq!(index.size(other, Path::new("/srv/other/b")), Some(0));
        assert_eq!(index.size(www, www), None);
        assert_eq!(index.size(other, Path::new("/srv/www/a")), None);
        assert_eq!(index.len(), 3);
    }

    fn encoded(key: &CacheKey<'_>, sizes: &SizeIndex) -> Vec<u8> {
        let mut buf = Vec::new();
        encode(&mut buf, key, sizes).unwrap();
        buf
    }

    #[test]
    fn size_cache_round_trips() {
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sample());
        let decoded = decode(&mut buf.as_slice(), &key).unwrap().unwrap();
        assert_sample(&decoded);
    }

    #[test]
    fn size_cache_stores_each_name_once() {
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sample());
        let needle = "spécial dir".as_bytes();
        let count = buf.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!(count, 1);
        assert!(!buf.windows(b"/srv/www/a".len()).any(|w| w == b"/srv/www/a"));
    }

    #[test]
    fn size_cache_for_other_roots_or_options_is_ignored() {
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sample());

        let other_roots = [PathBuf::from("/srv/www")];
        let other = CacheKey {
            roots: &other_roots,
            opts: OPTS,
        };
        assert!(decode(&mut buf.as_slice(), &other).unwrap().is_none());

        let other = CacheKey {
            roots: &roots,
            opts: DirSizesOpts {
                include_hidden: true,
                ..OPTS
            },
        };
        assert!(decode(&mut buf.as_slice(), &other).unwrap().is_none());
    }

    #[test]
    fn size_cache_encode_for_other_roots_fails() {
        let other_roots = [PathBuf::from("/srv/www")];
        let key = CacheKey {
            roots: &other_roots,
            opts: OPTS,
        };
        assert!(encode(&mut Vec::new(), &key, &sample()).is_err());
    }

    #[test]
    fn size_cache_corrupt_file_is_rejected() {
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sample());

        let truncated = &buf[..buf.len() - 1];
        assert!(decode(&mut &truncated[..], &key).is_err());

        let mut trailing = buf.clone();
        trailing.push(0);
        assert!(decode(&mut trailing.as_slice(), &key).is_err());

        let mut bad_magic = buf.clone();
        bad_magic[0] = b'X';
        assert!(decode(&mut bad_magic.as_slice(), &key).is_err());

        let mut bad_version = buf.clone();
        bad_version[MAGIC.len()] = 2;
        assert!(decode(&mut bad_version.as_slice(), &key).is_err());

        // The child count of the last node, right before the 4-byte bridge count
        let mut bad_shape = buf;
        let at = bad_shape.len() - 8;
        bad_shape[at] = 1;
        let Err(err) = decode(&mut bad_shape.as_slice(), &key) else {
            panic!("corrupt tree must be rejected");
        };
        assert!(format!("{err:#}").contains("valid tree"), "{err:#}");
    }

    #[test]
    fn size_cache_oversized_path_length_is_rejected() {
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let mut buf = MAGIC.to_vec();
        buf.extend_from_slice(&VERSION.to_le_bytes());
        buf.push(encode_opts(OPTS));
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        let Err(err) = decode(&mut buf.as_slice(), &key) else {
            panic!("oversized length must be rejected");
        };
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
    }

    #[test]
    fn size_cache_round_trips_bridge_nodes() {
        let root = PathBuf::from("/srv/www");
        let bridge = |parent, name: &str| WalkedDir {
            parent,
            name: OsStr::new(name).into(),
            own_size: None,
        };
        let tree = tree::build_with_symlinks(
            root.clone(),
            vec![
                walked(0, "", 0),
                walked(0, "public", 0),
                bridge(0, ".backing"),
                bridge(2, "store"),
                walked(3, "data", 1500),
            ],
            &[(1, 4)],
            &[],
        )
        .unwrap();
        let roots = vec![root.clone()];
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let index = SizeIndex::new(vec![tree]);
        let buf = encoded(&key, &index);
        let decoded = decode(&mut buf.as_slice(), &key).unwrap().unwrap();
        assert_eq!(decoded.size(&root, &root.join("public")), Some(1500));
        assert_eq!(
            decoded.size(&root, &root.join(".backing/store/data")),
            Some(1500)
        );
        assert_eq!(decoded.size(&root, &root.join(".backing")), None);
        assert_eq!(decoded.size(&root, &root.join(".backing/store")), None);
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn size_cache_file_write_then_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sizes.bin");
        let roots = roots();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };

        assert!(read(&path, &key).unwrap().is_none());
        write(&path, &key, &sample()).unwrap();
        assert_sample(&read(&path, &key).unwrap().unwrap());
        assert!(!tmp.path().join("sizes.bin.tmp").exists());
    }
}
