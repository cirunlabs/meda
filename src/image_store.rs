//! Content-addressed local image store.
//!
//! Image files live in `<asset_dir>/store/sha256/<hex>/` and are never
//! written again once installed, so every qcow2 overlay (VM rootfs or
//! template rootfs) that uses one as its backing file keeps seeing the
//! exact blocks it was created from. A tag directory
//! (`<asset_dir>/images/<registry>/<org>/<name>/<tag>/manifest.json`) is
//! only a pointer: its manifest carries the `digest` the tag currently
//! resolves to. Pulling a moved tag installs a new digest directory and
//! repoints the tag; the old directory stays until nothing references it.
//!
//! Tag directories written by meda v0.5.1 and earlier hold the image
//! files themselves and have no `digest`. [`resolve`] migrates such a
//! directory on first use: it hashes the files, hard-links them into the
//! store and repoints the tag. The legacy files stay where they are so
//! overlays created by older releases keep their backing file.

use crate::config::Config;
use crate::error::{Error, Result};
use crate::image::{ImageManifest, ImageRef};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// File in a VM dir naming the store digest its disk was created from.
pub const VM_IMAGE_DIGEST_FILE: &str = "image_digest";

/// An image resolved to one immutable digest directory.
pub struct LocalImage {
    pub digest: String,
    pub dir: PathBuf,
    pub manifest: ImageManifest,
}

impl LocalImage {
    /// Path of the base disk image, used as the backing file of overlays.
    pub fn base_image(&self) -> Result<PathBuf> {
        let file = self.manifest.artifacts.get("base_image").ok_or_else(|| {
            Error::Other("Image manifest missing base_image artifact".to_string())
        })?;
        let path = self.dir.join(file);
        if !path.exists() {
            return Err(Error::Other(format!(
                "Base image artifact '{}' not found in image",
                file
            )));
        }
        Ok(path)
    }
}

fn store_root(config: &Config) -> PathBuf {
    config.asset_dir.join("store")
}

/// Directory holding the files of `digest`. Rejects anything that is not
/// `sha256:<64 lowercase hex>`, so a digest read from a manifest or from
/// registry output can never point outside the store.
fn digest_dir(config: &Config, digest: &str) -> Result<PathBuf> {
    if !is_digest(digest) {
        return Err(Error::Other(format!("invalid image digest: {digest}")));
    }
    let hex = &digest["sha256:".len()..];
    Ok(store_root(config).join("sha256").join(hex))
}

/// Whether `s` is a digest the store accepts: `sha256:<64 lowercase hex>`.
pub fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(is_lower_hex))
}

/// Lowercase hexadecimal digit (what digests and digest prefixes use).
pub fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// Whether the store already holds `digest`.
pub fn contains(config: &Config, digest: &str) -> bool {
    digest_dir(config, digest)
        .map(|d| d.join("manifest.json").exists())
        .unwrap_or(false)
}

