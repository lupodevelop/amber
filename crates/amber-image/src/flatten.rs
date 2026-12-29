//! Flatten OCI layers into a single rootfs tree.
//!
//! Layers are gzipped tarballs applied in order. Most entries are extracted as
//! is; the special cases are OverlayFS-style whiteouts: a file named `.wh.<name>`
//! deletes `<name>` from the accumulated tree, and `.wh..wh..opq` marks its
//! directory opaque (drop everything inherited from lower layers). Entry types
//! that need root (device/fifo nodes) are skipped — a guest gets its `/dev` from
//! devtmpfs, not the image.

use crate::{Error, Result};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

const WH_PREFIX: &str = ".wh.";
const WH_OPAQUE: &str = ".wh..wh..opq";

/// Ceiling on total decompressed bytes written across all layers. A gzip layer
/// expands ~1000x, so without this a small malicious image fills the host disk.
const MAX_TOTAL_BYTES: u64 = 8 << 30; // 8 GiB

pub fn flatten(layers: &[PathBuf], dest: &Path) -> Result<()> {
    flatten_limited(layers, dest, MAX_TOTAL_BYTES)
}

/// Registry layers are gzipped; a local `docker save` tar is plain tar. Sniff the
/// gzip magic and pick the reader accordingly.
fn open_layer(layer: &Path) -> Result<Box<dyn Read>> {
    let mut file = fs::File::open(layer)?;
    let mut magic = [0u8; 2];
    let gzipped = file.read(&mut magic)? == 2 && magic == [0x1f, 0x8b];
    file.seek(SeekFrom::Start(0))?;
    Ok(if gzipped { Box::new(GzDecoder::new(file)) } else { Box::new(file) })
}

/// Check that `layers`, uncompressed, are the ones listed in `diff_ids`.
pub fn verify_layers(layers: &[PathBuf], diff_ids: &[String]) -> Result<()> {
    if layers.len() != diff_ids.len() {
        let (n, listed) = (layers.len(), diff_ids.len());
        return Err(Error::Registry(format!("image has {n} layers but its config lists {listed}")));
    }
    for (layer, want) in layers.iter().zip(diff_ids) {
        let mut hasher = Sha256::new();
        std::io::copy(&mut open_layer(layer)?.take(MAX_TOTAL_BYTES), &mut hasher)?;
        let got = format!("sha256:{}", hex::encode(hasher.finalize()));
        if got != *want {
            return Err(Error::Digest { want: want.clone(), got });
        }
    }
    Ok(())
}

fn flatten_limited(layers: &[PathBuf], dest: &Path, max_total: u64) -> Result<()> {
    if dest.exists() {
        remove_tree(dest)?;
    }
    fs::create_dir_all(dest)?;
    // Canonical root for the symlink-containment check below.
    let root = dest.canonicalize()?;
    let mut written: u64 = 0;
    // Set only once every layer is in: a read-only directory would refuse the
    // entries that come after it.
    let mut dir_modes = BTreeMap::new();

    for layer in layers {
        let mut archive = tar::Archive::new(open_layer(layer)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            let Some(rel) = sanitize(&path) else {
                log::debug!("skip unsafe path {}", path.display());
                continue;
            };

            // Whiteouts act on the accumulated tree rather than extracting.
            if let Some(name) = rel.file_name().and_then(|n| n.to_str()) {
                if name == WH_OPAQUE {
                    let dir = dest.join(rel.parent().unwrap_or(Path::new("")));
                    if within_root(&root, &dir.join("_")) {
                        clear_dir(&dir)?;
                    }
                    continue;
                }
                if let Some(target) = name.strip_prefix(WH_PREFIX) {
                    let victim = dest
                        .join(rel.parent().unwrap_or(Path::new("")))
                        .join(target);
                    if within_root(&root, &victim) {
                        remove_any(&victim)?;
                    }
                    continue;
                }
            }

            let out = dest.join(&rel);
            // A previous layer may have made a parent component a symlink that
            // escapes the tree; refuse to write through it (tar-symlink traversal).
            if !within_root(&root, &out) {
                log::debug!("skip {} (parent escapes rootfs)", out.display());
                continue;
            }
            written += extract(&mut entry, &out, &root, max_total - written)?;
            if entry.header().entry_type() == EntryType::Directory {
                dir_modes.insert(rel, entry.header().mode().unwrap_or(0o755));
            }
        }
    }

    // Children first, while their parents can still be searched. A path that no
    // longer resolves to itself was deleted or now goes through a symlink.
    for (rel, mode) in dir_modes.iter().rev() {
        let path = root.join(rel);
        if path.canonicalize().is_ok_and(|p| p == path) && path.is_dir() {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(*mode));
        }
    }
    Ok(())
}

/// True if writing `out` stays inside the rootfs: the deepest existing ancestor of
/// `out`'s parent, with symlinks resolved, must lie under `root` (already canonical).
/// Blocks the tar-symlink traversal where a layer makes a parent a symlink escaping
/// the tree and a later entry writes through it onto the host.
fn within_root(root: &Path, out: &Path) -> bool {
    let mut p = out.parent();
    while let Some(dir) = p {
        match dir.canonicalize() {
            Ok(c) => return c.starts_with(root),
            Err(_) => p = dir.parent(),
        }
    }
    false
}

