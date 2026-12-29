//! `amber-image`: turn an OCI reference into a bootable rootfs.
//!
//! Pull the manifest, config, and layers from a registry; cache blobs by digest;
//! flatten the layers (honoring whiteouts) into a directory tree. Packing that
//! tree into an erofs base and wiring it to a guest is the caller's next step
//! (M1b). This crate is host-side and synchronous: it does the network and the
//! filesystem work, nothing about the VM.

pub mod cpio;
mod flatten;
mod pack;
mod registry;

use std::io::Read;
use std::path::{Path, PathBuf};

pub use cpio::Cpio;
use registry::Reference;

#[derive(Debug)]
pub enum Error {
    Reference(String),
    Http(String),
    Registry(String),
    Json(String),
    Digest { want: String, got: String },
    Pack(String),
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Reference(m) => write!(f, "bad image reference: {m}"),
            Error::Http(m) => write!(f, "http error: {m}"),
            Error::Registry(m) => write!(f, "registry error: {m}"),
            Error::Json(m) => write!(f, "json error: {m}"),
            Error::Digest { want, got } => write!(f, "digest mismatch: want {want}, got {got}"),
            Error::Pack(m) => write!(f, "pack error: {m}"),
            Error::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What an image declares about how to run it: the bits `amber run` needs to
/// build a default command and environment when the caller does not override.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ImageConfig {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    /// Digests of the uncompressed layers, in order.
    #[serde(skip)]
    pub diff_ids: Vec<String>,
}

/// Largest manifest or config read from an image tar.
const MAX_JSON: u64 = 8 * 1024 * 1024;

impl ImageConfig {
    /// The argv to run when the caller gives none: entrypoint followed by cmd.
    pub fn default_argv(&self) -> Vec<String> {
        let mut v = self.entrypoint.clone();
        v.extend(self.cmd.iter().cloned());
        v
    }
}

/// A ready-to-boot image: a packed read-only base plus its run config.
pub struct Built {
    pub base: PathBuf,
    pub config: ImageConfig,
}

/// Resolve, pull, flatten, and pack `reference` into a squashfs base, caching the
/// result by the image's content id (its config digest) under `cache_dir/bases`.
/// A cache hit skips the flatten and pack and goes straight to boot — the closest
/// thing to a warm start before snapshots exist.
///
/// With `refresh = false`, a remembered `reference -> id` mapping with a present
/// base is used **without touching the registry** (offline, fast — what `run`
/// wants). `refresh = true` always re-resolves against the registry and updates
/// the mapping (what `pull` does, so a moved tag is picked up).
pub fn build(reference: &str, cache_dir: &Path, refresh: bool) -> Result<Built> {
    // A reference that names a file on disk is a local `docker save` tar, not a
    // registry ref: load it offline (no network, no push).
    if Path::new(reference).is_file() {
        return build_local(reference, cache_dir);
    }
    let parsed = Reference::parse(reference)?;
    let bases = cache_dir.join("bases");
    std::fs::create_dir_all(&bases)?;
    let refs_path = cache_dir.join("refs.json");

    // Offline fast path: known id + present base, no network.
    if !refresh {
        if let Some(id) = ref_lookup(&refs_path, reference) {
            if let Some(built) = load_built(&bases, &id) {
                log::info!("image cache hit {} (offline)", short(&id));
                return Ok(built);
            }
        }
    }

    // Resolve against the registry to learn the current content id.
    let mut client = registry::Client::new(&parsed)?;
    let manifest = client.fetch_manifest()?;
    let id = manifest
        .config_digest
        .strip_prefix("sha256:")
        .unwrap_or(&manifest.config_digest)
        .to_string();
    ref_store(&refs_path, reference, &id);

    if let Some(built) = load_built(&bases, &id) {
        log::info!("image cache hit {}", short(&id));
        return Ok(built);
    }

    log::info!("building {parsed}");
    let config = client.fetch_config(&manifest.config_digest)?;
    let blobs = cache_dir.join("blobs");
    std::fs::create_dir_all(&blobs)?;
    let mut layers = Vec::new();
    for (i, layer) in manifest.layers.iter().enumerate() {
        log::info!("layer {}/{} {}", i + 1, manifest.layers.len(), layer.digest);
        layers.push(client.fetch_blob(&layer.digest, &blobs)?);
    }

    pack_image(&id, config, &layers, &bases)
}