/// A fresh, empty directory on the store's filesystem to write an image
/// into before handing it to [`install`].
pub fn staging_dir(config: &Config) -> Result<PathBuf> {
    let dir = store_root(config)
        .join("tmp")
        .join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Move the fully written `staged` directory (artifacts plus
/// `manifest.json`) into the store as `digest` and point `image_ref`'s
/// tag at it. If the store already holds `digest`, `staged` is discarded
/// and the existing files are kept untouched.
pub fn install(
    config: &Config,
    image_ref: &ImageRef,
    digest: &str,
    staged: &Path,
) -> Result<LocalImage> {
    let dest = digest_dir(config, digest)?;
    if contains(config, digest) {
        fs::remove_dir_all(staged).ok();
    } else {
        ImageManifest::load(staged)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // The staged dir already holds its manifest, so the rename either
        // publishes a complete digest dir or nothing; dest is never partial.
        if let Err(e) = fs::rename(staged, &dest) {
            // A concurrent install of the same digest won the race.
            if !contains(config, digest) {
                return Err(e.into());
            }
            fs::remove_dir_all(staged).ok();
        }
    }
    point_tag(config, image_ref, digest)
}

/// Point `image_ref`'s tag at `digest`, which must already be in the store.
pub fn point_tag(config: &Config, image_ref: &ImageRef, digest: &str) -> Result<LocalImage> {
    let dir = digest_dir(config, digest)?;
    let mut manifest = ImageManifest::load(&dir)?;
    manifest.name = image_ref.name.clone();
    manifest.tag = image_ref.tag.clone();
    manifest.registry = image_ref.registry.clone();
    manifest.org = image_ref.org.clone();
    manifest.digest = Some(digest.to_string());

    // Write-then-rename so a reader never sees a half-written pointer.
    let tag_dir = image_ref.local_dir(config);
    fs::create_dir_all(&tag_dir)?;
    let tmp = tag_dir.join(format!("manifest.json.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, serde_json::to_string_pretty(&manifest)?)?;
    fs::rename(&tmp, tag_dir.join("manifest.json"))?;

    Ok(LocalImage {
        digest: digest.to_string(),
        dir,
        manifest,
    })
}

/// Hash an image directory's artifacts (names and contents, in name
/// order) into a store digest. Used for images that have no registry
/// digest: legacy tag dirs and images built locally.
fn content_digest(dir: &Path, manifest: &ImageManifest) -> Result<String> {
    let mut files: Vec<&String> = manifest.artifacts.values().collect();
    files.sort();
    files.dedup();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    for file in files {
        let path = dir.join(file);
        if !path.is_file() {
            continue;
        }
        hasher.update(file.as_bytes());
        hasher.update([0u8]);
        let mut f = fs::File::open(&path)?;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    let hex = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            use std::fmt::Write;
            let _ = write!(acc, "{b:02x}");
            acc
        });
    Ok(format!("sha256:{hex}"))
}

/// Install a locally built image (no registry digest) from `staged`,
/// keyed by the hash of its contents.
pub fn install_local(config: &Config, image_ref: &ImageRef, staged: &Path) -> Result<LocalImage> {
    let manifest = ImageManifest::load(staged)?;
    let digest = content_digest(staged, &manifest)?;
    install(config, image_ref, &digest, staged)
}

/// Resolve `image_ref`'s tag to its digest directory, migrating a legacy
/// tag directory into the store first.
pub fn resolve(config: &Config, image_ref: &ImageRef) -> Result<LocalImage> {
    let tag_dir = image_ref.local_dir(config);
    let manifest = ImageManifest::load(&tag_dir)?;
    match manifest.digest.clone() {
        Some(digest) => Ok(LocalImage {
            dir: digest_dir(config, &digest)?,
            digest,
            manifest,
        }),
        None => migrate_legacy(config, image_ref, &tag_dir, &manifest),
    }
}

/// Copy a v0.5.1 tag dir's files into the store without moving them:
/// hard links where possible (same filesystem, no extra space), a copy
/// otherwise. The originals stay in the tag dir as the backing files of
/// overlays created by older releases; nothing writes to them again.
fn migrate_legacy(
    config: &Config,
    image_ref: &ImageRef,
    tag_dir: &Path,
    manifest: &ImageManifest,
) -> Result<LocalImage> {
    log::info!(
        "migrating image {} into the content-addressed store (one-time)",
        image_ref.url()
    );
    let digest = content_digest(tag_dir, manifest)?;
    if contains(config, &digest) {
        return point_tag(config, image_ref, &digest);
    }
    let staged = staging_dir(config)?;
    for file in manifest.artifacts.values() {
        let src = tag_dir.join(file);
        if !src.is_file() {
            continue;
        }
        let dst = staged.join(file);
        if fs::hard_link(&src, &dst).is_err() {
            fs::copy(&src, &dst)?;
        }
    }
    let mut stored = ImageManifest::load(tag_dir)?;
    stored.digest = None;
    stored.save(&staged)?;
    install(config, image_ref, &digest, &staged)
}

/// Directory a tag's artifact file names are relative to, without
/// migrating anything (for read-only listings).
pub fn artifact_dir(config: &Config, tag_dir: &Path, manifest: &ImageManifest) -> PathBuf {
    manifest
        .digest
        .as_deref()
        .and_then(|d| digest_dir(config, d).ok())
        .unwrap_or_else(|| tag_dir.to_path_buf())
}

/// Record in `vm_dir` which image digest the VM's disk was created from,
/// so the store keeps that digest while the VM exists.
pub fn record_vm_image(vm_dir: &Path, image: &LocalImage) -> Result<()> {
    fs::write(vm_dir.join(VM_IMAGE_DIGEST_FILE), &image.digest)?;
    Ok(())
}

/// Digest recorded in `vm_dir` by [`record_vm_image`], if any.
pub fn vm_image_digest(vm_dir: &Path) -> Option<String> {
    fs::read_to_string(vm_dir.join(VM_IMAGE_DIGEST_FILE))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Every digest some tag or VM still points at.
fn referenced_digests(config: &Config) -> HashSet<String> {
    let mut refs = HashSet::new();
    let mut stack = vec![(config.asset_dir.join("images"), 0)];
    // images/<registry>/<org>/<name>/<tag>/manifest.json
    while let Some((dir, depth)) = stack.pop() {
        if depth == 4 {
            if let Ok(m) = ImageManifest::load(&dir) {
                refs.extend(m.digest);
            }
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().is_dir() {
                    stack.push((e.path(), depth + 1));
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&config.vm_root) {
        for e in entries.flatten() {
            refs.extend(vm_image_digest(&e.path()));
        }
    }
    refs
}

/// Remove `digest` from the store if no tag and no VM references it.
/// Returns the bytes freed.
pub fn remove_if_unreferenced(config: &Config, digest: &str) -> Result<u64> {
    if !contains(config, digest) || referenced_digests(config).contains(digest) {
        return Ok(0);
    }
    let dir = digest_dir(config, digest)?;
    let size = dir_size(&dir);
    fs::remove_dir_all(&dir)?;
    Ok(size)
}

/// Remove every store digest that no tag and no VM references.
/// Returns the removed digests and the bytes freed.
pub fn prune(config: &Config) -> Result<(Vec<String>, u64)> {
    let refs = referenced_digests(config);
    let mut removed = Vec::new();
    let mut freed = 0;
    if let Ok(entries) = fs::read_dir(store_root(config).join("sha256")) {
        for e in entries.flatten() {
            let digest = format!("sha256:{}", e.file_name().to_string_lossy());
            if digest_dir(config, &digest).is_err() || refs.contains(&digest) {
                continue;
            }
            freed += dir_size(&e.path());
            fs::remove_dir_all(e.path())?;
            removed.push(digest);
        }
    }
    Ok((removed, freed))
}

fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| match e.metadata() {
                    Ok(m) if m.is_dir() => dir_size(&e.path()),
                    Ok(m) => m.len(),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}
