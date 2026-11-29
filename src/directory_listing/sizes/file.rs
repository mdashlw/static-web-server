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
//! version  u32      1
//! options  u8       bit 0: include hidden, bit 1: follow symlinks
//! roots    u32 count, then each root as a path
//! sizes    u64 count, then each as a path and a u64 size
//! path     u32 byte length, then the bytes (`as_bytes` on Unix, UTF-16 on Windows, UTF-8 elsewhere)
//! ```
//!
//! A file computed for other roots or options is ignored. The file is written beside its
//! final path and renamed over it, so a reader never sees a partial file.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use super::{DirSizesOpts, SizeMap};
use crate::{Context, Result};

const MAGIC: &[u8; 8] = b"SWSDSIZE";
const VERSION: u32 = 1;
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
pub(super) fn read(path: &Path, key: &CacheKey<'_>) -> Result<Option<SizeMap>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    decode(&mut BufReader::new(file), key)
}

/// Saves `sizes` computed for `key` to `path`, replacing the file atomically.
pub(super) fn write(path: &Path, key: &CacheKey<'_>, sizes: &SizeMap) -> Result {
    let mut tmp_name = path.file_name().unwrap_or_default().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let result = write_file(&tmp_path, key, sizes)
        .and_then(|()| fs::rename(&tmp_path, path).with_context(|| "unable to replace the file"));
    if result.is_err() {
        // Best effort: the temporary file is useless once writing failed
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn write_file(path: &Path, key: &CacheKey<'_>, sizes: &SizeMap) -> Result {
    let file = File::create(path)
        .with_context(|| format!("unable to create temporary file {}", path.display()))?;
    let mut out = BufWriter::new(file);
    encode(&mut out, key, sizes)?;
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    Ok(())
}

fn encode(out: &mut impl Write, key: &CacheKey<'_>, sizes: &SizeMap) -> Result {
    out.write_all(MAGIC)?;
    out.write_all(&VERSION.to_le_bytes())?;
    out.write_all(&[encode_opts(key.opts)])?;

    out.write_all(&u32::try_from(key.roots.len())?.to_le_bytes())?;
    for root in key.roots {
        encode_path(out, root)?;
    }

    out.write_all(&u64::try_from(sizes.len())?.to_le_bytes())?;
    for (dir, size) in sizes {
        encode_path(out, dir)?;
        out.write_all(&size.to_le_bytes())?;
    }
    out.flush()?;
    Ok(())
}

fn decode(input: &mut impl Read, key: &CacheKey<'_>) -> Result<Option<SizeMap>> {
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

    let sizes_len = u64::from_le_bytes(read_array(input)?);
    let mut sizes = SizeMap::new();
    for _ in 0..sizes_len {
        let dir = decode_path(input)?;
        let size = u64::from_le_bytes(read_array(input)?);
        sizes.insert(dir, size);
    }

    if input.read(&mut [0])? != 0 {
        bail!("unexpected data after the last directory");
    }
    Ok(Some(sizes))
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

    const OPTS: DirSizesOpts = DirSizesOpts {
        include_hidden: false,
        follow_symlinks: true,
    };

    fn sample() -> (Vec<PathBuf>, SizeMap) {
        let roots = vec![PathBuf::from("/srv/www"), PathBuf::from("/srv/other")];
        let sizes = SizeMap::from([
            (PathBuf::from("/srv/www/a"), 42),
            (PathBuf::from("/srv/www/a/spécial dir"), u64::MAX),
            (PathBuf::from("/srv/other/b"), 0),
        ]);
        (roots, sizes)
    }

    fn encoded(key: &CacheKey<'_>, sizes: &SizeMap) -> Vec<u8> {
        let mut buf = Vec::new();
        encode(&mut buf, key, sizes).unwrap();
        buf
    }

    #[test]
    fn size_cache_round_trips() {
        let (roots, sizes) = sample();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sizes);
        assert_eq!(decode(&mut buf.as_slice(), &key).unwrap(), Some(sizes));
    }

    #[test]
    fn size_cache_for_other_roots_or_options_is_ignored() {
        let (roots, sizes) = sample();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sizes);

        let other_roots = [PathBuf::from("/srv/www")];
        let other = CacheKey {
            roots: &other_roots,
            opts: OPTS,
        };
        assert_eq!(decode(&mut buf.as_slice(), &other).unwrap(), None);

        let other = CacheKey {
            roots: &roots,
            opts: DirSizesOpts {
                include_hidden: true,
                ..OPTS
            },
        };
        assert_eq!(decode(&mut buf.as_slice(), &other).unwrap(), None);
    }

    #[test]
    fn size_cache_corrupt_file_is_rejected() {
        let (roots, sizes) = sample();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let buf = encoded(&key, &sizes);

        let truncated = &buf[..buf.len() - 1];
        assert!(decode(&mut &truncated[..], &key).is_err());

        let mut trailing = buf.clone();
        trailing.push(0);
        assert!(decode(&mut trailing.as_slice(), &key).is_err());

        let mut bad_magic = buf.clone();
        bad_magic[0] = b'X';
        assert!(decode(&mut bad_magic.as_slice(), &key).is_err());

        let mut bad_version = buf;
        bad_version[MAGIC.len()] = 2;
        assert!(decode(&mut bad_version.as_slice(), &key).is_err());
    }

    #[test]
    fn size_cache_oversized_path_length_is_rejected() {
        let (roots, _) = sample();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };
        let mut buf = MAGIC.to_vec();
        buf.extend_from_slice(&VERSION.to_le_bytes());
        buf.push(encode_opts(OPTS));
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        let err = decode(&mut buf.as_slice(), &key).unwrap_err();
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
    }

    #[test]
    fn size_cache_file_write_then_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sizes.bin");
        let (roots, sizes) = sample();
        let key = CacheKey {
            roots: &roots,
            opts: OPTS,
        };

        assert_eq!(read(&path, &key).unwrap(), None);
        write(&path, &key, &sizes).unwrap();
        assert_eq!(read(&path, &key).unwrap(), Some(sizes));
        assert!(!tmp.path().join("sizes.bin.tmp").exists());
    }
}