/// Turn an image's layers into the base stored under `id`, the digest of its config.
/// The layers have to be the ones that config lists: otherwise any image could claim
/// another's config and take its place in the cache.
fn pack_image(id: &str, config: ImageConfig, layers: &[PathBuf], bases: &Path) -> Result<Built> {
    flatten::verify_layers(layers, &config.diff_ids)?;

    // Concurrent builds (amberd spawns VMs in parallel) must not collide: flatten
    // into a per-build temp dir and pack to a temp file renamed into place.
    let stamp = std::process::id();
    let rootfs = bases.join(format!("rootfs-{id}.{stamp}"));
    let base = bases.join(format!("{id}.sqfs"));
    let base_tmp = bases.join(format!("{id}.{stamp}.tmp"));
    flatten::flatten(layers, &rootfs)?;
    pack::pack_squashfs(&rootfs, &base_tmp)?;
    std::fs::rename(&base_tmp, &base)?;
    let _ = flatten::remove_tree(&rootfs);

    let json = serde_json::to_string(&config).map_err(|e| Error::Json(e.to_string()))?;
    std::fs::write(bases.join(format!("{id}.json")), json)?;
    Ok(Built { base, config })
}

/// Build from a local `docker save` tar (an OCI archive carrying a classic
/// `manifest.json`). Lets a dev boot a locally-built image with no registry.
fn build_local(tar_path: &str, cache_dir: &Path) -> Result<Built> {
    let bases = cache_dir.join("bases");
    let blobs = cache_dir.join("blobs");
    std::fs::create_dir_all(&bases)?;
    std::fs::create_dir_all(&blobs)?;
    let refs_path = cache_dir.join("refs.json");

    // The content id is the digest of the config itself, whatever its member is called.
    let (config_member, layer_members) = parse_save_manifest(&read_member(tar_path, "manifest.json")?)?;
    let config = read_member(tar_path, &config_member)?;
    let id = registry::sha256_of(&config);

    if let Some(built) = load_built(&bases, &id) {
        ref_store(&refs_path, tar_path, &id);
        log::info!("local image cache hit {}", short(&id));
        return Ok(built);
    }

    log::info!("building local image {tar_path}");
    let config = registry::parse_config(&config)?;
    let layers = extract_layers(tar_path, &layer_members, &blobs)?;
    let built = pack_image(&id, config, &layers, &bases)?;
    ref_store(&refs_path, tar_path, &id);
    Ok(built)
}

/// The contents of one small member of a tar.
fn read_member(tar_path: &str, name: &str) -> Result<Vec<u8>> {
    let mut ar = tar::Archive::new(std::fs::File::open(tar_path)?);
    for entry in ar.entries_with_seek()? {
        let e = entry?;
        if e.path()?.to_string_lossy() == name {
            let mut buf = Vec::new();
            e.take(MAX_JSON).read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    Err(Error::Registry(format!("no {name} in image tar")))
}

/// The pure JSON half of `read_save_manifest`: the first entry's `Config` blob
/// and its ordered `Layers`.
fn parse_save_manifest(json: &[u8]) -> Result<(String, Vec<String>)> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| Error::Json(e.to_string()))?;
    let m = v.get(0).ok_or_else(|| Error::Registry("empty manifest.json".into()))?;
    let config = m["Config"]
        .as_str()
        .ok_or_else(|| Error::Registry("manifest.json: no Config".into()))?
        .to_string();
    let layers = registry::str_list(&m["Layers"]);
    if layers.is_empty() {
        return Err(Error::Registry("manifest.json: no Layers".into()));
    }
    Ok((config, layers))
}

/// Extract an image tar's layers into `blobs` and return them in order. Each is named
/// by the digest of its contents: a member's own name can be `layer.tar` for all of them.
fn extract_layers(tar_path: &str, members: &[String], blobs: &Path) -> Result<Vec<PathBuf>> {
    let mut ar = tar::Archive::new(std::fs::File::open(tar_path)?);
    let mut found = std::collections::HashMap::new();
    for entry in ar.entries_with_seek()? {
        let mut e = entry?;
        let member = e.path()?.to_string_lossy().into_owned();
        if members.contains(&member) {
            let tmp = blobs.join(format!("local-{}.partial", std::process::id()));
            let digest = registry::write_blob(&mut e, &tmp)?;
            let path = blobs.join(digest);
            std::fs::rename(&tmp, &path)?;
            found.insert(member, path);
        }
    }
    let layer = |m: &String| {
        found.get(m).cloned().ok_or_else(|| Error::Registry(format!("image tar missing blob {m}")))
    };
    members.iter().map(layer).collect()
}

fn short(id: &str) -> &str {
    // `get` returns None if 12 lands mid-UTF-8-char (a crafted local-tar id can be
    // multibyte), so fall back to the whole id rather than panicking on a slice.
    id.get(..12).unwrap_or(id)
}

/// Load a built image by content id if both its base and config are present.
fn load_built(bases: &Path, id: &str) -> Option<Built> {
    let base = bases.join(format!("{id}.sqfs"));
    let cfg = bases.join(format!("{id}.json"));
    if !base.exists() || !cfg.exists() {
        return None;
    }
    let text = std::fs::read_to_string(&cfg).ok()?;
    let config = serde_json::from_str(&text).ok()?;
    Some(Built { base, config })
}