/// Extract one entry. `root` is the canonical rootfs root; `budget` is the
/// remaining decompressed-byte allowance. Returns bytes written to disk.
fn extract<R: io::Read>(
    entry: &mut tar::Entry<R>,
    out: &Path,
    root: &Path,
    budget: u64,
) -> Result<u64> {
    let kind = entry.header().entry_type();
    let mode = entry.header().mode().unwrap_or(0o644);

    match kind {
        EntryType::Directory => {
            // Only a real directory is merged into. Anything else is replaced, a
            // symlink above all: it may point at a host directory.
            if !fs::symlink_metadata(out).is_ok_and(|md| md.is_dir()) {
                remove_any(out)?;
            }
            fs::create_dir_all(out)?;
        }
        EntryType::Regular | EntryType::Continuous => {
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            remove_any(out)?;
            let mut f = fs::File::create(out)?;
            // Copy at most budget+1 bytes; more means we've blown the ceiling.
            let n = io::copy(&mut entry.take(budget.saturating_add(1)), &mut f)?;
            if n > budget {
                return Err(crate::Error::Pack("image exceeds size limit".into()));
            }
            let _ = fs::set_permissions(out, fs::Permissions::from_mode(mode));
            return Ok(n);
        }
        EntryType::Symlink => {
            if let Some(target) = entry.link_name()? {
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_any(out)?;
                std::os::unix::fs::symlink(target, out)?;
            }
        }
        EntryType::Link => {
            // Hard link: target is relative to the rootfs root (out's ancestor).
            if let Some(target) = entry.link_name()? {
                if let Some(link_root) = rootfs_root(out, entry.path()?.as_ref()) {
                    let src = link_root.join(sanitize(&target).unwrap_or_default());
                    // hard_link/copy follow symlinks in `src`'s path components, so
                    // a hardlink through an in-image symlink could pull in a host
                    // file. Require the resolved source to stay inside the rootfs.
                    if !within_root(root, &src) {
                        log::debug!("skip hardlink {} (source escapes rootfs)", out.display());
                        return Ok(0);
                    }
                    if let Some(parent) = out.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    remove_any(out)?;
                    // Fall back to a copy if the link cannot be made.
                    if fs::hard_link(&src, out).is_err() {
                        let _ = fs::copy(&src, out);
                    }
                }
            }
        }
        // Device/fifo/other: not needed to run an image; the guest's devtmpfs
        // provides /dev. Skip rather than require root.
        _ => log::debug!("skip {:?} entry {}", kind, out.display()),
    }
    Ok(0)
}

/// Reject absolute paths and any `..` escape; strip leading `./`. Returns a path
/// guaranteed to stay within the rootfs when joined to it.
fn sanitize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The rootfs root for a given output path, by stripping the entry's relative
/// path back off the output path.
fn rootfs_root(out: &Path, entry_rel: &Path) -> Option<PathBuf> {
    let rel = sanitize(entry_rel)?;
    let mut root = out.to_path_buf();
    for _ in rel.components() {
        root = root.parent()?.to_path_buf();
    }
    Some(root)
}

/// Delete a flattened rootfs. A read-only directory refuses to lose its entries,
/// so every directory is made writable first.
pub fn remove_tree(root: &Path) -> Result<()> {
    fn unlock(dir: &Path) -> io::Result<()> {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                unlock(&entry.path())?;
            }
        }
        Ok(())
    }
    unlock(root)?;
    Ok(fs::remove_dir_all(root)?)
}

