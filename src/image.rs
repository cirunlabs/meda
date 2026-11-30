use crate::chunking::{ChunkInfo, ChunkMetadata, FileChunker};
use crate::config::Config;
use crate::error::{Error, Result};
// Note: download_file will be used when implementing actual registry pulling
use crate::vm;
use log::info;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct RunOptions<'a> {
    pub vm_name: Option<&'a str>,
    pub registry: Option<&'a str>,
    pub org: Option<&'a str>,
    pub user_data_path: Option<&'a str>,
    pub no_start: bool,
    pub resources: crate::vm::VmResources,
    pub disk_format: crate::util::DiskFormat,
    /// Windows only: auto-login as `cirun` with a fresh per-VM password,
    /// for interactive-mode runners. Always cold-boots.
    pub windows_autologon: bool,
}

/// Whether `run` should take the legacy cold-boot path instead of the
/// snapshot/restore fast path. `cold` is an explicit opt-out (restored
/// snapshots break nested virtualization in the guest); `no_start` also
/// implies cold because snapshot/restore always leaves the VM running.
pub fn use_cold_boot(cold: bool, no_start: bool) -> bool {
    cold || no_start
}

#[derive(Serialize)]
pub struct ImageInfo {
    pub name: String,
    pub tag: String,
    pub registry: String,
    pub org: String,
    pub size: String,
    pub created: String,
    /// Guest OS (`linux` or `windows`), see [`crate::guest::GuestOs`].
    pub os: String,
}

#[derive(Serialize)]
pub struct ImageResult {
    pub success: bool,
    pub message: String,
}

#[derive(Serialize, Deserialize)]
pub struct ImageManifest {
    pub name: String,
    pub tag: String,
    pub registry: String,
    pub org: String,
    pub artifacts: HashMap<String, String>, // artifact_type -> file_path
    pub metadata: HashMap<String, String>,
    pub created: u64,
    /// Store digest this tag points at. Absent in tag dirs written by
    /// meda v0.5.1 and earlier, which hold the image files themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

pub struct ImageRef {
    pub registry: String,
    pub org: String,
    pub name: String,
    pub tag: String,
}

impl ImageRef {
    pub fn parse(image: &str, default_registry: &str, default_org: &str) -> Result<Self> {
        let parts: Vec<&str> = image.split('/').collect();

        let (registry, org, name_tag) = match parts.len() {
            1 => (default_registry, default_org, parts[0]),
            2 => {
                if parts[0].contains('.') || parts[0] == "ghcr.io" {
                    // registry/image:tag
                    (parts[0], default_org, parts[1])
                } else {
                    // org/image:tag
                    (default_registry, parts[0], parts[1])
                }
            }
            3 => (parts[0], parts[1], parts[2]),
            _ => return Err(Error::InvalidImageName(image.to_string())),
        };

        let (name, tag) = if let Some(idx) = name_tag.find(':') {
            (&name_tag[..idx], &name_tag[idx + 1..])
        } else {
            (name_tag, "latest")
        };

        Ok(ImageRef {
            registry: registry.to_string(),
            org: org.to_string(),
            name: name.to_string(),
            tag: tag.to_string(),
        })
    }

    pub fn url(&self) -> String {
        format!("{}/{}/{}:{}", self.registry, self.org, self.name, self.tag)
    }

    pub fn local_dir(&self, config: &Config) -> PathBuf {
        config
            .asset_dir
            .join("images")
            .join(self.registry.replace(".", "_"))
            .join(&self.org)
            .join(&self.name)
            .join(&self.tag)
    }
}

impl ImageManifest {
    pub fn load(image_dir: &Path) -> Result<Self> {
        let manifest_path = image_dir.join("manifest.json");
        if !manifest_path.exists() {
            return Err(Error::ImageNotFound("manifest.json not found".to_string()));
        }

        let content = fs::read_to_string(manifest_path)?;
        let manifest: ImageManifest = serde_json::from_str(&content)?;
        Ok(manifest)
    }