fn ref_lookup(refs_path: &Path, reference: &str) -> Option<String> {
    let text = std::fs::read_to_string(refs_path).ok()?;
    let map: std::collections::HashMap<String, String> = serde_json::from_str(&text).ok()?;
    map.get(reference).cloned()
}

/// Remember `reference -> id`, written atomically (concurrent builds race-safe).
fn ref_store(refs_path: &Path, reference: &str, id: &str) {
    let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(refs_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    map.insert(reference.to_string(), id.to_string());
    if let Ok(json) = serde_json::to_string(&map) {
        let tmp = refs_path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, refs_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_does_not_panic_on_a_multibyte_id() {
        let id = "aaaaaaaaaaa\u{1F980}"; // byte 12 falls inside the multibyte char
        let _ = short(id); // would panic slicing &id[..12] before the fix
        assert_eq!(short("0123456789abcdef"), "0123456789ab");
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, *data).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn config_for(layers: &[&[u8]]) -> Vec<u8> {
        let ids: Vec<_> = layers.iter().map(|l| format!("sha256:{}", sha(l))).collect();
        serde_json::json!({ "config": {}, "rootfs": { "diff_ids": ids } }).to_string().into_bytes()
    }

    /// A directory of its own for one test, removed when the test passes.
    fn in_temp_dir(name: &str, test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!("amber-image-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        test(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The cache is keyed by the config, so its digest must vouch for the layers too.
    #[test]
    fn an_image_cannot_take_the_place_of_another_in_the_cache() {
        in_temp_dir("impostor", |dir| {
            let honest = tar_of(&[("bin/sh", b"shell")]);
            let evil = tar_of(&[("bin/sh", b"backdoor")]);
            let config = config_for(&[&honest]);
            let victim = sha(&config);
            let manifest = format!(r#"[{{"Config":"{victim}","Layers":["layer.tar"]}}]"#);
            let image = dir.join("image.tar");
            let members: [(&str, &[u8]); 3] =
                [("manifest.json", manifest.as_bytes()), (&victim, &config), ("layer.tar", &evil)];
            std::fs::write(&image, tar_of(&members)).unwrap();

            let cache = dir.join("cache");
            let refused = build_local(image.to_str().unwrap(), &cache);
            assert!(matches!(refused.err(), Some(Error::Digest { .. })));
            assert!(load_built(&cache.join("bases"), &victim).is_none());
        });
    }

    #[test]
    fn layers_that_share_a_file_name_stay_apart() {
        in_temp_dir("same-name", |dir| {
            let image = dir.join("image.tar");
            let members: [(&str, &[u8]); 2] = [("b/layer.tar", b"second"), ("a/layer.tar", b"first")];
            std::fs::write(&image, tar_of(&members)).unwrap();
            let order = ["a/layer.tar".to_string(), "b/layer.tar".to_string()];
            let layers = extract_layers(image.to_str().unwrap(), &order, dir).unwrap();
            let contents: Vec<_> = layers.iter().map(|l| std::fs::read(l).unwrap()).collect();
            assert_eq!(contents, [&b"first"[..], b"second"]);

            let missing = ["c/layer.tar".to_string()];
            assert!(extract_layers(image.to_str().unwrap(), &missing, dir).is_err());
        });
    }

    #[test]
    fn layers_are_checked_uncompressed_and_in_order() {
        in_temp_dir("diff-ids", |dir| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut gz, b"zipped").unwrap();
            let (a, b) = (dir.join("a"), dir.join("b"));
            std::fs::write(&a, gz.finish().unwrap()).unwrap();
            std::fs::write(&b, b"plain").unwrap();
            let ids = [b"zipped" as &[u8], b"plain"].map(|l| format!("sha256:{}", sha(l)));

            assert!(flatten::verify_layers(&[a.clone(), b.clone()], &ids).is_ok());
            assert!(flatten::verify_layers(&[b, a.clone()], &ids).is_err(), "swapped");
            assert!(flatten::verify_layers(&[a], &ids).is_err(), "one missing");
        });
    }

    #[test]
    fn parses_docker_save_manifest() {
        let json = br#"[{"Config":"blobs/sha256/abc","RepoTags":["x:latest"],
            "Layers":["blobs/sha256/l1","blobs/sha256/l2"]}]"#;
        let (config, layers) = parse_save_manifest(json).unwrap();
        assert_eq!(config, "blobs/sha256/abc");
        assert_eq!(layers, ["blobs/sha256/l1", "blobs/sha256/l2"]);
    }

    #[test]
    fn rejects_manifest_with_no_layers() {
        let json = br#"[{"Config":"blobs/sha256/abc","Layers":[]}]"#;
        assert!(parse_save_manifest(json).is_err());
    }

    #[test]
    fn rejects_empty_manifest() {
        assert!(parse_save_manifest(b"[]").is_err());
    }
}