fn remove_any(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

fn clear_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        remove_any(&entry?.path())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use tar::{Builder, EntryType, Header};

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("amber-flatten-{}-{}", std::process::id(), name))
    }

    fn write_layer(path: &Path, build: impl FnOnce(&mut Builder<GzEncoder<Vec<u8>>>)) {
        let mut b = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        build(&mut b);
        let gz = b.into_inner().unwrap().finish().unwrap();
        fs::write(path, gz).unwrap();
    }

    fn reg(b: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, data: &[u8]) {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        b.append_data(&mut h, path, data).unwrap();
    }

    fn dir(b: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, mode: u32) {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Directory);
        h.set_mode(mode);
        h.set_size(0);
        b.append_data(&mut h, path, io::empty()).unwrap();
    }

    fn symlink(b: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, target: &Path) {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        b.append_link(&mut h, path, target).unwrap();
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn directory_entry_replaces_a_symlink_instead_of_following_it() {
        let outside = tmp("outside-5");
        let dest = tmp("dest-5");
        let layer = tmp("layer-5.tar.gz");
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        write_layer(&layer, |b| {
            symlink(b, "esc", &outside);
            dir(b, "esc", 0o777);
        });

        flatten(&[layer], &dest).unwrap();

        assert_eq!(mode_of(&outside), 0o700, "a layer changed a host directory");
        assert!(fs::symlink_metadata(dest.join("esc")).unwrap().is_dir());
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn read_only_directories_can_be_filled_by_any_layer() {
        let dest = tmp("dest-6");
        let (lower, upper) = (tmp("layer-6a.tar.gz"), tmp("layer-6b.tar.gz"));
        write_layer(&lower, |b| {
            dir(b, "opt", 0o555);
            dir(b, "opt/bin", 0o511);
            reg(b, "opt/bin/one", b"1");
        });
        write_layer(&upper, |b| reg(b, "opt/bin/two", b"2"));

        // Twice: the second run has to clear the read-only tree of the first.
        for _ in 0..2 {
            flatten(&[lower.clone(), upper.clone()], &dest).unwrap();
        }

        assert_eq!(fs::read(dest.join("opt/bin/one")).unwrap(), b"1");
        assert_eq!(fs::read(dest.join("opt/bin/two")).unwrap(), b"2");
        assert_eq!(mode_of(&dest.join("opt")), 0o555);
        assert_eq!(mode_of(&dest.join("opt/bin")), 0o511);
        remove_tree(&dest).unwrap();
        assert!(!dest.exists());
    }

    #[test]
    fn directory_modes_do_not_follow_a_symlink_from_a_later_layer() {
        let outside = tmp("outside-7");
        let dest = tmp("dest-7");
        let (lower, upper) = (tmp("layer-7a.tar.gz"), tmp("layer-7b.tar.gz"));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(outside.join("sub")).unwrap();
        for d in [outside.join("sub"), outside.clone()] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        write_layer(&lower, |b| {
            dir(b, "a", 0o777);
            dir(b, "a/sub", 0o777);
        });
        write_layer(&upper, |b| symlink(b, "a", &outside));

        flatten(&[lower, upper], &dest).unwrap();

        assert_eq!(mode_of(&outside), 0o700);
        assert_eq!(mode_of(&outside.join("sub")), 0o700);
        let _ = fs::remove_dir_all(&outside);
        remove_tree(&dest).unwrap();
        assert!(!outside.exists() && !dest.exists());
    }

    #[test]
    fn symlink_parent_traversal_is_blocked() {
        let outside = tmp("outside-1");
        let dest = tmp("dest-1");
        let layer = tmp("layer-1.tar.gz");
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dest);
        fs::create_dir_all(&outside).unwrap();

        // Layer: make `esc` a symlink to a dir OUTSIDE the rootfs, then write
        // `esc/pwned` through it. The write must NOT land in `outside`.
        write_layer(&layer, |b| {
            let mut h = Header::new_gnu();
            h.set_entry_type(EntryType::Symlink);
            h.set_mode(0o777);
            h.set_size(0);
            b.append_link(&mut h, "esc", &outside).unwrap();
            reg(b, "esc/pwned", b"PWNED");
        });

        flatten(&[layer], &dest).unwrap();

        assert!(!outside.join("pwned").exists(), "traversal wrote outside the rootfs");
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn hardlink_source_escape_is_blocked() {
        // H1: a hardlink whose target resolves through an in-image symlink to a
        // host path must NOT link/copy the host file into the rootfs.
        let outside = tmp("outside-3");
        let dest = tmp("dest-3");
        let layer = tmp("layer-3.tar.gz");
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dest);
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), b"TOPSECRET").unwrap();

        write_layer(&layer, |b| {
            // esc -> <outside> (absolute symlink, legitimate to create)
            let mut h = Header::new_gnu();
            h.set_entry_type(EntryType::Symlink);
            h.set_mode(0o777);
            h.set_size(0);
            b.append_link(&mut h, "esc", &outside).unwrap();
            // hardlink loot -> esc/secret (target relative to rootfs root)
            let mut hl = Header::new_gnu();
            hl.set_entry_type(EntryType::Link);
            hl.set_mode(0o644);
            hl.set_size(0);
            b.append_link(&mut hl, "loot", "esc/secret").unwrap();
        });

        flatten(&[layer], &dest).unwrap();

        let leaked = fs::read(dest.join("loot")).map(|d| d == b"TOPSECRET").unwrap_or(false);
        assert!(!leaked, "hardlink escaped rootfs and leaked host file");
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn oversized_extraction_is_rejected() {
        // H2: cumulative extracted bytes past the cap must fail closed.
        let dest = tmp("dest-4");
        let layer = tmp("layer-4.tar.gz");
        let _ = fs::remove_dir_all(&dest);
        write_layer(&layer, |b| {
            reg(b, "a", &vec![0u8; 1024]);
            reg(b, "b", &vec![0u8; 1024]);
        });

        let r = flatten_limited(std::slice::from_ref(&layer), &dest, 1024);
        assert!(r.is_err(), "extraction over cap should fail");
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn normal_files_still_extract() {
        let dest = tmp("dest-2");
        let layer = tmp("layer-2.tar.gz");
        let _ = fs::remove_dir_all(&dest);
        write_layer(&layer, |b| reg(b, "etc/hello", b"hi"));

        flatten(&[layer], &dest).unwrap();

        assert_eq!(fs::read(dest.join("etc/hello")).unwrap(), b"hi");
        let _ = fs::remove_dir_all(&dest);
    }
}