    pub fn save(&self, image_dir: &Path) -> Result<()> {
        fs::create_dir_all(image_dir)?;
        let manifest_path = image_dir.join("manifest.json");
        let content = serde_json::to_string_pretty(self)?;
        fs::write(manifest_path, content)?;
        Ok(())
    }
}

/// Create an image from the current base Ubuntu image + binaries
pub async fn create_base_image(
    config: &Config,
    name: &str,
    tag: &str,
    registry: &str,
    org: &str,
    json: bool,
) -> Result<()> {
    if !json {
        info!("Creating base image: {}/{}:{}:{}", registry, org, name, tag);
    }

    // Ensure we have the base system bootstrapped
    vm::bootstrap(config).await?;

    let image_ref = ImageRef {
        registry: registry.to_string(),
        org: org.to_string(),
        name: name.to_string(),
        tag: tag.to_string(),
    };

    // Build in a staging dir and install into the store, so an image
    // re-created under an existing tag never overwrites files that VMs
    // and templates use as their backing file.
    let image_dir = crate::image_store::staging_dir(config)?;

    // Copy base artifacts to image directory
    let mut artifacts = HashMap::new();

    // Copy base raw image
    if config.base_raw.exists() {
        let image_raw = image_dir.join("base.raw");
        crate::util::copy_sparse(&config.base_raw, &image_raw)?;
        artifacts.insert("base_image".to_string(), "base.raw".to_string());
    }

    // Copy firmware
    if config.fw_bin.exists() {
        let fw_copy = image_dir.join("hypervisor-fw");
        fs::copy(&config.fw_bin, &fw_copy)?;
        artifacts.insert("firmware".to_string(), "hypervisor-fw".to_string());
    }

    // Copy cloud-hypervisor binary
    if config.ch_bin.exists() {
        let ch_copy = image_dir.join("cloud-hypervisor");
        fs::copy(&config.ch_bin, &ch_copy)?;
        artifacts.insert("hypervisor".to_string(), "cloud-hypervisor".to_string());
    }

    // Copy ch-remote binary
    if config.cr_bin.exists() {
        let cr_copy = image_dir.join("ch-remote");
        fs::copy(&config.cr_bin, &cr_copy)?;
        artifacts.insert("ch_remote".to_string(), "ch-remote".to_string());
    }

    // Create metadata
    let mut metadata = HashMap::new();
    metadata.insert("os".to_string(), "ubuntu".to_string());
    metadata.insert("arch".to_string(), "amd64".to_string());
    metadata.insert("version".to_string(), "jammy".to_string());
    metadata.insert("created_by".to_string(), "meda".to_string());

    // Create manifest
    let manifest = ImageManifest {
        name: name.to_string(),
        tag: tag.to_string(),
        registry: registry.to_string(),
        org: org.to_string(),
        artifacts,
        metadata,
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        digest: None,
    };

    manifest.save(&image_dir)?;
    crate::image_store::install_local(config, &image_ref, &image_dir)?;

    let message = format!("Successfully created image: {}", image_ref.url());
    if json {
        let result = ImageResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        info!("{}", message);
    }

    Ok(())
}

/// Pull an image from a registry using ORAS
pub async fn pull(
    config: &Config,
    image: &str,
    registry: Option<&str>,
    org: Option<&str>,
    json: bool,
) -> Result<()> {
    let default_registry = registry.unwrap_or("ghcr.io");
    let default_org = org.unwrap_or("cirunlabs");

    let (image, pinned) = split_pinned_digest(image)?;
    let image_ref = ImageRef::parse(image, default_registry, default_org)?;

    if !json {
        println!("🔧 Using ORAS to pull from registry");
        println!("📥 Pulling image: {}", image_ref.url());
    }

    let image_dir = image_ref.local_dir(config);
    let existing = ImageManifest::load(&image_dir).ok();

    // Ensure ORAS is available
    let oras_path = ensure_oras_available(config).await?;

    // Get GitHub token for authentication (optional for public images)
    let github_token = env::var("GITHUB_TOKEN").ok();

    // Resolve the tag to the registry's manifest digest. The digest names
    // the immutable store directory, so a tag that moved gets new files
    // instead of overwriting the ones existing VMs and templates overlay.
    // A pinned digest is pulled as is; the tag then points at it.
    let resolved = match pinned {
        Some(d) => Ok(d),
        None => resolve_remote_digest(&oras_path, &image_ref, github_token.as_deref()),
    };
    let digest = match resolved {
        Ok(d) => d,
        Err(e) if existing.is_some() => {
            // Offline or registry error: keep using what we have.
            log::warn!("could not check {} for updates: {e}", image_ref.url());
            return print_image_result(
                json,
                format!("Image {} already exists locally", image_ref.url()),
            );
        }
        Err(e) => return Err(e),
    };

    if crate::image_store::contains(config, &digest) {
        let up_to_date = existing.as_ref().and_then(|m| m.digest.as_deref()) == Some(&digest);
        crate::image_store::point_tag(config, &image_ref, &digest)?;
        let message = if up_to_date {
            format!("Image {} already exists locally", image_ref.url())
        } else {
            format!("Image {} now points at {}", image_ref.url(), digest)
        };
        return print_image_result(json, message);
    }

    if !json {
        println!("📥 Pulling {} ({})", image_ref.url(), digest);
    }

    // Create temporary directory for downloaded artifacts
    let temp_dir = std::env::temp_dir().join(format!("meda-pull-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir)?;
    // Everything is assembled here and only moved into the store once
    // complete; nothing is ever written into the tag directory.
    let staging = crate::image_store::staging_dir(config)?;

    let result = pull_into(
        config,
        &oras_path,
        &image_ref,
        &digest,
        github_token.as_deref(),
        &temp_dir,
        &staging,
        json,
    )
    .await;
    fs::remove_dir_all(&temp_dir).ok();
    if let Err(e) = result {
        fs::remove_dir_all(&staging).ok();
        return Err(e);
    }

    // The image's own metadata (`os`, so a Windows image boots as Windows)
    // travels as `meda.metadata.*` manifest annotations; keep it.
    let remote = match pulled_metadata(&oras_path, &image_ref, &digest, github_token.as_deref()) {
        Ok(m) => m,
        Err(e) => {
            fs::remove_dir_all(&staging).ok();
            return Err(e);
        }
    };
    if !remote.is_empty() {
        let mut manifest = ImageManifest::load(&staging)?;
        merge_pulled_metadata(&mut manifest.metadata, remote);
        manifest.save(&staging)?;
    }

    crate::image_store::install(config, &image_ref, &digest, &staging)?;

    print_image_result(
        json,
        format!("Successfully pulled image {} ({})", image_ref.url(), digest),
    )
}

fn print_image_result(json: bool, message: String) -> Result<()> {
    if json {
        let result = ImageResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("✅ {}", message);
    }
    Ok(())
}

/// Add registry login flags to an oras command. The token reaches oras on
/// stdin (`--password-stdin`, see [`oras_spawn`]), never on its command
/// line, which any local user can read.
fn oras_login_args(cmd: &mut std::process::Command, token: Option<&str>) {
    if token.is_some() {
        cmd.args(["--username", "token", "--password-stdin"]);
        cmd.stdin(std::process::Stdio::piped());
    }
}

/// Start `cmd` and, when a token is set, write it to the child's stdin and
/// close it.
fn oras_spawn(
    cmd: &mut std::process::Command,
    token: Option<&str>,
) -> std::io::Result<std::process::Child> {
    let mut child = cmd.spawn()?;
    if let Some(token) = token {
        // Dropping stdin after the write closes it, so oras sees EOF.
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(token.as_bytes())?;
        }
    }
    Ok(child)
}

/// Registry reference for the manifest `digest` of `image_ref`'s repository.
fn digest_ref(image_ref: &ImageRef, digest: &str) -> String {
    format!(
        "{}/{}/{}@{}",
        image_ref.registry, image_ref.org, image_ref.name, digest
    )
}

/// The `meda.metadata.*` annotations of manifest `digest` (the one being
/// pulled, not whatever the tag points at by now).
fn pulled_metadata(
    oras_path: &Path,
    image_ref: &ImageRef,
    digest: &str,
    token: Option<&str>,
) -> Result<HashMap<String, String>> {
    let mut cmd = std::process::Command::new(oras_path);
    cmd.args(["manifest", "fetch", &digest_ref(image_ref, digest)]);
    oras_login_args(&mut cmd, token);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = oras_spawn(&mut cmd, token)?.wait_with_output()?;
    if !output.status.success() {
        return Err(Error::Other(format!(
            "ORAS pull failed: could not read the image manifest: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(metadata_from_annotations(&output.stdout))
}

/// `meda.metadata.KEY=VALUE` annotations of an OCI manifest, as KEY -> VALUE.
fn metadata_from_annotations(manifest_json: &[u8]) -> HashMap<String, String> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(manifest_json) else {
        return HashMap::new();
    };
    v.get("annotations")
        .and_then(|a| a.as_object())
        .into_iter()
        .flatten()
        .filter_map(|(k, val)| {
            Some((
                k.strip_prefix("meda.metadata.")?.to_string(),
                val.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// The pushed image's metadata wins, except what this pull itself records.
fn merge_pulled_metadata(local: &mut HashMap<String, String>, remote: HashMap<String, String>) {
    for (k, v) in remote {
        if !k.starts_with("pulled_") {
            local.insert(k, v);
        }
    }
}

/// Ask the registry which manifest digest `image_ref`'s tag points at.
/// Split `image[:tag]@sha256:<hex>` into the image reference and the
/// digest it is pinned to. A reference without `@` is not pinned.
fn split_pinned_digest(image: &str) -> Result<(&str, Option<String>)> {
    match image.split_once('@') {
        None => Ok((image, None)),
        Some((reference, digest)) if crate::image_store::is_digest(digest) => {
            Ok((reference, Some(digest.to_string())))
        }
        Some(_) => Err(Error::InvalidImageName(image.to_string())),
    }
}

fn resolve_remote_digest(
    oras_path: &Path,
    image_ref: &ImageRef,
    token: Option<&str>,
) -> Result<String> {
    let mut cmd = std::process::Command::new(oras_path);
    cmd.args(["resolve", &image_ref.url()]);
    oras_login_args(&mut cmd, token);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = oras_spawn(&mut cmd, token)?.wait_with_output()?;
    if !output.status.success() {
        return Err(Error::Other(format!(
            "ORAS pull failed: could not resolve digest: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    parse_resolved_digest(&String::from_utf8_lossy(&output.stdout))
}

/// Extract the digest from `oras resolve` output.
fn parse_resolved_digest(stdout: &str) -> Result<String> {
    let digest = stdout.trim();
    let valid = crate::image_store::is_digest(digest);
    if valid {
        Ok(digest.to_string())
    } else {
        Err(Error::Other(format!(
            "unexpected ORAS resolve output: {digest:?}"
        )))
    }
}

/// Download `digest` with ORAS into `temp_dir` and assemble the Meda
/// image (reassembled chunks + manifest) in `staging`.
#[allow(clippy::too_many_arguments)]
async fn pull_into(
    config: &Config,
    oras_path: &Path,
    image_ref: &ImageRef,
    digest: &str,
    github_token: Option<&str>,
    temp_dir: &Path,
    staging: &Path,
    json: bool,
) -> Result<()> {
    // Pull by digest, not by tag: the tag may move again mid-download.
    let image_ref_str = digest_ref(image_ref, digest);

    // Use ORAS to pull artifacts to temp directory with enhanced concurrency
    let mut cmd = std::process::Command::new(oras_path);
    cmd.args([
        "pull",
        &image_ref_str,
        "--output",
        temp_dir.to_str().unwrap(),
        "--allow-path-traversal",
        "--concurrency",
        &config.chunking.get_pull_concurrency().to_string(),
    ]);

    // Set working directory to temp dir to ensure relative downloads
    cmd.current_dir(temp_dir);

    if !json {
        println!(
            "🔽 ORAS pulling with {}x concurrency to: {}",
            config.chunking.get_pull_concurrency(),
            temp_dir.display()
        );
    }

    // Add authentication if available
    oras_login_args(&mut cmd, github_token);

    // Add progress and performance flags
    if !json {
        cmd.arg("--verbose");
        println!("🔄 Downloading artifacts with ORAS...");

        // Use spawn to show real-time progress
        let mut child = oras_spawn(&mut cmd, github_token)?;
        let status = child.wait()?;

        if !status.success() {
            return Err(Error::Other("ORAS pull failed".to_string()));
        }
    } else {
        cmd.arg("--no-tty");
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = oras_spawn(&mut cmd, github_token)?.wait_with_output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(Error::Other(format!(
                "ORAS pull failed:\nSTDOUT: {}\nSTDERR: {}",
                stdout, stderr
            )));
        }
    }

    // ORAS downloads files to the temp directory, so we need to scan there first
    if convert_oras_artifacts_to_meda(temp_dir, staging, image_ref, json)
        .await
        .is_ok()
    {
        return Ok(());
    }

    // ORAS may have restored files to their original absolute paths from push time
    // Look for temporary directories matching the push pattern in /tmp
    if let Ok(tmp_entries) = fs::read_dir("/tmp") {
        for entry in tmp_entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let dir_name = path.file_name().unwrap().to_string_lossy();
                // Look for directories matching meda-push-chunks-* pattern
                if dir_name.starts_with("meda-push-chunks-") {
                    if !json {
                        println!("🔍 Found ORAS chunks in temp directory: {}", path.display());
                    }
                    if convert_oras_artifacts_to_meda(&path, staging, image_ref, json)
                        .await
                        .is_ok()
                    {
                        // Clean up the temp directory after successful processing
                        fs::remove_dir_all(&path).ok();
                        return Ok(());
                    }
                }
            }
        }
    }

    // ORAS downloads to absolute paths with SHA256 digests, need to find them
    // Check both new and old directory locations for compatibility
    let search_dirs = vec![
        config.asset_dir.join("images"), // New ~/.meda location
        dirs::home_dir()
            .unwrap_or_default()
            .join(".ch-vms")
            .join("assets")
            .join("images"), // Old location
    ];

    let mut found_source_dir = None;
    for assets_base in search_dirs {
        let registry_dir = assets_base.join(image_ref.registry.replace(".", "_"));
        let org_dir = registry_dir.join(&image_ref.org);

        if !json {
            println!("🔍 Searching for ORAS downloads in {}", org_dir.display());
        }

        // Look for any directory that contains sha256 (ORAS uses digest-based paths)
        if org_dir.exists() {
            for entry in fs::read_dir(&org_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    let dir_name = path.file_name().unwrap().to_string_lossy();
                    if dir_name.contains("@sha256") || dir_name.contains("sha256") {
                        // Found the SHA256 directory, now look for the actual digest subdirectory
                        for subentry in fs::read_dir(&path)? {
                            let subentry = subentry?;
                            let subpath = subentry.path();
                            if subpath.is_dir() {
                                found_source_dir = Some(subpath);
                                break;
                            }
                        }
                        break;
                    }
                }
            }
            if found_source_dir.is_some() {
                break; // Found artifacts, stop searching
            }
        }
    }

    match found_source_dir {
        Some(source_dir) => {
            if !json {
                println!("📁 Found ORAS artifacts in: {}", source_dir.display());
            }
            convert_oras_artifacts_to_meda(&source_dir, staging, image_ref, json).await
        }
        None => Err(Error::Other(
            "ORAS artifacts not found in expected SHA256 directory".to_string(),
        )),
    }
}

/// Push an image to a registry using OCI client
pub async fn push(
    config: &Config,
    name: &str,
    image: &str,
    registry: Option<&str>,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let default_registry = registry.unwrap_or("ghcr.io");

    // Parse the target image reference
    let target_ref = ImageRef::parse(image, default_registry, "cirunlabs")?;

    if !json {
        info!("Push target: {}", target_ref.url());
        if dry_run {
            info!("Dry run mode - would push to: {}", target_ref.url());
        }
    }

    // Find local image by name
    let images_base_dir = config.asset_dir.join("images");
    let mut found_image = None;

    if images_base_dir.exists() {
        for registry_entry in fs::read_dir(&images_base_dir)? {
            let registry_entry = registry_entry?;
            let registry_path = registry_entry.path();

            if registry_path.is_dir() {
                for org_entry in fs::read_dir(&registry_path)? {
                    let org_entry = org_entry?;
                    let org_path = org_entry.path();

                    if org_path.is_dir() {
                        for name_entry in fs::read_dir(&org_path)? {
                            let name_entry = name_entry?;
                            let name_path = name_entry.path();

                            if name_path.is_dir() && name_path.file_name().unwrap() == name {
                                // Found the image name, now find latest tag or specified tag
                                for tag_entry in fs::read_dir(&name_path)? {
                                    let tag_entry = tag_entry?;
                                    let tag_path = tag_entry.path();

                                    if tag_path.is_dir() {
                                        found_image = Some(tag_path);
                                        break;
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let tag_dir = found_image
        .ok_or_else(|| Error::ImageNotFound(format!("Local image '{}' not found", name)))?;

    let manifest = ImageManifest::load(&tag_dir)?;
    let source_dir = crate::image_store::artifact_dir(config, &tag_dir, &manifest);

    if dry_run {
        let message = format!(
            "Would push image {} (created: {}) to {}",
            name,
            manifest.created,
            target_ref.url()
        );
        if json {
            let result = ImageResult {
                success: true,
                message,
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            info!("{}", message);
        }
        return Ok(());
    }

    // Get GitHub token from environment
    let github_token = env::var("GITHUB_TOKEN").map_err(|_| {
        Error::Other("GITHUB_TOKEN environment variable not set. Please set it with: export GITHUB_TOKEN=your_token".to_string())
    })?;

    if !json {
        info!(
            "Pushing to {} using GitHub token authentication",
            target_ref.url()
        );
    }

    // Push to OCI registry
    match push_to_oci_registry(
        config,
        &source_dir,
        &manifest,
        &target_ref,
        &github_token,
        json,
    )
    .await
    {
        Ok(_) => {
            let message = format!("Successfully pushed image {} to {}", name, target_ref.url());
            if json {
                let result = ImageResult {
                    success: true,
                    message,
                };
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                info!("{}", message);
            }
        }
        Err(e) => {
            let message = format!("Failed to push image {}: {}", name, e);
            if json {
                let result = ImageResult {
                    success: false,
                    message,
                };
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                return Err(e);
            }
        }
    }

    Ok(())
}

/// Push image artifacts to OCI registry using ORAS with chunking support
async fn push_to_oci_registry(
    config: &Config,
    source_dir: &Path,
    manifest: &ImageManifest,
    target_ref: &ImageRef,
    github_token: &str,
    json: bool,
) -> Result<()> {
    if !json {
        println!("🔧 Using ORAS to push to registry with chunking support");
    }

    // Ensure ORAS is available
    let oras_path = ensure_oras_available(config).await?;

    // Target image reference
    let image_ref_str = format!(
        "{}/{}/{}:{}",
        target_ref.registry, target_ref.org, target_ref.name, target_ref.tag
    );

    // Initialize file chunker
    let chunker = FileChunker::with_config(config.chunking.clone());

    // Create temporary directory for chunks
    let temp_dir = std::env::temp_dir().join(format!(
        "meda-push-chunks-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    ));
    fs::create_dir_all(&temp_dir)?;

    // Process artifacts: analyze sizes, create chunks for large files
    let mut files_to_push = Vec::new();
    let mut chunk_metadata = HashMap::new();
    let mut total_size = 0u64;

    if !json {
        println!("🚀 Preparing VM artifacts for {}", image_ref_str);
    }

    for (artifact_type, artifact_file) in &manifest.artifacts {
        let artifact_path = source_dir.join(artifact_file);
        if artifact_path.exists() {
            let size = fs::metadata(&artifact_path)?.len();
            total_size += size;

            if !json {
                println!(
                    "📁 {}: {:.2} MB",
                    artifact_type,
                    size as f64 / 1024.0 / 1024.0
                );
            }

            // Check if file should be chunked
            if chunker.should_chunk_file(&artifact_path)? {
                if !json {
                    println!("🔪 File {} will be chunked", artifact_file);
                }

                // Chunk the file
                let (metadata, chunks) = chunker.chunk_file(&artifact_path, &temp_dir, json)?;

                // Add chunk files to push list with relative paths
                for chunk in &chunks {
                    let relative_path = chunk.chunk_path.strip_prefix(&temp_dir).unwrap();
                    let file_arg = format!(
                        "{}:application/vnd.cirunlabs.meda.{}-chunk.v1",
                        relative_path.to_str().unwrap(),
                        artifact_type.replace("_", "-")
                    );
                    files_to_push.push(file_arg);
                }

                // Store chunk metadata for annotations
                chunk_metadata.insert(artifact_file.clone(), metadata);
            } else {
                // Create symlink in temp directory so it can be pushed with relative path
                let temp_file_path = temp_dir.join(artifact_file);
                if let Some(parent) = temp_file_path.parent() {
                    fs::create_dir_all(parent)?;
                }

                // Remove existing symlink if any
                if temp_file_path.exists() {
                    fs::remove_file(&temp_file_path)?;
                }

                std::os::unix::fs::symlink(&artifact_path, &temp_file_path)?;

                // Add file with relative path
                let file_arg = format!(
                    "{}:application/vnd.cirunlabs.meda.{}.v1",
                    artifact_file,
                    artifact_type.replace("_", "-")
                );
                files_to_push.push(file_arg);
            }
        }
    }

    if !json {
        println!(
            "📊 Total size: {:.2} GB ({} files/chunks to upload)",
            total_size as f64 / 1024.0 / 1024.0 / 1024.0,
            files_to_push.len()
        );
    }

    // Build ORAS push command with all artifacts, chunks, and enhanced concurrency
    let mut cmd = std::process::Command::new(&oras_path);
    cmd.args([
        "push",
        &image_ref_str,
        "--artifact-type",
        "application/vnd.cirunlabs.meda.vm.v1",
        "--disable-path-validation",
        "--concurrency",
        &config.chunking.get_push_concurrency().to_string(),
    ]);

    oras_login_args(&mut cmd, Some(github_token));

    // Set working directory to temp_dir so all file paths are relative
    cmd.current_dir(&temp_dir);

    // Add progress and verbose flags
    if !json {
        cmd.arg("--verbose");
    } else {
        cmd.arg("--no-tty");
    }

    // Add all files (original + chunks)
    for file_arg in &files_to_push {
        cmd.arg(file_arg);
    }

    // Add manifest metadata as annotations
    for (key, value) in &manifest.metadata {
        cmd.args(["--annotation", &format!("meda.metadata.{}={}", key, value)]);
    }

    // Add chunking metadata as annotations
    for filename in chunk_metadata.keys() {
        cmd.args([
            "--annotation",
            &format!("org.cirunlabs.meda.original-filename={}", filename),
        ]);
        cmd.args([
            "--annotation",
            &format!(
                "org.cirunlabs.meda.chunked-files={}",
                chunk_metadata
                    .keys()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ]);
    }

    // Add creation timestamp
    cmd.args([
        "--annotation",
        &format!("meda.created={}", manifest.created),
    ]);
    cmd.args(["--annotation", &format!("meda.name={}", manifest.name)]);
    cmd.args(["--annotation", &format!("meda.tag={}", manifest.tag)]);
    cmd.args([
        "--annotation",
        &format!(
            "org.cirunlabs.meda.upload-time={}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        ),
    ]);

    if !json {
        println!(
            "🔄 Uploading artifacts with ORAS ({}x concurrency, leveraging concurrent chunk uploads)...",
            config.chunking.get_push_concurrency()
        );

        // Use spawn to show real-time progress
        let mut child = oras_spawn(&mut cmd, Some(github_token))?;
        let status = child.wait()?;

        if !status.success() {
            // Clean up temp directory on failure
            fs::remove_dir_all(&temp_dir).ok();
            return Err(Error::Other("ORAS push failed".to_string()));
        }

        println!("✅ Successfully pushed image to registry");
    } else {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = oras_spawn(&mut cmd, Some(github_token))?.wait_with_output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            // Clean up temp directory on failure
            fs::remove_dir_all(&temp_dir).ok();
            return Err(Error::Other(format!(
                "ORAS push failed:\nSTDOUT: {}\nSTDERR: {}",
                stdout, stderr
            )));
        }
    }

    // Clean up temporary chunk files
    fs::remove_dir_all(&temp_dir).ok();

    Ok(())
}

/// Ensure ORAS binary is available, using existing one if present
async fn ensure_oras_available(config: &Config) -> Result<PathBuf> {
    // Bootstrap binaries which will download ORAS if needed
    crate::vm::bootstrap_binaries_only(config).await?;

    // Return the path to the ORAS binary
    Ok(config.oras_bin.clone())
}

/// Convert ORAS downloaded artifacts to Meda image format with chunk reassembly
async fn convert_oras_artifacts_to_meda(
    scan_dir: &Path,
    image_dir: &Path,
    image_ref: &ImageRef,
    json: bool,
) -> Result<()> {
    if !json {
        println!(
            "📦 Converting ORAS artifacts to Meda format with chunk detection from {}",
            scan_dir.display()
        );
    }

    // Create image directory
    fs::create_dir_all(image_dir)?;

    // Check if scan directory exists
    if !scan_dir.exists() {
        return Err(Error::Other(format!(
            "Scan directory does not exist: {}",
            scan_dir.display()
        )));
    }

    // Initialize file chunker for chunk detection
    let chunker = FileChunker::new();

    // First, detect all chunks in the scan directory
    let detected_chunks = chunker.detect_chunks(scan_dir)?;

    if !json && !detected_chunks.is_empty() {
        println!("🔍 Detected {} chunked files", detected_chunks.len());
        for (filename, (metadata, _chunks)) in &detected_chunks {
            println!(
                "📦 {} -> {} chunks ({:.2} MB total)",
                filename,
                metadata.total_chunks,
                metadata.total_size as f64 / 1024.0 / 1024.0
            );
        }
    }

    // Reassemble chunked files
    for (original_filename, (metadata, chunks)) in &detected_chunks {
        let output_path = image_dir.join(original_filename);

        if !json {
            println!("🔧 Reassembling {}", original_filename);
        }

        chunker.reassemble_chunks(chunks, metadata, &output_path, json)?;

        // Clean up chunk files after successful reassembly
        chunker.cleanup_chunks(chunks)?;
    }

    // Scan for regular (non-chunked) files and process them
    let mut artifacts = HashMap::new();
    let mut total_size = 0u64;

    fn scan_directory_for_artifacts(
        dir: &Path,
        artifacts: &mut HashMap<String, String>,
        total_size: &mut u64,
        image_dir: &Path,
        detected_chunks: &HashMap<String, (ChunkMetadata, Vec<ChunkInfo>)>,
        json: bool,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_file() {
                let file_name = path.file_name().unwrap().to_string_lossy();

                // Skip chunk files - they've already been processed
                if file_name.contains(".chunk.") {
                    continue;
                }

                let size = fs::metadata(&path)?.len();
                *total_size += size;

                // Try to determine artifact type from file extension or name
                let artifact_type = if file_name.contains("base") || file_name.ends_with(".raw") {
                    "base_image"
                } else if file_name.contains("hypervisor-fw") || file_name.contains("fw") {
                    "firmware"
                } else if file_name.contains("cloud-hypervisor") && !file_name.contains("remote") {
                    "hypervisor"
                } else if file_name.contains("ch-remote") {
                    "ch_remote"
                } else {
                    // Skip manifest files and other non-artifacts
                    if file_name.ends_with(".json") || file_name.starts_with("sha256:") {
                        continue;
                    }
                    // Use filename as artifact type
                    &file_name.replace("-", "_").replace(".", "_")
                };

                // Copy file to image directory with appropriate name
                let dest_file = match artifact_type {
                    "base_image" => "base.raw",
                    "firmware" => "hypervisor-fw",
                    "hypervisor" => "cloud-hypervisor",
                    "ch_remote" => "ch-remote",
                    _ => &file_name,
                };

                let dest_path = image_dir.join(dest_file);

                // Skip if we already processed this artifact type (avoid duplicates)
                // Also skip if this file was reassembled from chunks
                if artifacts.contains_key(artifact_type)
                    || detected_chunks.contains_key(&file_name.to_string())
                {
                    continue;
                }

                fs::copy(&path, &dest_path)?;
                artifacts.insert(artifact_type.to_string(), dest_file.to_string());

                if !json {
                    println!(
                        "📁 Converted artifact: {} → {} ({:.2} MB)",
                        file_name,
                        dest_file,
                        size as f64 / 1024.0 / 1024.0
                    );
                }
            } else if path.is_dir() {
                // Recursively scan subdirectories
                scan_directory_for_artifacts(
                    &path,
                    artifacts,
                    total_size,
                    image_dir,
                    detected_chunks,
                    json,
                )?;
            }
        }
        Ok(())
    }

    scan_directory_for_artifacts(
        scan_dir,
        &mut artifacts,
        &mut total_size,
        image_dir,
        &detected_chunks,
        json,
    )?;

    // Add reassembled files to artifacts
    for (original_filename, (metadata, _)) in &detected_chunks {
        let artifact_type = if original_filename.contains("base")
            || original_filename.ends_with(".raw")
        {
            "base_image"
        } else if original_filename.contains("hypervisor-fw") || original_filename.contains("fw") {
            "firmware"
        } else if original_filename.contains("cloud-hypervisor")
            && !original_filename.contains("remote")
        {
            "hypervisor"
        } else if original_filename.contains("ch-remote") {
            "ch_remote"
        } else {
            &original_filename.replace("-", "_").replace(".", "_")
        };

        let dest_file = match artifact_type {
            "base_image" => "base.raw",
            "firmware" => "hypervisor-fw",
            "hypervisor" => "cloud-hypervisor",
            "ch_remote" => "ch-remote",
            _ => original_filename,
        };

        artifacts.insert(artifact_type.to_string(), dest_file.to_string());
        total_size += metadata.total_size;
    }

    // Check if we found any artifacts
    if artifacts.is_empty() {
        if !json {
            println!(
                "DEBUG: No artifacts found in scan directory: {}",
                scan_dir.display()
            );
            if let Ok(entries) = fs::read_dir(scan_dir) {
                for entry in entries.flatten() {
                    println!("DEBUG: Found in scan dir: {}", entry.path().display());
                }
            }
        }
        return Err(Error::Other(format!(
            "No valid artifacts found in {}",
            scan_dir.display()
        )));
    }

    // Debug: Show what we found
    if !json {
        println!("DEBUG: Scanning directory: {}", scan_dir.display());
        println!(
            "DEBUG: Total artifacts found: {}, total size: {} bytes",
            artifacts.len(),
            total_size
        );
    }

    // Create basic metadata (we'll enhance this when ORAS supports manifest annotations better)
    let mut metadata = HashMap::new();
    metadata.insert("pulled_from".to_string(), image_ref.url());
    metadata.insert(
        "pulled_at".to_string(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string(),
    );

    // Add chunking metadata if any files were reassembled
    if !detected_chunks.is_empty() {
        let chunked_files: Vec<String> = detected_chunks.keys().cloned().collect();
        metadata.insert("chunked_files".to_string(), chunked_files.join(","));
        metadata.insert("reassembled_from_chunks".to_string(), "true".to_string());
    }

    // Create Meda manifest
    let manifest = ImageManifest {
        name: image_ref.name.clone(),
        tag: image_ref.tag.clone(),
        registry: image_ref.registry.clone(),
        org: image_ref.org.clone(),
        artifacts,
        metadata,
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        digest: None,
    };

    // Save manifest
    manifest.save(image_dir)?;

    if !json {
        let chunk_info = if detected_chunks.is_empty() {
            String::new()
        } else {
            format!(" (reassembled {} chunked files)", detected_chunks.len())
        };
        println!(
            "✅ Converted to Meda format ({:.2} MB total){}",
            total_size as f64 / 1024.0 / 1024.0,
            chunk_info
        );
    }

    Ok(())
}

/// Remove a specific image
pub async fn remove(
    config: &Config,
    image: &str,
    registry: Option<&str>,
    org: Option<&str>,
    force: bool,
    json: bool,
) -> Result<()> {
    let default_registry = registry.unwrap_or("ghcr.io");
    let default_org = org.unwrap_or("cirunlabs");

    let image_ref = ImageRef::parse(image, default_registry, default_org)?;
    let image_dir = image_ref.local_dir(config);

    if !image_dir.exists() {
        let message = format!("Image {} not found locally", image_ref.url());
        if json {
            let result = ImageResult {
                success: false,
                message,
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            return Err(Error::ImageNotFound(message));
        }
        return Ok(());
    }

    // Load manifest to get size info
    let manifest = ImageManifest::load(&image_dir).ok();
    let mut total_size = 0u64;

    if let Some(ref manifest) = manifest {
        let artifact_dir = crate::image_store::artifact_dir(config, &image_dir, manifest);
        for artifact_file in manifest.artifacts.values() {
            let artifact_path = artifact_dir.join(artifact_file);
            if let Ok(metadata) = fs::metadata(&artifact_path) {
                total_size += metadata.len();
            }
        }
    }

    if !force && !json {
        println!("About to remove image: {}", image_ref.url());
        println!("Size: {:.2} MB", total_size as f64 / 1024.0 / 1024.0);
        print!("Are you sure? [y/N]: ");
        std::io::stdout().flush().ok();

        let mut input = String::new();
        std::io::stdin().read_line(&mut input).ok();
        let input = input.trim().to_lowercase();

        if input != "y" && input != "yes" {
            println!("Cancelled");
            return Ok(());
        }
    }

    // Remove the tag, then its stored files unless a VM or another tag
    // still uses them.
    fs::remove_dir_all(&image_dir)?;
    if let Some(digest) = manifest.as_ref().and_then(|m| m.digest.as_deref()) {
        crate::image_store::remove_if_unreferenced(config, digest)?;
    }

    let message = format!(
        "Removed image {} ({:.2} MB)",
        image_ref.url(),
        total_size as f64 / 1024.0 / 1024.0
    );

    if json {
        let result = ImageResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("✅ {}", message);
    }

    Ok(())
}

/// Every image in the local store, with its guest OS.
pub fn collect_images(config: &Config) -> Result<Vec<ImageInfo>> {
    let images_dir = config.asset_dir.join("images");
    let mut images = Vec::new();
    if !images_dir.exists() {
        return Ok(images);
    }
    let dirs = |p: &Path| -> Result<Vec<PathBuf>> {
        let mut v = Vec::new();
        for e in fs::read_dir(p)? {
            let path = e?.path();
            if path.is_dir() {
                v.push(path);
            }
        }
        Ok(v)
    };
    // registry/org/name/tag
    for registry_path in dirs(&images_dir)? {
        let registry_name = registry_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace("_", ".");
        for org_path in dirs(&registry_path)? {
            for name_path in dirs(&org_path)? {
                for tag_path in dirs(&name_path)? {
                    let Ok(manifest) = ImageManifest::load(&tag_path) else {
                        continue;
                    };
                    let artifact_dir =
                        crate::image_store::artifact_dir(config, &tag_path, &manifest);
                    let total_size: u64 = manifest
                        .artifacts
                        .values()
                        .filter_map(|f| fs::metadata(artifact_dir.join(f)).ok())
                        .map(|m| m.len())
                        .sum();
                    // A tag dir only points at its store digest; the image's
                    // metadata lives in the store copy of the manifest.
                    let metadata = ImageManifest::load(&artifact_dir)
                        .map(|m| m.metadata)
                        .unwrap_or_else(|_| manifest.metadata.clone());
                    images.push(ImageInfo {
                        name: manifest.name,
                        tag: manifest.tag,
                        registry: registry_name.clone(),
                        org: manifest.org,
                        size: format!("{:.2} MB", total_size as f64 / 1024.0 / 1024.0),
                        created: crate::util::format_timestamp(manifest.created),
                        os: crate::guest::GuestOs::of_metadata(&metadata)
                            .as_str()
                            .to_string(),
                    });
                }
            }
        }
    }
    Ok(images)
}

/// List cached images
pub async fn list(config: &Config, json: bool) -> Result<()> {
    config.ensure_dirs()?;
    let images = collect_images(config)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&images)?);
    } else if images.is_empty() {
        info!("No images found");
    } else {
        println!(
            "{:<20} {:<10} {:<15} {:<12} {:<20} {:<8}",
            "name", "tag", "registry", "size", "created", "os"
        );
        println!("{}", "-".repeat(94));
        for image in images {
            println!(
                "{:<20} {:<10} {:<15} {:<12} {:<20} {:<8}",
                image.name, image.tag, image.registry, image.size, image.created, image.os
            );
        }
    }

    Ok(())
}

/// Remove unused images
pub async fn prune(config: &Config, all: bool, force: bool, json: bool) -> Result<()> {
    config.ensure_dirs()?;

    let images_dir = config.asset_dir.join("images");

    let mut removed_count = 0;
    let mut total_size = 0u64;

    // --all drops every tag. VMs keep their disks' backing files: the
    // store below only removes content no remaining VM references.
    if all {
        if !force && !json {
            info!("Use --force to actually remove all images");
            return Ok(());
        }

        if images_dir.exists() {
            total_size = calculate_directory_size(&images_dir)?;
            fs::remove_dir_all(&images_dir)?;
            removed_count = 1; // Simplified count
            if !json {
                info!("Removed all images");
            }
        }
    }

    // Image content that no tag and no VM points at any more (e.g. the
    // previous digest of a tag that moved).
    let (removed, freed) = crate::image_store::prune(config)?;
    removed_count += removed.len();
    total_size += freed;

    let message = format!(
        "Removed {} image(s), freed {:.2} MB",
        removed_count,
        total_size as f64 / 1024.0 / 1024.0
    );

    if json {
        let result = ImageResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        info!("{}", message);
    }

    Ok(())
}

fn calculate_directory_size(dir: &Path) -> Result<u64> {
    let mut size = 0u64;

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_file() {
            size += fs::metadata(&path)?.len();
        } else if path.is_dir() {
            size += calculate_directory_size(&path)?;
        }
    }

    Ok(size)
}

/// Import a raw disk image file (for example a Windows disk built with
/// QEMU) as a local image for guest `os`.
pub async fn create_from_disk(
    config: &Config,
    disk: &Path,
    os: crate::guest::GuestOs,
    image_ref: &ImageRef,
    json: bool,
) -> Result<()> {
    // A qcow2 file starts with these magic bytes. meda's image store keeps
    // raw base disks (overlays name `raw` as their backing format), so a
    // qcow2 here would boot as garbage.
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut fs::File::open(disk)?, &mut magic).ok();
    if &magic == b"QFI\xfb" {
        return Err(Error::Other(format!(
            "{} is a qcow2 file; convert it first: qemu-img convert -O raw {} disk.raw",
            disk.display(),
            disk.display()
        )));
    }

    let image_dir = crate::image_store::staging_dir(config)?;
    crate::util::copy_sparse(disk, &image_dir.join("base.raw"))?;

    let mut artifacts = HashMap::new();
    artifacts.insert("base_image".to_string(), "base.raw".to_string());
    let mut metadata = HashMap::new();
    metadata.insert(crate::guest::OS_KEY.to_string(), os.as_str().to_string());
    metadata.insert("arch".to_string(), "amd64".to_string());
    metadata.insert("created_by".to_string(), "meda".to_string());

    ImageManifest {
        name: image_ref.name.clone(),
        tag: image_ref.tag.clone(),
        registry: image_ref.registry.clone(),
        org: image_ref.org.clone(),
        artifacts,
        metadata,
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        digest: None,
    }
    .save(&image_dir)?;
    crate::image_store::install_local(config, image_ref, &image_dir)?;

    print_image_result(
        json,
        format!(
            "Imported {} as {} image {}",
            disk.display(),
            os.as_str(),
            image_ref.url()
        ),
    )
}

/// Create an image from an existing VM
pub async fn create_from_vm(
    config: &Config,
    vm_name: &str,
    image_name: &str,
    tag: &str,
    registry: &str,
    org: &str,
    json: bool,
) -> Result<()> {
    let vm_dir = config.vm_dir(vm_name);
    if !vm_dir.exists() {
        return Err(Error::VmNotFound(vm_name.to_string()));
    }

    let vm_rootfs = if vm_dir.join("rootfs.qcow2").exists() {
        vm_dir.join("rootfs.qcow2")
    } else {
        vm_dir.join("rootfs.raw")
    };
    if !vm_rootfs.exists() {
        return Err(Error::Other(format!("VM {} rootfs not found", vm_name)));
    }

    // Check if VM is running and stop it if necessary
    if vm::check_vm_running(config, vm_name)? {
        if !json {
            info!("Stopping VM {} before creating image...", vm_name);
        }
        vm::stop(config, vm_name, json).await?;

        // Wait a moment for the VM to fully shut down
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
    }

    if !json {
        info!("Creating image from VM: {}", vm_name);
    }

    let image_ref = ImageRef {
        registry: registry.to_string(),
        org: org.to_string(),
        name: image_name.to_string(),
        tag: tag.to_string(),
    };

    // Build in a staging dir and install into the store (see
    // create_base_image for why the tag dir is never written in place).
    let image_dir = crate::image_store::staging_dir(config)?;

    // Convert VM rootfs to a standalone raw base image.
    // If the rootfs is a qcow2 overlay, this flattens it (merges backing + overlay)
    // so the image is self-contained. For raw rootfs this is a format-preserving copy.
    let image_raw = image_dir.join("base.raw");
    let input_format = if vm_rootfs.extension().and_then(|e| e.to_str()) == Some("qcow2") {
        "qcow2"
    } else {
        "raw"
    };
    crate::util::run_command(
        "qemu-img",
        &[
            "convert",
            "-f",
            input_format,
            "-O",
            "raw",
            vm_rootfs.to_str().unwrap(),
            image_raw.to_str().unwrap(),
        ],
    )?;

    // Note: VM disk is converted to raw to preserve all customizations.
    // Machine-specific data like hostname and network config are handled
    // when creating new VMs from the image.

    let mut artifacts = HashMap::new();
    artifacts.insert("base_image".to_string(), "base.raw".to_string());

    // Copy other VM artifacts if they exist
    if let Ok(entries) = fs::read_dir(&vm_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = path.file_name().unwrap().to_string_lossy();

            match file_name.as_ref() {
                // A Windows VM's user-data is per VM (its key, and with
                // --windows-autologon its password); never bake it in.
                "user-data"
                    if crate::guest::GuestOs::of_vm(&vm_dir) == crate::guest::GuestOs::Windows => {}
                "user-data" | "meta-data" | "network-config" => {
                    let dest = image_dir.join(&*file_name);
                    fs::copy(&path, &dest)?;
                    artifacts.insert(file_name.to_string(), file_name.to_string());
                }
                _ => {}
            }
        }
    }

    // Create metadata
    let mut metadata = HashMap::new();
    metadata.insert("source_vm".to_string(), vm_name.to_string());
    metadata.insert("created_by".to_string(), "meda".to_string());
    metadata.insert("type".to_string(), "vm_snapshot".to_string());
    metadata.insert(
        crate::guest::OS_KEY.to_string(),
        crate::guest::GuestOs::of_vm(&vm_dir).as_str().to_string(),
    );

    let manifest = ImageManifest {
        name: image_name.to_string(),
        tag: tag.to_string(),
        registry: registry.to_string(),
        org: org.to_string(),
        artifacts,
        metadata,
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        digest: None,
    };

    manifest.save(&image_dir)?;
    crate::image_store::install_local(config, &image_ref, &image_dir)?;

    let message = format!(
        "Successfully created image {} from VM {}",
        image_ref.url(),
        vm_name
    );
    if json {
        let result = ImageResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        info!("{}", message);
    }

    Ok(())
}

/// Run a VM from a local image
/// `meda run <image>` with auto-caching snapshot → clone → restore.
/// First call for a given image pays the full cold-boot cost and builds
/// a template snapshot on disk; every subsequent call for the same
/// image clones the template and restores from it in ~1.5s.
///
/// The template is a hidden VM dir per image and VM size that the user
/// never names. Multiple concurrent `meda run` for the same image each
/// produce a unique clone — safe because each clone runs with smoltcp
/// and its own host-side forward port.
pub async fn run_instant(
    config: &Config,
    image: &str,
    options: RunOptions<'_>,
    json: bool,
) -> Result<()> {
    let out = run_instant_core(config, image, options).await?;
    if json {
        println!("{}", serde_json::to_string(&out)?);
    } else {
        // User-facing output — eprintln! so it shows at default log
        // level (info! is silenced without RUST_LOG set).
        let vm = out["vm"].as_str().unwrap_or("?");
        let host = out["host"].as_str().unwrap_or("?");
        eprintln!("✅ VM {vm} ready\n   ssh -i ~/.meda/ssh/id_ed25519 cirun@{host}");
    }
    Ok(())
}

/// Same as [`run_instant`] but returns the JSON summary instead of
/// printing it. Used by `meda run --ssh`, which needs the IP / VM
/// name to exec ssh but doesn't want double-printing.
pub async fn run_instant_capture(
    config: &Config,
    image: &str,
    options: RunOptions<'_>,
) -> Result<serde_json::Value> {
    // run_instant_json does the work and hands back the summary
    // object; run_instant itself is a thin printer around it.
    run_instant_core(config, image, options).await
}

async fn run_instant_core(
    config: &Config,
    image: &str,
    options: RunOptions<'_>,
) -> Result<serde_json::Value> {
    let default_registry = options.registry.unwrap_or("ghcr.io");
    let default_org = options.org.unwrap_or("cirunlabs");
    let image_ref = ImageRef::parse(image, default_registry, default_org)?;

    if !image_ref.local_dir(config).exists() {
        pull(config, image, options.registry, options.org, true).await?;
    }
    // Resolve the tag to one immutable digest up front; the template and
    // every overlay below are built from exactly this content even if the
    // tag is repointed meanwhile.
    let local = crate::image_store::resolve(config, &image_ref)?;

    let slug = image_slug(&image_ref);

    // A VM the fast path cannot serve skips the template/snapshot/clone
    // path entirely and boots fresh from the image. Slower, but the only
    // path that works for it.
    let os = crate::guest::GuestOs::of_metadata(&local.manifest.metadata);
    if let Some(reason) = fast_path_blocker(config, os, &options) {
        eprintln!("meda run: cold-booting because {reason}");
        let instance = match options.vm_name {
            Some(n) => n.to_string(),
            None => format!(
                "{}-{}",
                slug,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            ),
        };
        let user_data_path = write_default_fast_user_data(config, os)?;
        let inst_opts = RunOptions {
            vm_name: Some(&instance),
            registry: options.registry,
            org: options.org,
            // Auto-login VMs get user-data with their own password.
            user_data_path: (!options.windows_autologon).then(|| user_data_path.to_str().unwrap()),
            no_start: false,
            resources: options.resources.clone(),
            disk_format: options.disk_format,
            windows_autologon: options.windows_autologon,
        };
        run_from_local(config, &image_ref, &local, inst_opts, true).await?;
        // Fresh-boot uses host-scoped tap networking, not the netns/veth
        // path, so report the routable guest IP directly. The host tap is
        // torn down by vm::delete -> cleanup_networking, same as any VM.
        let host = crate::vm::get_routable_ip(config, &instance)?;
        return Ok(serde_json::json!({
            "vm": instance,
            "ssh": format!("cirun@{host}"),
            "host": host,
            "port": 22,
        }));
    }

    let plan = plan_template(config, &local, &image_ref, &options.resources)?;
    let template_name = plan.name;

    for stale in &plan.stale {
        log::info!("removing stale template {stale}");
        let _ = vm::delete(config, stale, true).await;
    }
    if !plan.ready {
        let user_data_path = write_default_fast_user_data(config, os)?;
        let tpl_opts = RunOptions {
            vm_name: Some(&template_name),
            registry: options.registry,
            org: options.org,
            user_data_path: Some(user_data_path.to_str().unwrap()),
            no_start: false,
            resources: options.resources.clone(),
            disk_format: options.disk_format,
            windows_autologon: options.windows_autologon,
        };
        run_from_local(config, &image_ref, &local, tpl_opts, true).await?;
        wait_template_ssh(config, &template_name, os, os.ssh_ready_timeout()).await?;
        crate::snapshot::snapshot(config, &template_name, true).await?;
        vm::stop(config, &template_name, true).await?;
    }

    let instance = match options.vm_name {
        Some(n) => n.to_string(),
        None => format!(
            "{}-{}",
            slug,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ),
    };

    crate::snapshot::clone_template(config, &template_name, &instance, false).await?;
    crate::snapshot::restore(config, &instance, false).await?;

    let netns_spec = crate::netns::NetnsSpec::for_vm(&instance);
    Ok(serde_json::json!({
        "vm": instance,
        "ssh": format!("cirun@{}", netns_spec.netns_ip),
        "host": netns_spec.netns_ip,
        "port": 22,
        "netns": netns_spec.netns,
        "template": template_name,
    }))
}

/// Why `meda run` must cold-boot a fresh VM instead of restoring a clone
/// of the image's template snapshot, or None when the fast path applies.
pub fn fast_path_blocker(
    config: &Config,
    os: crate::guest::GuestOs,
    options: &RunOptions<'_>,
) -> Option<String> {
    let resources = &options.resources;
    let disk_format = options.disk_format;
    // Restored clones share the template's memory and registry, so they
    // would all share one auto-login password.
    if options.windows_autologon {
        return Some("--windows-autologon needs a fresh password per VM".to_string());
    }
    // VFIO passthrough devices cannot survive snapshot/restore: cloud-
    // hypervisor fails to re-register the device BARs on restore
    // ("bar 0 already used").
    if !resources.devices.is_empty() {
        return Some("VFIO devices do not survive snapshot/restore".to_string());
    }
    // Clones are qcow2 overlays on the template's qcow2 rootfs.
    if disk_format == crate::util::DiskFormat::Raw {
        return Some("the template fast path needs a qcow2 root disk, not raw".to_string());
    }
    os.snapshot_blocker(config)
}

/// What `meda run` should do about the hidden template for one image
/// digest at one VM size.
pub struct TemplatePlan {
    /// Template VM name for this digest and size.
    pub name: String,
    /// A usable snapshot for exactly this digest already exists.
    pub ready: bool,
    /// Template VMs to delete before building this one: a half-built or
    /// mismatched dir under `name`, and the pre-digest (v0.5.1) template
    /// for the same image and size.
    pub stale: Vec<String>,
}

fn plan_template(
    config: &Config,
    image: &crate::image_store::LocalImage,
    image_ref: &ImageRef,
    resources: &crate::vm::VmResources,
) -> Result<TemplatePlan> {
    let name = template_name(image_ref, &image.digest, resources);
    let dir = config.vm_dir(&name);
    // A template is only reused when its disk was recorded as built from
    // this exact digest, never on the name alone.
    let ready = dir.join("snapshot").join("config.json").exists()
        && crate::image_store::vm_image_digest(&dir).as_deref() == Some(image.digest.as_str());
    let mut stale = Vec::new();
    if !ready && dir.exists() {
        stale.push(name.clone());
    }
    let legacy = legacy_template_name(image_ref, resources);
    if config.vm_dir(&legacy).exists() {
        stale.push(legacy);
    }
    stale.extend(superseded_templates(config, image_ref, &name, resources));
    Ok(TemplatePlan { name, ready, stale })
}

/// Templates for other digests of the same image at the same size (the
/// tag has moved on) that no clone's disk overlays any more.
fn superseded_templates(
    config: &Config,
    image_ref: &ImageRef,
    current: &str,
    resources: &crate::vm::VmResources,
) -> Vec<String> {
    let prefix = sanitize_vm_name(&format!("__tpl_{}_", image_slug(image_ref)));
    let size = size_suffix(resources);
    let mut names = Vec::new();
    let mut in_use = std::collections::HashSet::new();
    if let Ok(entries) = fs::read_dir(&config.vm_root) {
        for e in entries.flatten() {
            in_use.extend(crate::snapshot::clone_source(&e.path()));
            let name = e.file_name().to_string_lossy().to_string();
            // `<digest12><size>` (v0.5.2) or `<digest12><size>_l<N>`.
            let is_digest_template = name.strip_prefix(&prefix).is_some_and(|rest| {
                rest.get(..12)
                    .is_some_and(|d| d.bytes().all(crate::image_store::is_lower_hex))
                    && rest[12..].strip_prefix(&size).is_some_and(|layout| {
                        layout.is_empty()
                            || layout.strip_prefix("_l").is_some_and(|n| {
                                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                            })
                    })
            });
            if is_digest_template && name != current {
                names.push(name);
            }
        }
    }
    names.retain(|n| !in_use.contains(n));
    names
}

/// Flatten an image ref into a filesystem-safe slug (reused for the
/// hidden template VM name). Collision on two refs that differ only
/// in separators (e.g. `a:b` vs `a.b`) is accepted — callers should
/// pass the canonical form produced by `meda pull`.
/// Hidden template VM name for one image digest at one VM size. A
/// restored clone keeps the template's CPUs, memory and disk, so each size
/// needs its own template; sharing one would hand every clone the first
/// caller's size. The digest is in the name so a tag that moves to new
/// content gets a new template instead of restoring old memory on top of
/// a different disk. The layout number is in the name so a template whose
/// snapshot lacks devices meda now boots with is rebuilt, never restored.
fn template_name(image_ref: &ImageRef, digest: &str, resources: &crate::vm::VmResources) -> String {
    let short = digest.strip_prefix("sha256:").unwrap_or(digest);
    let short = &short[..short.len().min(12)];
    sanitize_vm_name(&format!(
        "__tpl_{}_{}{}_l{TEMPLATE_LAYOUT}",
        image_slug(image_ref),
        short,
        size_suffix(resources),
    ))
}

/// Version of the VM device layout captured in template snapshots. Bump it
/// whenever the boot command line changes in a way a restored clone must
/// see (2: virtio-balloon with free page reporting).
const TEMPLATE_LAYOUT: u32 = 2;

/// `_<cpus>c_<memory>_<disk>`: the VM size part of a template name.
fn size_suffix(resources: &crate::vm::VmResources) -> String {
    sanitize_vm_name(&format!(
        "_{}c_{}_{}",
        resources.cpus, resources.memory, resources.disk_size
    ))
}

/// Template name used by meda v0.5.1 and earlier (no digest). Only used
/// to find and remove those stale templates.
fn legacy_template_name(image_ref: &ImageRef, resources: &crate::vm::VmResources) -> String {
    sanitize_vm_name(&format!(
        "__tpl_{}_{}c_{}_{}",
        image_slug(image_ref),
        resources.cpus,
        resources.memory,
        resources.disk_size,
    ))
}

fn sanitize_vm_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn image_slug(image_ref: &ImageRef) -> String {
    format!(
        "{}_{}_{}_{}",
        image_ref
            .registry
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect::<String>(),
        image_ref.org,
        image_ref.name,
        image_ref.tag,
    )
}

/// Wait for the template VM's SSH to come up (bounded, single-shot
/// probe per try, `timeout` total). Used once per image-template build.
/// Waits for sshd's banner and, for Windows, for the guest to report its
/// first-boot setup done (GuestOs::boot_ready), so the snapshot holds a
/// ready machine. Fails at once if the template's hypervisor exits.
async fn wait_template_ssh(
    config: &Config,
    vm_name: &str,
    os: crate::guest::GuestOs,
    timeout: std::time::Duration,
) -> Result<()> {
    use std::io::Read;
    use std::net::{SocketAddr, TcpStream};
    use std::time::{Duration, Instant};

    // The routable IP: the netns veth IP for a VM in its own netns (whose
    // guest subnet exists only inside that netns), else the guest IP.
    let ip = vm::get_routable_ip(config, vm_name)?;
    let addr: SocketAddr = format!("{ip}:22")
        .parse()
        .map_err(|e| Error::Other(format!("bad template IP {ip}: {e}")))?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            s.set_read_timeout(Some(Duration::from_secs(2))).ok();
            let mut buf = [0u8; 1];
            if s.read(&mut buf).ok() == Some(1) && os.boot_ready(&config.vm_dir(vm_name)) {
                return Ok(());
            }
        }
        if !vm::check_vm_running(config, vm_name)? {
            return Err(Error::Other(format!(
                "template VM {vm_name} stopped while booting; see {}",
                config.vm_dir(vm_name).join("ch.log").display()
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(Error::Other(format!(
        "template VM {vm_name} was not ready (sshd{}) within {}s",
        if os == crate::guest::GuestOs::Windows {
            " and meda-boot: ready"
        } else {
            ""
        },
        timeout.as_secs()
    )))
}

/// Materialize the fast-template user-data (cloud-init mask + meda's
/// SSH key + in-guest meda-agent for per-clone IP reconfig) under the
/// asset dir so the packer/meda bootstrap can reference it by path
/// without shipping a file in $CWD. The content is embedded at build
/// time from `test_data/fast-template-user-data.yaml`; the user's SSH
/// public key is substituted in on first use.
fn write_default_fast_user_data(config: &Config, os: crate::guest::GuestOs) -> Result<PathBuf> {
    let key = crate::ssh::ensure_ssh_keypair(config)?;
    if os == crate::guest::GuestOs::Windows {
        let path = config.asset_dir.join("windows-user-data.yaml");
        fs::create_dir_all(&config.asset_dir)?;
        fs::write(&path, os.default_user_data(&key.public_key))?;
        return Ok(path);
    }
    const TEMPLATE: &str = include_str!("../test_data/fast-template-user-data.yaml");
    // Swap in the runtime SSH key. The template ships with a stub pubkey
    // that belongs to this host's ~/.meda/ssh dir; other hosts need
    // their own — rewriting is cheaper than templating with handlebars.
    let baked_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHw4qsecUqGtXKKSO4wYcWG0nzoz5J9e2oBhb+jqBokY meda@localhost";
    let body = TEMPLATE.replace(baked_key, &key.public_key);
    let path = config.asset_dir.join("fast-template-user-data.yaml");
    fs::create_dir_all(&config.asset_dir)?;
    fs::write(&path, body)?;
    Ok(path)
}

pub async fn run_from_image(
    config: &Config,
    image: &str,
    options: RunOptions<'_>,
    json: bool,
) -> Result<()> {
    let default_registry = options.registry.unwrap_or("ghcr.io");
    let default_org = options.org.unwrap_or("cirunlabs");

    let image_ref = ImageRef::parse(image, default_registry, default_org)?;

    if !json {
        info!("🚀 Running VM from image: {}", image_ref.url());
    }

    let image_dir = image_ref.local_dir(config);

    // Check if image exists locally, if not, automatically pull it
    if !image_dir.exists() {
        if !json {
            info!("📥 Image not found locally, pulling: {}", image_ref.url());
        }

        // Attempt to pull the image automatically
        pull(config, image, options.registry, options.org, json).await?;
    }

    let local = crate::image_store::resolve(config, &image_ref)?;
    run_from_local(config, &image_ref, &local, options, json).await
}

/// Create (and unless `no_start`, start) a VM whose disk overlays the
/// immutable store copy of `local`.
async fn run_from_local(
    config: &Config,
    image_ref: &ImageRef,
    local: &crate::image_store::LocalImage,
    options: RunOptions<'_>,
    json: bool,
) -> Result<()> {
    let manifest = &local.manifest;

    // Generate VM name if not provided
    let generated_name = format!(
        "{}-{}",
        image_ref.name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    );
    let vm_name = options.vm_name.unwrap_or(&generated_name);

    let vm_dir = config.vm_dir(vm_name);

    if vm_dir.exists() {
        return Err(Error::VmAlreadyExists(vm_name.to_string()));
    }

    if !json {
        info!(
            "🔧 Creating VM '{}' from image '{}'",
            vm_name,
            image_ref.url()
        );
    }

    // Bootstrap only the hypervisor binaries (we already have the image)
    vm::bootstrap_binaries_only(config).await?;
    let os = crate::guest::GuestOs::of_metadata(&manifest.metadata);
    if options.windows_autologon {
        if os != crate::guest::GuestOs::Windows {
            return Err(Error::Other(
                "--windows-autologon needs a Windows image".to_string(),
            ));
        }
        if options.user_data_path.is_some() {
            return Err(Error::Other(
                "--windows-autologon writes its own user-data; drop --user-data".to_string(),
            ));
        }
    }
    os.ensure_firmware(config).await?;

    // Create VM directory
    fs::create_dir_all(&vm_dir)?;

    // Overlay the immutable store copy of the image, never the tag path.
    let source_image = local.base_image()?;
    if !json {
        info!(
            "Creating {:?} root disk (base: {})",
            options.disk_format,
            source_image.display()
        );
    }
    // Only override size if user requested non-default.
    // Otherwise inherit backing file size (matches old raw copy behavior).
    // Never smaller than the image itself (see grow_only_size).
    let requested = (options.resources.disk_size != config.disk_size)
        .then_some(options.resources.disk_size.as_str());
    let overlay_size = crate::util::grow_only_size(requested, fs::metadata(&source_image)?.len());
    if let (Some(r), None) = (requested, &overlay_size) {
        log::warn!(
            "disk size {r} is not larger than image {}; keeping the image's size",
            image_ref.url()
        );
    }
    options
        .disk_format
        .create_rootfs(&source_image, &vm_dir, overlay_size.as_deref())?;
    crate::image_store::record_vm_image(&vm_dir, local)?;
    os.record(&vm_dir)?;

    // Copy user-data from image if it exists, but generate fresh meta-data and network-config
    for (artifact_type, artifact_file) in &manifest.artifacts {
        match artifact_type.as_str() {
            "user-data" => {
                let source = local.dir.join(artifact_file);
                let dest = vm_dir.join(artifact_file);
                if source.exists() {
                    fs::copy(&source, &dest)?;
                }
            }
            // Skip meta-data and network-config - we'll generate fresh ones below
            "meta-data" | "network-config" => {}
            _ => {} // Skip other artifacts like firmware, hypervisor binaries
        }
    }

    // Reap any tap devices leaked by a prior delete so we don't pick a subnet
    // that still has a stale connected route via a linkdown orphan.
    if let Err(e) = crate::network::cleanup_orphaned_tap_devices(config).await {
        log::warn!("orphan tap reap before VM run failed: {}", e);
    }

    // Generate network config with a unique subnet
    let subnet = crate::network::generate_unique_subnet(config).await?;
    // Generate unique TAP device name
    let tap_name = crate::network::generate_unique_tap_name(config, vm_name).await?;

    // Store network config
    crate::util::write_string_to_file(&vm_dir.join("subnet"), &subnet)?;
    crate::util::write_string_to_file(&vm_dir.join("tapdev"), &tap_name)?;

    // Store VM resource configuration
    crate::util::write_string_to_file(&vm_dir.join("memory"), &options.resources.memory)?;
    crate::util::write_string_to_file(&vm_dir.join("cpus"), &options.resources.cpus.to_string())?;
    crate::util::write_string_to_file(&vm_dir.join("disk_size"), &options.resources.disk_size)?;

    // Store VFIO device configuration
    if !options.resources.devices.is_empty() {
        crate::util::write_string_to_file(
            &vm_dir.join("devices"),
            &options.resources.devices.join("\n"),
        )?;
    }

    // Create or use provided cloud-init files
    if !vm_dir.join("meta-data").exists() {
        let meta_data = format!("instance-id: {}\nlocal-hostname: {}\n", vm_name, vm_name);
        crate::util::write_string_to_file(&vm_dir.join("meta-data"), &meta_data)?;
    }

    // User data - auto-login (secret, owner-only), provided, or default
    if options.windows_autologon {
        let keypair = crate::ssh::ensure_ssh_keypair(config)?;
        crate::util::write_private_file(
            &vm_dir.join("user-data"),
            &os.autologon_user_data(&keypair.public_key)?,
        )?;
    } else if let Some(path) = options.user_data_path {
        fs::copy(path, vm_dir.join("user-data"))?;
    } else if !vm_dir.join("user-data").exists() {
        let keypair = crate::ssh::ensure_ssh_keypair(config)?;
        let default_user_data = os.default_user_data(&keypair.public_key);
        crate::util::write_string_to_file(&vm_dir.join("user-data"), &default_user_data)?;
    }

    // Generate MAC address
    let mac = crate::network::generate_random_mac();
    crate::util::write_string_to_file(&vm_dir.join("mac"), &mac)?;

    // Create cloud-init ISO
    let ci_dir = vm_dir.join("ci");
    fs::create_dir_all(&ci_dir)?;

    // Copy cloud-init files to ci directory
    for file in ["meta-data", "user-data"] {
        let src = vm_dir.join(file);
        let dst = ci_dir.join(file);
        if src.exists() {
            fs::copy(&src, &dst)?;
        }
    }

    // Add network-config if it doesn't exist
    if !ci_dir.join("network-config").exists() {
        let network_config = os.network_config(&mac, &subnet);
        crate::util::write_string_to_file(&ci_dir.join("network-config"), &network_config)?;
    }

    // Create cloud-init ISO
    let ci_iso = vm_dir.join("ci.iso");
    if !json {
        info!("Creating cloud-init configuration");
    }
    // The auto-login password is in the ISO: create it owner-only first,
    // so genisoimage overwrites a 0600 file and it is never readable by
    // other host users.
    if options.windows_autologon {
        crate::util::write_private_file(&ci_iso, "")?;
    }
    crate::util::run_command_quietly(
        "genisoimage",
        &[
            "-output",
            ci_iso.to_str().unwrap(),
            "-volid",
            "cidata",
            "-joliet",
            "-rock",
            ci_dir.to_str().unwrap(),
        ],
    )?;
    if options.windows_autologon {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ci_iso, fs::Permissions::from_mode(0o600))?;
    }

    // Windows guests are reachable only through their own netns, the
    // path `meda create` and restored clones use: the host reaches the
    // guest at the veth's netns-side IP and nothing is added to the
    // host's own firewall beyond per-veth FORWARD rules. Linux keeps the
    // host-scoped tap this cold path has always used.
    let start_script = if os == crate::guest::GuestOs::Windows {
        if !json {
            info!("🌐 Setting up VM network namespace");
        }
        let netns_spec = crate::netns::NetnsSpec::for_vm(vm_name);
        netns_spec.save(&vm_dir)?;
        crate::netns::create(&netns_spec, &subnet, &tap_name)?;
        let has_devices = !options.resources.devices.is_empty();
        vm::netns_start_script(
            config,
            &vm_dir,
            &netns_spec.netns,
            &vm::ChArgs {
                boot: os.boot_flags(config, options.resources.cpus, has_devices),
                memory: crate::util::memory_flags(&options.resources.memory, has_devices),
                disk: options.disk_format.disk_flags(&vm_dir),
                tap: tap_name.clone(),
                mac: mac.clone(),
                net_opts: os.net_flags().to_string(),
                devices: crate::util::device_flags(&options.resources.devices),
            },
        )
    } else {
        // Setup networking
        if !json {
            info!("🌐 Setting up host networking");
        }
        crate::network::setup_networking(config, vm_name, &tap_name, &subnet).await?;

        // Build device passthrough flags
        let device_section = crate::util::device_flags(&options.resources.devices);

        // Create start script
        format!(
            r#"#!/bin/bash
cd "{}"
{} \
  --api-socket path={}/api.sock \
  --console off \
  --serial tty \
  {} \
  {} \
  {} \
  --net tap={},mac={} \
  --rng src=/dev/urandom{} \
  > "{}/ch.log" 2>&1 &
echo $! > "{}/pid"

# Wait until the VM runs
{}"#,
            vm_dir.display(),
            config.ch_bin.display(),
            vm_dir.display(),
            os.boot_flags(
                config,
                options.resources.cpus,
                !options.resources.devices.is_empty(),
            ),
            crate::util::memory_flags(
                &options.resources.memory,
                !options.resources.devices.is_empty(),
            ),
            options.disk_format.disk_flags(&vm_dir),
            tap_name,
            mac,
            device_section,
            vm_dir.display(),
            vm_dir.display(),
            crate::util::ch_start_wait(&vm_dir, crate::util::CH_START_TIMEOUT),
        )
    };

    let start_script_path = vm_dir.join("start.sh");
    crate::util::write_string_to_file(&start_script_path, &start_script)?;

    // Make start script executable
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(&start_script_path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&start_script_path, perms)?;

    let message = if options.no_start {
        format!(
            "Successfully created VM '{}' from image '{}' (not started)",
            vm_name,
            image_ref.url()
        )
    } else {
        // Start the VM
        vm::start(config, vm_name, json).await?;
        format!(
            "Successfully created and started VM '{}' from image '{}'",
            vm_name,
            image_ref.url()
        )
    };

    if json {
        let result = crate::vm::VmResult {
            success: true,
            message,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        info!("✅ {}", message);

        if !options.no_start {
            // Show useful information about the VM
            let ip =
                crate::vm::get_routable_ip(config, vm_name).unwrap_or_else(|_| "N/A".to_string());
            info!("💡 VM IP address: {}", ip);
            info!("💡 Use 'meda stop {}' to stop the VM", vm_name);
            info!("💡 Use 'meda delete {}' to remove the VM", vm_name);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use tempfile::TempDir;

    use crate::guest::GuestOs;
    use crate::util::DiskFormat;

    fn run_opts(
        r: &crate::vm::VmResources,
        disk_format: DiskFormat,
        windows_autologon: bool,
    ) -> RunOptions<'static> {
        RunOptions {
            vm_name: None,
            registry: None,
            org: None,
            user_data_path: None,
            no_start: false,
            resources: r.clone(),
            disk_format,
            windows_autologon,
        }
    }

    #[test]
    fn autologon_vm_cold_boots_even_with_windows_snapshots_opted_in() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.windows_snapshot = true;
        let r = resources(2, "4G", "40G");
        let opts = run_opts(&r, DiskFormat::Qcow2, true);
        let reason = fast_path_blocker(&config, GuestOs::Windows, &opts).unwrap();
        assert!(reason.contains("password"), "{reason}");
    }

    #[test]
    fn plain_qcow2_vm_takes_the_fast_path() {
        let tmp = TempDir::new().unwrap();
        let r = resources(2, "1024M", "10G");
        let blocker = fast_path_blocker(
            &test_config(&tmp),
            GuestOs::Linux,
            &run_opts(&r, DiskFormat::Qcow2, false),
        );
        assert_eq!(blocker, None);
    }

    #[test]
    fn raw_disk_vm_cold_boots_and_says_why() {
        let tmp = TempDir::new().unwrap();
        let r = resources(2, "1024M", "10G");
        let reason = fast_path_blocker(
            &test_config(&tmp),
            GuestOs::Linux,
            &run_opts(&r, DiskFormat::Raw, false),
        )
        .unwrap();
        assert!(reason.contains("raw"), "{reason}");
    }

    #[test]
    fn vm_with_devices_cold_boots() {
        let tmp = TempDir::new().unwrap();
        let mut r = resources(2, "1024M", "10G");
        r.devices = vec!["/sys/bus/pci/devices/0000:01:00.0".to_string()];
        let blocker = fast_path_blocker(
            &test_config(&tmp),
            GuestOs::Linux,
            &run_opts(&r, DiskFormat::Qcow2, false),
        );
        assert!(blocker.is_some());
    }

    #[test]
    fn windows_vm_cold_boots_unless_snapshots_are_opted_in() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        let r = resources(2, "4G", "40G");
        config.windows_snapshot = false;
        let reason = fast_path_blocker(
            &config,
            GuestOs::Windows,
            &run_opts(&r, DiskFormat::Qcow2, false),
        )
        .unwrap();
        assert!(
            reason.contains(crate::guest::WINDOWS_SNAPSHOT_ENV),
            "{reason}"
        );

        config.windows_snapshot = true;
        let blocker = fast_path_blocker(
            &config,
            GuestOs::Windows,
            &run_opts(&r, DiskFormat::Qcow2, false),
        );
        assert_eq!(blocker, None);
    }

    #[test]
    fn oras_token_goes_to_stdin_not_the_command_line() {
        let mut cmd = std::process::Command::new("cat");
        oras_login_args(&mut cmd, Some("example-registry-token"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, ["--username", "token", "--password-stdin"]);

        // `cat` with no args echoes stdin: what oras would read.
        let mut cat = std::process::Command::new("cat");
        cat.stdout(std::process::Stdio::piped());
        oras_login_args(&mut cat, None);
        cat.stdin(std::process::Stdio::piped());
        let out = oras_spawn(&mut cat, Some("example-registry-token"))
            .unwrap()
            .wait_with_output()
            .unwrap();
        assert_eq!(out.stdout, b"example-registry-token");
    }

    #[test]
    fn oras_without_a_token_gets_no_login_flags() {
        let mut cmd = std::process::Command::new("oras");
        oras_login_args(&mut cmd, None);
        assert_eq!(cmd.get_args().count(), 0);
    }

    #[test]
    fn test_use_cold_boot() {
        assert!(!use_cold_boot(false, false));
        assert!(use_cold_boot(true, false));
        assert!(use_cold_boot(false, true));
        assert!(use_cold_boot(true, true));
    }

    fn resources(cpus: u8, memory: &str, disk_size: &str) -> crate::vm::VmResources {
        crate::vm::VmResources {
            memory: memory.to_string(),
            cpus,
            disk_size: disk_size.to_string(),
            devices: Vec::new(),
        }
    }

    const DIGEST_A: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST_B: &str =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config::new().unwrap();
        config.asset_dir = tmp.path().join("assets");
        config.vm_root = tmp.path().join("vms");
        fs::create_dir_all(&config.vm_root).unwrap();
        config
    }

    /// Write an image the way pull does: files into a staging dir, then
    /// hand it to the store under its registry digest.
    fn pull_into_store(
        config: &Config,
        image_ref: &ImageRef,
        digest: &str,
        disk: &[u8],
    ) -> crate::image_store::LocalImage {
        let staged = crate::image_store::staging_dir(config).unwrap();
        fs::write(staged.join("base.raw"), disk).unwrap();
        let mut artifacts = HashMap::new();
        artifacts.insert("base_image".to_string(), "base.raw".to_string());
        ImageManifest {
            name: image_ref.name.clone(),
            tag: image_ref.tag.clone(),
            registry: image_ref.registry.clone(),
            org: image_ref.org.clone(),
            artifacts,
            metadata: HashMap::new(),
            created: 0,
            digest: None,
        }
        .save(&staged)
        .unwrap();
        crate::image_store::install(config, image_ref, digest, &staged).unwrap()
    }

    fn local_ref(name: &str) -> ImageRef {
        ImageRef {
            registry: "ghcr.io".to_string(),
            org: "example".to_string(),
            name: name.to_string(),
            tag: "latest".to_string(),
        }
    }

    #[tokio::test]
    async fn imported_windows_disk_resolves_as_windows_image_with_that_disk() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let disk = tmp.path().join("win.raw");
        fs::write(&disk, b"windows disk bytes").unwrap();
        let image_ref = local_ref("win");

        create_from_disk(
            &config,
            &disk,
            crate::guest::GuestOs::Windows,
            &image_ref,
            true,
        )
        .await
        .unwrap();

        let local = crate::image_store::resolve(&config, &image_ref).unwrap();
        assert_eq!(
            crate::guest::GuestOs::of_metadata(&local.manifest.metadata),
            crate::guest::GuestOs::Windows
        );
        assert_eq!(
            fs::read(local.base_image().unwrap()).unwrap(),
            b"windows disk bytes"
        );
    }

    #[tokio::test]
    async fn collected_images_report_their_guest_os() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let disk = tmp.path().join("win.raw");
        fs::write(&disk, b"windows disk bytes").unwrap();
        create_from_disk(
            &config,
            &disk,
            crate::guest::GuestOs::Windows,
            &local_ref("win"),
            true,
        )
        .await
        .unwrap();
        pull_into_store(&config, &local_ref("ubuntu"), DIGEST_A, b"linux disk");

        let mut images = collect_images(&config).unwrap();
        images.sort_by(|a, b| a.name.cmp(&b.name));

        let summary: Vec<(&str, &str, &str)> = images
            .iter()
            .map(|i| (i.name.as_str(), i.org.as_str(), i.os.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("ubuntu", "example", "linux"),
                ("win", "example", "windows")
            ]
        );
    }

    #[test]
    fn no_images_dir_means_no_images() {
        let tmp = TempDir::new().unwrap();
        assert!(collect_images(&test_config(&tmp)).unwrap().is_empty());
    }

    #[tokio::test]
    async fn importing_a_qcow2_disk_is_refused() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let disk = tmp.path().join("win.qcow2");
        fs::write(&disk, b"QFI\xfb\0\0\0\x03rest").unwrap();

        let err = create_from_disk(
            &config,
            &disk,
            crate::guest::GuestOs::Windows,
            &local_ref("win"),
            true,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("qcow2"), "{err}");
    }

    /// Leave a template VM dir on disk as `meda run` does after building
    /// one: the VM's recorded image plus a memory snapshot.
    fn build_template_on_disk(
        config: &Config,
        name: &str,
        image: Option<&crate::image_store::LocalImage>,
    ) {
        let dir = config.vm_dir(name);
        fs::create_dir_all(dir.join("snapshot")).unwrap();
        fs::write(dir.join("snapshot").join("config.json"), "{}").unwrap();
        if let Some(image) = image {
            crate::image_store::record_vm_image(&dir, image).unwrap();
        }
    }

    #[test]
    fn test_repull_of_moved_tag_never_reuses_stale_template() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let image_ref = ImageRef::parse("ubuntu:latest", "ghcr.io", "cirunlabs").unwrap();
        let size = resources(4, "8G", "20G");

        // pull tag -> build template
        let old = pull_into_store(&config, &image_ref, DIGEST_A, b"old disk");
        let old_backing = old.base_image().unwrap();
        let old_plan = plan_template(&config, &old, &image_ref, &size).unwrap();
        assert!(!old_plan.ready);
        build_template_on_disk(&config, &old_plan.name, Some(&old));
        assert!(
            plan_template(&config, &old, &image_ref, &size)
                .unwrap()
                .ready
        );

        // pull the same tag again, now with new content
        let new = pull_into_store(&config, &image_ref, DIGEST_B, b"new disk");

        // The old template's backing file is untouched.
        assert_eq!(fs::read(&old_backing).unwrap(), b"old disk");
        // The tag now resolves to the new content at a different path.
        let current = crate::image_store::resolve(&config, &image_ref).unwrap();
        assert_eq!(current.digest, DIGEST_B);
        assert_ne!(current.base_image().unwrap(), old_backing);
        assert_eq!(
            fs::read(current.base_image().unwrap()).unwrap(),
            b"new disk"
        );
        assert_eq!(new.base_image().unwrap(), current.base_image().unwrap());
        // run must build a fresh template, not reuse the old one.
        let plan = plan_template(&config, &current, &image_ref, &size).unwrap();
        assert!(!plan.ready);
        assert_ne!(plan.name, old_plan.name);
    }

    #[test]
    fn test_upgrade_from_v051_layout_rebuilds_stale_template() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let image_ref = ImageRef::parse("ubuntu:latest", "ghcr.io", "cirunlabs").unwrap();
        let size = resources(4, "8G", "20G");

        // v0.5.1 on disk: image files inside the tag dir, no digest, and a
        // template named only by tag and size whose disk overlays that dir.
        let tag_dir = image_ref.local_dir(&config);
        fs::create_dir_all(&tag_dir).unwrap();
        fs::write(tag_dir.join("base.raw"), b"overwritten disk").unwrap();
        fs::write(
            tag_dir.join("manifest.json"),
            r#"{"name":"ubuntu","tag":"latest","registry":"ghcr.io","org":"cirunlabs",
                "artifacts":{"base_image":"base.raw"},"metadata":{},"created":1}"#,
        )
        .unwrap();
        let legacy_template = "__tpl_ghcr_io_cirunlabs_ubuntu_latest_4c_8G_20G";
        build_template_on_disk(&config, legacy_template, None);

        let local = crate::image_store::resolve(&config, &image_ref).unwrap();

        // Migrated: the tag points at a digest whose files hold the same bytes.
        assert!(local.digest.starts_with("sha256:"));
        assert_eq!(
            ImageManifest::load(&tag_dir).unwrap().digest.as_deref(),
            Some(local.digest.as_str())
        );
        assert_ne!(local.base_image().unwrap(), tag_dir.join("base.raw"));
        assert_eq!(
            fs::read(local.base_image().unwrap()).unwrap(),
            b"overwritten disk"
        );
        // The legacy file stays for overlays made by v0.5.1.
        assert_eq!(
            fs::read(tag_dir.join("base.raw")).unwrap(),
            b"overwritten disk"
        );
        // Resolving again is stable.
        assert_eq!(
            crate::image_store::resolve(&config, &image_ref)
                .unwrap()
                .digest,
            local.digest
        );

        // run must rebuild, and must remove the stale v0.5.1 template.
        let plan = plan_template(&config, &local, &image_ref, &size).unwrap();
        assert!(!plan.ready);
        assert_ne!(plan.name, legacy_template);
        assert!(plan.stale.contains(&legacy_template.to_string()));
    }

    #[test]
    fn test_superseded_template_removed_only_when_no_clone_uses_it() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let image_ref = ImageRef::parse("ubuntu:latest", "ghcr.io", "cirunlabs").unwrap();
        let size = resources(4, "8G", "20G");

        let old = pull_into_store(&config, &image_ref, DIGEST_A, b"old disk");
        let old_tpl = plan_template(&config, &old, &image_ref, &size)
            .unwrap()
            .name;
        build_template_on_disk(&config, &old_tpl, Some(&old));
        // A template for another size of the same image is not superseded.
        let other_size = plan_template(&config, &old, &image_ref, &resources(2, "4G", "20G"))
            .unwrap()
            .name;
        build_template_on_disk(&config, &other_size, Some(&old));
        // A running clone's disk overlays the old template's disk.
        fs::create_dir_all(config.vm_dir("ci-job-1")).unwrap();
        crate::snapshot::record_clone_source(&config.vm_dir("ci-job-1"), &old_tpl).unwrap();

        let new = pull_into_store(&config, &image_ref, DIGEST_B, b"new disk");
        let plan = plan_template(&config, &new, &image_ref, &size).unwrap();
        assert!(!plan.stale.contains(&old_tpl), "clone still needs it");
        assert!(!plan.stale.contains(&other_size));

        fs::remove_dir_all(config.vm_dir("ci-job-1")).unwrap();
        let plan = plan_template(&config, &new, &image_ref, &size).unwrap();
        assert!(plan.stale.contains(&old_tpl));
        assert!(!plan.stale.contains(&other_size));
    }

    #[test]
    fn test_v052_template_without_balloon_is_rebuilt_not_reused() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let image_ref = ImageRef::parse("ubuntu:latest", "ghcr.io", "cirunlabs").unwrap();
        let size = resources(4, "8G", "20G");
        let image = pull_into_store(&config, &image_ref, DIGEST_A, b"disk");

        // meda v0.5.2 built this template (no balloon device in its
        // snapshot) for the same digest and size.
        let v052 = "__tpl_ghcr_io_cirunlabs_ubuntu_latest_aaaaaaaaaaaa_4c_8G_20G";
        build_template_on_disk(&config, v052, Some(&image));
        fs::create_dir_all(config.vm_dir("ci-job-1")).unwrap();
        crate::snapshot::record_clone_source(&config.vm_dir("ci-job-1"), v052).unwrap();

        let plan = plan_template(&config, &image, &image_ref, &size).unwrap();
        assert!(!plan.ready);
        assert_ne!(plan.name, v052);
        assert!(
            !plan.stale.contains(&v052.to_string()),
            "clone still needs it"
        );

        fs::remove_dir_all(config.vm_dir("ci-job-1")).unwrap();
        let plan = plan_template(&config, &image, &image_ref, &size).unwrap();
        assert!(plan.stale.contains(&v052.to_string()));

        // The rebuilt template is reused on the next run.
        fs::remove_dir_all(config.vm_dir(v052)).unwrap();
        build_template_on_disk(&config, &plan.name, Some(&image));
        let next = plan_template(&config, &image, &image_ref, &size).unwrap();
        assert!(next.ready);
        assert_eq!(next.name, plan.name);
        assert!(next.stale.is_empty(), "{:?}", next.stale);
    }

    #[test]
    fn test_prune_keeps_old_digest_until_no_vm_uses_it() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let image_ref = ImageRef::parse("ubuntu:latest", "ghcr.io", "cirunlabs").unwrap();

        let old = pull_into_store(&config, &image_ref, DIGEST_A, b"old disk");
        let vm_dir = config.vm_dir("ci-job-1");
        fs::create_dir_all(&vm_dir).unwrap();
        crate::image_store::record_vm_image(&vm_dir, &old).unwrap();
        let new = pull_into_store(&config, &image_ref, DIGEST_B, b"new disk");

        crate::image_store::prune(&config).unwrap();
        assert_eq!(fs::read(old.base_image().unwrap()).unwrap(), b"old disk");

        fs::remove_dir_all(&vm_dir).unwrap();
        let (removed, _) = crate::image_store::prune(&config).unwrap();
        assert_eq!(removed, vec![DIGEST_A.to_string()]);
        assert!(old.base_image().is_err());
        assert_eq!(fs::read(new.base_image().unwrap()).unwrap(), b"new disk");
    }

    #[test]
    fn test_parse_resolved_digest_rejects_non_digests() {
        assert_eq!(
            parse_resolved_digest(&format!("{DIGEST_A}\n")).unwrap(),
            DIGEST_A
        );
        assert!(parse_resolved_digest("sha256:../../etc").is_err());
        assert!(parse_resolved_digest("Error: not found").is_err());
        assert!(parse_resolved_digest("").is_err());
    }

    #[test]
    fn test_template_name_is_per_vm_size() {
        // Clones inherit the template's CPUs, memory and disk, so a run
        // asking for a different size must not reuse another size's template.
        let image_ref = ImageRef::parse("ubuntu", "ghcr.io", "cirunlabs").unwrap();
        let small = template_name(&image_ref, DIGEST_A, &resources(2, "1G", "10G"));
        assert_eq!(
            small,
            template_name(&image_ref, DIGEST_A, &resources(2, "1G", "10G"))
        );
        assert_ne!(
            small,
            template_name(&image_ref, DIGEST_A, &resources(4, "1G", "10G"))
        );
        assert_ne!(
            small,
            template_name(&image_ref, DIGEST_A, &resources(2, "8G", "10G"))
        );
        assert_ne!(
            small,
            template_name(&image_ref, DIGEST_A, &resources(2, "1G", "20G"))
        );
    }

    #[test]
    fn test_image_ref_parse_simple() {
        let image_ref = ImageRef::parse("ubuntu", "ghcr.io", "cirunlabs").unwrap();
        assert_eq!(image_ref.registry, "ghcr.io");
        assert_eq!(image_ref.org, "cirunlabs");
        assert_eq!(image_ref.name, "ubuntu");
        assert_eq!(image_ref.tag, "latest");
    }

    #[test]
    fn test_image_ref_parse_with_tag() {
        let image_ref = ImageRef::parse("ubuntu:v1.0", "ghcr.io", "cirunlabs").unwrap();
        assert_eq!(image_ref.registry, "ghcr.io");
        assert_eq!(image_ref.org, "cirunlabs");
        assert_eq!(image_ref.name, "ubuntu");
        assert_eq!(image_ref.tag, "v1.0");
    }

    #[test]
    fn test_image_ref_parse_with_org() {
        let image_ref = ImageRef::parse("myorg/ubuntu:v1.0", "ghcr.io", "cirunlabs").unwrap();
        assert_eq!(image_ref.registry, "ghcr.io");
        assert_eq!(image_ref.org, "myorg");
        assert_eq!(image_ref.name, "ubuntu");
        assert_eq!(image_ref.tag, "v1.0");
    }

    #[test]
    fn test_image_ref_parse_with_registry() {
        let image_ref =
            ImageRef::parse("ghcr.io/myorg/ubuntu:v1.0", "registry.com", "defaultorg").unwrap();
        assert_eq!(image_ref.registry, "ghcr.io");
        assert_eq!(image_ref.org, "myorg");
        assert_eq!(image_ref.name, "ubuntu");
        assert_eq!(image_ref.tag, "v1.0");
    }

    #[test]
    fn test_image_ref_parse_registry_detection() {
        let image_ref =
            ImageRef::parse("registry.example.com/ubuntu", "ghcr.io", "cirunlabs").unwrap();
        assert_eq!(image_ref.registry, "registry.example.com");
        assert_eq!(image_ref.org, "cirunlabs");
        assert_eq!(image_ref.name, "ubuntu");
        assert_eq!(image_ref.tag, "latest");
    }

    #[test]
    fn test_pull_ref_pins_a_digest_after_the_tag() {
        let hex = "03033ec2943bedf1432006f881b1e7e59990171389945a67b58e7d07776999b5";
        let pinned = format!("ghcr.io/org/win:eval@sha256:{hex}");
        let (image, digest) = split_pinned_digest(&pinned).unwrap();
        assert_eq!(image, "ghcr.io/org/win:eval");
        assert_eq!(digest, Some(format!("sha256:{hex}")));

        assert_eq!(
            split_pinned_digest("ghcr.io/org/win:eval").unwrap(),
            ("ghcr.io/org/win:eval", None)
        );
        assert!(split_pinned_digest("ghcr.io/org/win:eval@sha256:../../etc").is_err());
        assert!(split_pinned_digest("ghcr.io/org/win:eval@md5:abc").is_err());
    }

    #[test]
    fn test_image_ref_url() {
        let image_ref = ImageRef {
            registry: "ghcr.io".to_string(),
            org: "cirunlabs".to_string(),
            name: "ubuntu".to_string(),
            tag: "v1.0".to_string(),
        };
        assert_eq!(image_ref.url(), "ghcr.io/cirunlabs/ubuntu:v1.0");
    }

    #[test]
    fn test_image_ref_local_dir() {
        let temp_dir = TempDir::new().unwrap();
        env::set_var("MEDA_ASSET_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_ASSET_DIR");

        let image_ref = ImageRef {
            registry: "ghcr.io".to_string(),
            org: "cirunlabs".to_string(),
            name: "ubuntu".to_string(),
            tag: "v1.0".to_string(),
        };

        let local_dir = image_ref.local_dir(&config);
        assert!(local_dir.to_string_lossy().contains("images"));
        assert!(local_dir.to_string_lossy().contains("ghcr_io"));
        assert!(local_dir.to_string_lossy().contains("cirunlabs"));
        assert!(local_dir.to_string_lossy().contains("ubuntu"));
        assert!(local_dir.to_string_lossy().contains("v1.0"));
    }

    #[test]
    fn pulled_image_keeps_pushed_os() {
        let json = br#"{"annotations":{"meda.metadata.os":"windows","meda.metadata.arch":"amd64","org.opencontainers.image.created":"x"}}"#;
        let remote = metadata_from_annotations(json);
        assert_eq!(remote.get("os").map(String::as_str), Some("windows"));
        assert!(!remote.contains_key("org.opencontainers.image.created"));
        let mut local = HashMap::from([
            ("pulled_from".to_string(), "ghcr.io/o/n:t".to_string()),
            ("os".to_string(), "ubuntu".to_string()),
        ]);
        merge_pulled_metadata(&mut local, remote);
        assert_eq!(local.get("os").map(String::as_str), Some("windows"));
        assert_eq!(
            local.get("pulled_from").map(String::as_str),
            Some("ghcr.io/o/n:t")
        );
        assert_eq!(
            crate::guest::GuestOs::of_metadata(&local),
            crate::guest::GuestOs::Windows
        );
    }

    #[test]
    fn pushed_pulled_keys_do_not_overwrite_this_pull() {
        let remote = metadata_from_annotations(
            br#"{"annotations":{"meda.metadata.pulled_from":"elsewhere","meda.metadata.pulled_at":"1"}}"#,
        );
        let mut local = HashMap::from([("pulled_from".to_string(), "here".to_string())]);
        merge_pulled_metadata(&mut local, remote);
        assert_eq!(local.get("pulled_from").map(String::as_str), Some("here"));
        assert!(!local.contains_key("pulled_at"));
    }

    #[test]
    fn manifest_without_meda_annotations_adds_nothing() {
        assert!(metadata_from_annotations(br#"{"annotations":{"a":"b"}}"#).is_empty());
        assert!(metadata_from_annotations(b"not json").is_empty());
    }

    #[test]
    fn manifest_is_fetched_by_the_digest_that_was_pulled() {
        let image_ref = local_ref("win");
        assert_eq!(
            digest_ref(&image_ref, DIGEST_A),
            format!("ghcr.io/example/win@{DIGEST_A}")
        );
    }

    #[test]
    fn test_image_manifest_save_and_load() {
        let temp_dir = TempDir::new().unwrap();

        let mut artifacts = HashMap::new();
        artifacts.insert("base_image".to_string(), "base.raw".to_string());

        let mut metadata = HashMap::new();
        metadata.insert("os".to_string(), "ubuntu".to_string());

        let manifest = ImageManifest {
            name: "test".to_string(),
            tag: "latest".to_string(),
            registry: "ghcr.io".to_string(),
            org: "cirunlabs".to_string(),
            artifacts,
            metadata,
            created: 1234567890,
            digest: None,
        };

        // Save manifest
        manifest.save(temp_dir.path()).unwrap();

        // Load manifest
        let loaded = ImageManifest::load(temp_dir.path()).unwrap();
        assert_eq!(loaded.name, "test");
        assert_eq!(loaded.tag, "latest");
        assert_eq!(loaded.registry, "ghcr.io");
        assert_eq!(loaded.org, "cirunlabs");
        assert_eq!(loaded.created, 1234567890);
        assert_eq!(
            loaded.artifacts.get("base_image"),
            Some(&"base.raw".to_string())
        );
        assert_eq!(loaded.metadata.get("os"), Some(&"ubuntu".to_string()));
    }

    #[test]
    fn test_image_manifest_load_missing_file() {
        let temp_dir = TempDir::new().unwrap();
        let result = ImageManifest::load(temp_dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_calculate_directory_size() {
        let temp_dir = TempDir::new().unwrap();

        // Create some test files
        std::fs::write(temp_dir.path().join("file1.txt"), "hello").unwrap();
        std::fs::write(temp_dir.path().join("file2.txt"), "world!").unwrap();

        let size = calculate_directory_size(temp_dir.path()).unwrap();
        assert_eq!(size, 11); // "hello" (5) + "world!" (6)
    }

    #[test]
    fn test_calculate_directory_size_with_subdirs() {
        let temp_dir = TempDir::new().unwrap();

        // Create files and subdirectories
        std::fs::write(temp_dir.path().join("file1.txt"), "hello").unwrap();

        let subdir = temp_dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        std::fs::write(subdir.join("file2.txt"), "world!").unwrap();

        let size = calculate_directory_size(temp_dir.path()).unwrap();
        assert_eq!(size, 11); // "hello" (5) + "world!" (6)
    }

    #[tokio::test]
    async fn test_list_empty_images_dir() {
        let temp_dir = TempDir::new().unwrap();

        env::set_var("MEDA_ASSET_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_ASSET_DIR");

        // Should not error when images directory doesn't exist
        let result = list(&config, true).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_prune_missing_images_dir() {
        let temp_dir = TempDir::new().unwrap();

        env::set_var("MEDA_ASSET_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_ASSET_DIR");

        // Should not error when images directory doesn't exist
        let result = prune(&config, false, false, true).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_remove_nonexistent_image() {
        let temp_dir = TempDir::new().unwrap();

        env::set_var("MEDA_ASSET_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_ASSET_DIR");

        // Should handle gracefully when image doesn't exist
        let result = remove(&config, "nonexistent", None, None, true, true).await;
        assert!(result.is_ok());
    }
}
