use crate::error::{Error, Result};
use indicatif::{ProgressBar, ProgressStyle};
use log::{debug, info};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn run_command(program: &str, args: &[&str]) -> Result<()> {
    debug!("Running command: {} {}", program, args.join(" "));

    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| Error::CommandFailed(format!("{} {}: {}", program, args.join(" "), e)))?;

    if !status.success() {
        return Err(Error::CommandFailed(format!(
            "{} {} failed with exit code: {:?}",
            program,
            args.join(" "),
            status.code()
        )));
    }

    Ok(())
}

pub fn run_command_with_output(program: &str, args: &[&str]) -> Result<Output> {
    debug!(
        "Running command with output: {} {}",
        program,
        args.join(" ")
    );

    Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::CommandFailed(format!("{} {}: {}", program, args.join(" "), e)))
}

pub fn run_command_quietly(program: &str, args: &[&str]) -> Result<()> {
    debug!("Running command quietly: {} {}", program, args.join(" "));

    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::CommandFailed(format!("{} {}: {}", program, args.join(" "), e)))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::CommandFailed(format!(
            "{} {} failed with exit code: {:?}\nError output: {}",
            program,
            args.join(" "),
            output.status.code(),
            stderr
        )));
    }

    Ok(())
}

pub async fn download_file(url: &str, dest: &Path) -> Result<()> {
    debug!("Downloading {} to {}", url, dest.display());

    let response = reqwest::get(url).await?;

    if !response.status().is_success() {
        return Err(Error::DownloadFailed(
            url.to_string(),
            format!("HTTP status: {}", response.status()),
        ));
    }

    let total_size = response.content_length();
    // Create progress bar if we know the content length and it's a substantial download
    let pb = if let Some(size) = total_size {
        if size > 1_000_000 {
            // Show progress for files > 1MB
            let progress_bar = ProgressBar::new(size);
            progress_bar.set_style(
                ProgressStyle::default_bar()
                    .template("{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})")
                    .unwrap()
                    .progress_chars("#>-")
            );

            // Extract filename from path for display
            let filename = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            progress_bar.set_message(format!("Downloading {}", filename));

            println!(
                "📥 Downloading {} ({:.1} MB)...",
                filename,
                size as f64 / 1_000_000.0
            );

            Some(progress_bar)
        } else {
            None
        }
    } else {
        // No content length available, create a spinner for unknown size downloads
        let filename = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");

        println!("📥 Downloading {}...", filename);

        let progress_bar = ProgressBar::new_spinner();
        progress_bar.set_style(
            ProgressStyle::default_spinner()
                .template("{spinner:.green} Downloading... {bytes} ({bytes_per_sec})")
                .unwrap(),
        );
        progress_bar.set_message(format!("Downloading {}", filename));

        Some(progress_bar)
    };

    // Stream the download
    let mut file = fs::File::create(dest)?;
    let mut downloaded = 0u64;
    let mut stream = response.bytes_stream();

    use futures_util::StreamExt;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk)?;

        downloaded += chunk.len() as u64;
        if let Some(ref pb) = pb {
            pb.set_position(downloaded);
        }
    }

    if let Some(pb) = pb {
        pb.finish_with_message("Download complete");
    }

    Ok(())
}

/// Install the executable at `url` to `dest` unless `dest` already holds the
/// file with SHA-256 `sha256`; a binary with any other hash (e.g. one from an
/// older pin) is replaced. The download lands in a sibling temp file and only
/// replaces `dest` once its hash matches, so a wrong or tampered release
/// never ends up where meda runs it.
pub async fn ensure_pinned_binary(url: &str, sha256: &str, dest: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if file_sha256(dest).ok().as_deref() == Some(sha256) {
        return Ok(());
    }
    info!("Installing {} from {}", dest.display(), url);
    let tmp = dest.with_extension("download");
    download_file(url, &tmp).await?;
    let actual = file_sha256(&tmp)?;
    if actual != sha256 {
        fs::remove_file(&tmp).ok();
        return Err(Error::DownloadFailed(
            url.to_string(),
            format!("sha256 mismatch: expected {sha256}, got {actual}"),
        ));
    }
    let mut perms = fs::metadata(&tmp)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tmp, perms)?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn check_dependency(program: &str) -> Result<()> {
    match Command::new("which").arg(program).output() {
        Ok(output) if output.status.success() => Ok(()),
        _ => Err(Error::DependencyNotFound(program.to_string())),
    }
}

pub fn ensure_dependency(program: &str, package: &str) -> Result<()> {
    if check_dependency(program).is_err() {
        return Err(Error::Other(format!(
            "Required dependency '{}' not found. Please install it using your package manager.\n\
            \n\
            For Debian/Ubuntu: sudo apt install {}\n\
            For Fedora/RHEL:   sudo dnf install {}\n\
            For Arch Linux:    sudo pacman -S {}",
            program, package, package, package
        )));
    }
    Ok(())
}

pub fn check_process_running(pid: u32) -> bool {
    match Command::new("ps").args(["-p", &pid.to_string()]).output() {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

/// Resize a raw disk image to the specified size
///
/// Uses `--shrink` to allow both growing and shrinking the disk image.
/// The `--shrink` flag is required by qemu-img when the target size is smaller
/// than the current size, and is safely ignored when growing.
/// See: https://www.qemu.org/docs/master/tools/qemu-img.html
///
/// # Arguments
/// * `disk_path` - Path to the raw disk image
/// * `size` - Target size (e.g., "25G", "1024M")
pub fn resize_raw_disk(disk_path: &Path, size: &str) -> Result<()> {
    run_command(
        "qemu-img",
        &[
            "resize",
            "-f",
            "raw",
            "--shrink",
            disk_path.to_str().unwrap(),
            size,
        ],
    )?;

    // After resizing the raw file, grow the GPT partition table so the
    // largest Linux partition fills the new disk size. Without this,
    // the kernel sees the old (small) partition and the EXT4 superblock
    // extends beyond it, causing "bad geometry" boot failures.
    crate::gpt::grow_largest_partition(disk_path)
}

/// Create a qcow2 overlay image with a raw backing file.
/// This is instant (no data copy) - the overlay stores only written blocks.
/// If size is None, the overlay inherits the backing file's virtual size.
pub fn create_qcow2_overlay(
    backing_file: &Path,
    overlay_path: &Path,
    size: Option<&str>,
) -> Result<()> {
    create_qcow2_overlay_with_fmt(backing_file, "raw", overlay_path, size)
}

/// Create a qcow2 overlay with an explicit backing format. Use `qcow2`
/// when layering over an existing qcow2 (template → clone). Passing
/// `raw` for a qcow2 backing makes qemu-img mis-interpret the backing's
/// on-disk size as its virtual size, which is how clones ended up with
/// ~60MB virtual size instead of inheriting the template's 10G.
pub fn create_qcow2_overlay_with_fmt(
    backing_file: &Path,
    backing_fmt: &str,
    overlay_path: &Path,
    size: Option<&str>,
) -> Result<()> {
    let mut args = vec![
        "create",
        "-f",
        "qcow2",
        "-b",
        backing_file.to_str().unwrap(),
        "-F",
        backing_fmt,
        overlay_path.to_str().unwrap(),
    ];
    if let Some(s) = size {
        args.push(s);
    }
    // qemu-img prints a "Formatting ..." info line to stdout that
    // pollutes `meda run --json` and breaks jq. Capture it quietly —
    // we surface only a real error (stderr + non-zero exit) if the
    // create itself fails.
    run_command_quietly("qemu-img", &args)
}

pub fn write_string_to_file(path: &Path, content: &str) -> Result<()> {
    fs::write(path, content).map_err(Error::Io)
}

/// Write `content` to `path` readable and writable by the owner only
/// (mode 0600), for files holding a secret such as a VM's password.
pub fn write_private_file(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` applies only when the file is created; narrow an existing one.
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

/// Build the cloud-hypervisor `--memory` and `--balloon` flags for a VM.
///
/// VFIO device passthrough requires the guest RAM to be shared (mmap
/// MAP_SHARED) so the IOMMU can DMA-map it; without `shared=on`,
/// `VFIO_IOMMU_MAP_DMA` fails with EINVAL and the VM never boots. Such VMs
/// get no balloon: it would free host pages a device still DMA-maps.
///
/// Plain VMs keep private RAM plus an empty virtio-balloon with free page
/// reporting, so memory the guest frees goes back to the host instead of
/// staying resident until the VM exits.
pub fn memory_flags(size: &str, has_devices: bool) -> String {
    if has_devices {
        format!("--memory size={size},shared=on")
    } else {
        format!("--memory size={size} --balloon size=0,deflate_on_oom=on,free_page_reporting=on")
    }
}

/// Default guest physical-address width to fall back to when the host IOMMU
/// width cannot be read. 39 bits (512 GiB) is the common Intel client/
/// workstation DMAR width and is ample for any CI guest.
const DEFAULT_IOMMU_WIDTH: u8 = 39;

/// Parse the host IOMMU (DMAR) address width from kernel-log text of the form
/// `DMAR: Host address width 39`. Returns None if absent.
pub fn parse_iommu_width(dmesg: &str) -> Option<u8> {
    for line in dmesg.lines() {
        if let Some(idx) = line.find("Host address width") {
            let tail = &line[idx + "Host address width".len()..];
            if let Some(tok) = tail.split_whitespace().next() {
                if let Ok(w) = tok.trim().parse::<u8>() {
                    return Some(w);
                }
            }
        }
    }
    None
}

/// Detect the host IOMMU address width (falls back to DEFAULT_IOMMU_WIDTH).
///
/// cloud-hypervisor sizes the guest's 64-bit MMIO aperture from the CPU's
/// physical-address width, which on many hosts exceeds the IOMMU's addressable
/// range. When a VFIO device's relocated BAR lands above that range, the DMA
/// map of its MMIO region is rejected with EINVAL. Capping the guest phys
/// width to the IOMMU width keeps the aperture mappable.
pub fn detect_iommu_width() -> u8 {
    if let Ok(out) = std::process::Command::new("dmesg").output() {
        if let Some(w) = parse_iommu_width(&String::from_utf8_lossy(&out.stdout)) {
            return w;
        }
    }
    DEFAULT_IOMMU_WIDTH
}

/// Build the cloud-hypervisor `--cpus` value. With devices attached, the guest
/// physical-address width is capped to the host IOMMU width so passthrough BAR
/// MMIO stays within the IOMMU's mappable range.
pub fn cpus_flag_value<T: std::fmt::Display>(boot: T, has_devices: bool) -> String {
    if has_devices {
        format!("boot={boot},max_phys_bits={}", detect_iommu_width())
    } else {
        format!("boot={boot}")
    }
}

/// Parse a disk size as meda's CLI takes it (`10G`, `5120M`, `40g`,
/// `1T`, or plain bytes) into bytes. Units are binary (1G = 2^30).
pub fn parse_size_bytes(size: &str) -> Option<u64> {
    let size = size.trim();
    let (num, shift) = match size.chars().last()?.to_ascii_uppercase() {
        'K' => (&size[..size.len() - 1], 10),
        'M' => (&size[..size.len() - 1], 20),
        'G' => (&size[..size.len() - 1], 30),
        'T' => (&size[..size.len() - 1], 40),
        _ => (size, 0),
    };
    num.parse::<u64>().ok()?.checked_mul(1u64 << shift)
}

/// The size to grow a VM's root disk to, given the requested size and the
/// base disk's size in bytes. Never smaller than the base: a qcow2 overlay
/// smaller than its backing file cuts off the end of the disk (a 10G
/// overlay over a 40G Windows image cannot boot), and raw resize refuses
/// to shrink. None means keep the base size.
pub fn grow_only_size(requested: Option<&str>, base_bytes: u64) -> Option<String> {
    let requested = requested?;
    match parse_size_bytes(requested) {
        Some(bytes) if bytes <= base_bytes => None,
        _ => Some(requested.to_string()),
    }
}

/// How a VM's root disk is stored in its VM dir.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum DiskFormat {
    /// `rootfs.qcow2`, an overlay whose backing file is the image's raw
    /// base disk. Instant to create; only written blocks take space.
    #[default]
    Qcow2,
    /// `rootfs.raw`, a full sparse copy of the base disk. Cloud
    /// Hypervisor's Windows guide documents only raw disks, so this is
    /// the fallback if qcow2 overlays turn out not to work for Windows.
    /// Cold boot only: the template/clone fast path layers qcow2 overlays.
    Raw,
}

impl DiskFormat {
    /// Create the VM's root disk in `vm_dir` from the raw `base` disk.
    /// `size` grows the virtual disk; the guest extends its own partition.
    pub fn create_rootfs(self, base: &Path, vm_dir: &Path, size: Option<&str>) -> Result<()> {
        match self {
            DiskFormat::Qcow2 => create_qcow2_overlay(base, &vm_dir.join("rootfs.qcow2"), size),
            DiskFormat::Raw => {
                let rootfs = vm_dir.join("rootfs.raw");
                copy_sparse(base, &rootfs)?;
                if let Some(size) = size {
                    // Grow the file only, like the qcow2 overlay's larger
                    // virtual size; the partition table is left alone.
                    run_command(
                        "qemu-img",
                        &["resize", "-f", "raw", rootfs.to_str().unwrap(), size],
                    )?;
                }
                Ok(())
            }
        }
    }

    /// Build the cloud-hypervisor `--disk` flag for a VM's rootfs and
    /// cloud-init ISO. Every disk names its `image_type`: cloud-hypervisor
    /// v54+ refuses to start without it. Shared by the VM and image
    /// start-script builders.
    pub fn disk_flags(self, vm_dir: &Path) -> String {
        let d = vm_dir.display();
        let rootfs = match self {
            DiskFormat::Qcow2 => format!("path={d}/rootfs.qcow2,image_type=qcow2,backing_files=on"),
            DiskFormat::Raw => format!("path={d}/rootfs.raw,image_type=raw"),
        };
        format!("--disk {rootfs} path=\"{d}/ci.iso\",image_type=raw")
    }
}

/// Build the cloud-hypervisor `--device path=...` VFIO passthrough section for
/// a VM's devices, or an empty string when there are none. Shared by the VM
/// and image start-script builders so the flag format lives in one place.
pub fn device_flags(devices: &[String]) -> String {
    if devices.is_empty() {
        return String::new();
    }
    let args: Vec<String> = devices
        .iter()
        .map(|d| format!("  --device path={d}"))
        .collect();
    format!(" \\\n{}", args.join(" \\\n"))
}

/// Convert a duration to a human-readable format
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();

    if secs < 60 {
        format!("{} seconds ago", secs)
    } else if secs < 3600 {
        let mins = secs / 60;
        if mins == 1 {
            "1 minute ago".to_string()
        } else {
            format!("{} minutes ago", mins)
        }
    } else if secs < 86400 {
        let hours = secs / 3600;
        if hours == 1 {
            "1 hour ago".to_string()
        } else {
            format!("{} hours ago", hours)
        }
    } else {
        let days = secs / 86400;
        if days == 1 {
            "1 day ago".to_string()
        } else {
            format!("{} days ago", days)
        }
    }
}

/// Convert a timestamp to a human-readable format
pub fn format_timestamp(timestamp: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if timestamp > now {
        "in the future".to_string()
    } else {
        let duration = Duration::from_secs(now - timestamp);
        format_duration(duration)
    }
}

/// Copy `src` to `dst`, leaving runs of zero bytes as holes in `dst`, and
/// copying `src`'s permissions. A raw disk image is mostly zeros, so this
/// writes (and allocates) only its real data; `fs::copy` writes it all.
/// Holes already in `src` are skipped without being read.
pub fn copy_sparse(src: &Path, dst: &Path) -> Result<()> {
    use nix::unistd::{lseek, Whence};
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;

    const BLOCK: usize = 1024 * 1024;
    let zeros = vec![0u8; BLOCK];
    let mut buf = vec![0u8; BLOCK];

    let input = fs::File::open(src)?;
    let len = input.metadata()?.len();
    let output = fs::File::create(dst)?;
    output.set_len(len)?;

    let fd = input.as_raw_fd();
    let mut pos: u64 = 0;
    while pos < len {
        // Next data region; ENXIO means only a hole remains.
        let data = match lseek(fd, pos as i64, Whence::SeekData) {
            Ok(off) => off as u64,
            Err(nix::errno::Errno::ENXIO) => break,
            Err(e) => return Err(std::io::Error::from(e).into()),
        };
        let hole = lseek(fd, data as i64, Whence::SeekHole).map_err(std::io::Error::from)? as u64;
        let mut off = data;
        while off < hole {
            let n = ((hole - off) as usize).min(BLOCK);
            input.read_exact_at(&mut buf[..n], off)?;
            // Slice equality compiles to memcmp, fast even in debug builds.
            if buf[..n] != zeros[..n] {
                output.write_all_at(&buf[..n], off)?;
            }
            off += n as u64;
        }
        pos = hole;
    }
    fs::set_permissions(dst, input.metadata()?.permissions())?;
    Ok(())
}

/// How long a VM start script waits for cloud-hypervisor to run the VM.
pub const CH_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Shell lines for a VM start script, run right after cloud-hypervisor is
/// launched in the background with its pid in `{vm_dir}/pid`: poll until
/// it serves its API socket and return then, fail at once if it exits,
/// and fail after `timeout` otherwise.
pub fn ch_start_wait(vm_dir: &Path, timeout: Duration) -> String {
    const POLL: Duration = Duration::from_millis(50);
    let vmdir = vm_dir.display();
    let timeout_cs = timeout.as_millis().div_ceil(10);
    let secs = timeout.as_secs_f64();
    format!(
        r#"ch_pid="$(cat "{vmdir}/pid" 2>/dev/null)"
# Time since boot in centiseconds: unlike the wall clock, it never jumps.
ch_now() {{ local up; read -r up _ < /proc/uptime; echo $(( 10#${{up/./}} )); }}
ch_deadline=$(( $(ch_now) + {timeout_cs} ))
until [ -S "{vmdir}/api.sock" ]; do
  if [ -z "$ch_pid" ] || [ ! -d "/proc/$ch_pid" ]; then
    echo "ERROR: Cloud Hypervisor exited during start. Check log: {vmdir}/ch.log" >&2
    exit 1
  fi
  if [ "$(ch_now)" -ge "$ch_deadline" ]; then
    echo "ERROR: Cloud Hypervisor did not open its API socket within {secs} s. Check log: {vmdir}/ch.log" >&2
    exit 1
  fi
  sleep {poll}
done
if [ ! -d "/proc/$ch_pid" ]; then
  echo "ERROR: Cloud Hypervisor exited during start. Check log: {vmdir}/ch.log" >&2
  exit 1
fi
"#,
        poll = POLL.as_secs_f64(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::NamedTempFile;

    const BIN_BODY: &[u8] = b"pinned binary contents";
    // sha256 of BIN_BODY
    const BIN_SHA256: &str = "7a98613920ee544bb51251b9968cfd12ea5bf9cfde4d4da1a1543ea965e10245";

    /// Serve `body` to a single HTTP request on 127.0.0.1; returns its URL.
    async fn serve_once(body: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });
        format!("http://{addr}/bin")
    }

    #[tokio::test]
    async fn ensure_pinned_binary_installs_matching_download() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cloud-hypervisor");
        let url = serve_once(BIN_BODY).await;

        ensure_pinned_binary(&url, BIN_SHA256, &dest).await.unwrap();

        assert_eq!(fs::read(&dest).unwrap(), BIN_BODY);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }

    #[tokio::test]
    async fn ensure_pinned_binary_rejects_download_with_wrong_hash() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cloud-hypervisor");
        let url = serve_once(b"tampered release").await;

        let err = ensure_pinned_binary(&url, BIN_SHA256, &dest)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A URL on a port nothing listens on, so any download attempt fails.
    fn dead_url() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}/bin")
    }

    #[tokio::test]
    async fn ensure_pinned_binary_keeps_current_binary_without_downloading() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cloud-hypervisor");
        fs::write(&dest, BIN_BODY).unwrap();

        ensure_pinned_binary(&dead_url(), BIN_SHA256, &dest)
            .await
            .unwrap();

        assert_eq!(fs::read(&dest).unwrap(), BIN_BODY);
    }

    #[tokio::test]
    async fn ensure_pinned_binary_replaces_binary_from_another_pin() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cloud-hypervisor");
        fs::write(&dest, b"previously pinned release").unwrap();
        let url = serve_once(BIN_BODY).await;

        ensure_pinned_binary(&url, BIN_SHA256, &dest).await.unwrap();

        assert_eq!(fs::read(&dest).unwrap(), BIN_BODY);
    }

    #[test]
    fn test_run_command_success() {
        let result = run_command("echo", &["hello"]);
        assert!(result.is_ok());
    }

    #[test]
    fn plain_vm_memory_is_private_and_returned_through_a_balloon() {
        let f = memory_flags("8G", false);
        assert!(f.starts_with("--memory size=8G "), "{f}");
        assert!(!f.contains("shared=on"), "{f}");
        let balloon = f.split("--balloon ").nth(1).expect(&f);
        assert!(balloon.contains("size=0"), "{f}");
        assert!(balloon.contains("free_page_reporting=on"), "{f}");
        assert!(balloon.contains("deflate_on_oom=on"), "{f}");
    }

    #[test]
    fn passthrough_vm_memory_is_shared_and_never_ballooned() {
        // A balloon would free guest pages a VFIO device still DMA-maps.
        assert_eq!(memory_flags("8G", true), "--memory size=8G,shared=on");
    }

    #[test]
    fn parses_iommu_width_from_dmesg() {
        let d = "foo\n[ 0.5] DMAR: Host address width 39\nbar";
        assert_eq!(parse_iommu_width(d), Some(39));
        assert_eq!(parse_iommu_width("no dmar line here"), None);
    }

    #[test]
    fn cpus_flag_caps_phys_bits_only_with_devices() {
        assert_eq!(cpus_flag_value(4, false), "boot=4");
        let with = cpus_flag_value(4, true);
        assert!(with.starts_with("boot=4,max_phys_bits="), "got {with}");
    }

    #[test]
    fn disk_flags_declare_image_type_for_every_disk() {
        let flags = DiskFormat::Qcow2.disk_flags(Path::new("/vms/a"));
        let disks: Vec<&str> = flags
            .strip_prefix("--disk ")
            .expect(&flags)
            .split(' ')
            .collect();
        assert_eq!(disks.len(), 2, "{flags}");
        assert!(disks[0].contains("/vms/a/rootfs.qcow2"), "{flags}");
        assert!(disks[0].contains("image_type=qcow2"), "{flags}");
        assert!(disks[1].contains("/vms/a/ci.iso"), "{flags}");
        assert!(disks[1].contains("image_type=raw"), "{flags}");
    }

    #[test]
    fn disk_sizes_parse_with_binary_units() {
        assert_eq!(parse_size_bytes("10G"), Some(10 << 30));
        assert_eq!(parse_size_bytes("40g"), Some(40 << 30));
        assert_eq!(parse_size_bytes("5120M"), Some(5120 << 20));
        assert_eq!(parse_size_bytes("1T"), Some(1 << 40));
        assert_eq!(parse_size_bytes("4096"), Some(4096));
        assert_eq!(parse_size_bytes("lots"), None);
        assert_eq!(parse_size_bytes(""), None);
    }

    #[test]
    fn root_disk_never_shrinks_below_the_image() {
        let forty = 40u64 << 30;
        assert_eq!(grow_only_size(Some("10G"), forty), None);
        assert_eq!(grow_only_size(Some("40G"), forty), None);
        assert_eq!(grow_only_size(Some("60G"), forty), Some("60G".to_string()));
        assert_eq!(grow_only_size(None, forty), None);
        // An unparseable size is passed on for qemu-img to report.
        assert_eq!(
            grow_only_size(Some("lots"), forty),
            Some("lots".to_string())
        );
    }

    #[test]
    fn raw_disk_flags_boot_the_raw_rootfs_without_backing_files() {
        let flags = DiskFormat::Raw.disk_flags(Path::new("/vms/a"));
        assert_eq!(
            flags,
            "--disk path=/vms/a/rootfs.raw,image_type=raw path=\"/vms/a/ci.iso\",image_type=raw"
        );
    }

    #[test]
    fn private_files_are_owner_only_even_when_replacing_a_public_one() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("user-data");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write_private_file(&path, "secret").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn raw_rootfs_is_a_copy_of_the_base_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("base.raw");
        fs::write(&base, b"base disk").unwrap();
        let vm_dir = tmp.path().join("vm");
        fs::create_dir_all(&vm_dir).unwrap();

        DiskFormat::Raw.create_rootfs(&base, &vm_dir, None).unwrap();

        assert_eq!(fs::read(vm_dir.join("rootfs.raw")).unwrap(), b"base disk");
        assert!(!vm_dir.join("rootfs.qcow2").exists());
        // The VM writes to its own copy, never to the image's base disk.
        fs::write(vm_dir.join("rootfs.raw"), b"guest wrote").unwrap();
        assert_eq!(fs::read(&base).unwrap(), b"base disk");
    }

    #[test]
    fn device_flags_empty_or_formatted() {
        assert_eq!(device_flags(&[]), "");
        let f = device_flags(&["/sys/bus/pci/devices/0000:01:00.0".to_string()]);
        assert!(
            f.contains("--device path=/sys/bus/pci/devices/0000:01:00.0"),
            "{f}"
        );
        assert_eq!(
            device_flags(&["/a".to_string(), "/b".to_string()])
                .matches("--device path=")
                .count(),
            2
        );
    }

    #[test]
    fn test_run_command_failure() {
        let result = run_command("false", &[]);
        assert!(result.is_err());
    }

    #[test]
    fn test_run_command_with_output_success() {
        let result = run_command_with_output("echo", &["hello"]);
        assert!(result.is_ok());

        let output = result.unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "hello");
    }

    #[test]
    fn test_run_command_with_output_failure() {
        let result = run_command_with_output("false", &[]);
        assert!(result.is_ok()); // Command runs but fails

        let output = result.unwrap();
        assert!(!output.status.success());
    }

    #[test]
    fn test_check_dependency_exists() {
        let result = check_dependency("echo");
        assert!(result.is_ok());
    }

    #[test]
    fn test_check_dependency_missing() {
        let result = check_dependency("nonexistent-command-12345");
        assert!(result.is_err());
    }

    #[test]
    fn test_check_process_running() {
        let current_pid = std::process::id();
        assert!(check_process_running(current_pid));

        assert!(!check_process_running(999999));
    }

    #[test]
    fn test_write_string_to_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        let content = "test content";
        let result = write_string_to_file(path, content);
        assert!(result.is_ok());

        let read_content = fs::read_to_string(path).unwrap();
        assert_eq!(read_content, content);
    }

    #[test]
    fn copy_sparse_copies_content_and_leaves_zero_runs_unallocated() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        const MIB: u64 = 1024 * 1024;
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("disk.raw");
        let dst = dir.path().join("copy.raw");

        // 64 MiB image: a hole, 8 MiB of zeros actually written to disk
        // (as a cache restore produces), and two small data regions.
        let f = fs::File::create(&src).unwrap();
        f.set_len(64 * MIB).unwrap();
        f.write_all_at(&vec![0u8; 8 * MIB as usize], 8 * MIB)
            .unwrap();
        f.write_all_at(b"boot sector", 0).unwrap();
        f.write_all_at(&vec![0xAB; MIB as usize], 40 * MIB).unwrap();
        f.sync_all().unwrap();
        drop(f);

        copy_sparse(&src, &dst).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
        // Only the two data regions should be allocated (a few MiB at most,
        // allowing for filesystem block rounding), not the 8 MiB of zeros.
        let allocated = fs::metadata(&dst).unwrap().blocks() * 512;
        assert!(
            allocated < 4 * MIB,
            "copy allocates {allocated} bytes; zero runs were written out"
        );
    }

    mod ch_start_wait {
        use super::super::ch_start_wait;
        use std::path::Path;
        use std::process::{Child, Command, Output};
        use std::time::{Duration, Instant};

        // A live process standing in for cloud-hypervisor, its pid recorded
        // where the start script writes it.
        fn fake_ch(dir: &Path) -> Child {
            let child = Command::new("sleep").arg("30").spawn().unwrap();
            std::fs::write(dir.join("pid"), child.id().to_string()).unwrap();
            child
        }

        fn run_wait(dir: &Path, timeout: Duration) -> (Output, Duration) {
            let t = Instant::now();
            let out = Command::new("bash")
                .arg("-c")
                .arg(ch_start_wait(dir, timeout))
                .output()
                .unwrap();
            (out, t.elapsed())
        }

        fn serve_api(dir: &Path) -> std::os::unix::net::UnixListener {
            std::os::unix::net::UnixListener::bind(dir.join("api.sock")).unwrap()
        }

        #[test]
        fn returns_once_the_api_socket_is_up() {
            let dir = tempfile::tempdir().unwrap();
            let mut ch = fake_ch(dir.path());
            let api_dir = dir.path().to_path_buf();
            let api = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                serve_api(&api_dir)
            });

            let (out, took) = run_wait(dir.path(), Duration::from_secs(10));
            drop(api.join().unwrap());
            ch.kill().unwrap();
            ch.wait().unwrap();

            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{err}");
            assert!(
                took >= Duration::from_millis(300),
                "returned before ready: {took:?}"
            );
            // Well inside the 10 s deadline: it returned because CH was up.
            assert!(
                took < Duration::from_secs(5),
                "slow to notice ready: {took:?}"
            );
        }

        #[test]
        fn fails_at_the_deadline_when_the_api_never_comes_up() {
            let dir = tempfile::tempdir().unwrap();
            let mut ch = fake_ch(dir.path());

            let (out, took) = run_wait(dir.path(), Duration::from_secs(1));
            ch.kill().unwrap();
            ch.wait().unwrap();

            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{err}");
            assert!(err.contains("within 1 s"), "{err}");
            assert!(err.contains("ch.log"), "{err}");
            assert!(
                took >= Duration::from_secs(1),
                "gave up early: {took:?}: {err}"
            );
            assert!(
                took < Duration::from_secs(5),
                "overran the deadline: {took:?}"
            );
        }

        #[test]
        fn fails_at_once_when_cloud_hypervisor_exits() {
            let dir = tempfile::tempdir().unwrap();
            let mut gone = Command::new("true").spawn().unwrap();
            gone.wait().unwrap();
            std::fs::write(dir.path().join("pid"), gone.id().to_string()).unwrap();

            let (out, took) = run_wait(dir.path(), Duration::from_secs(10));

            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{err}");
            assert!(err.contains("exited"), "{err}");
            assert!(
                took < Duration::from_secs(5),
                "did not notice the exit: {took:?}"
            );
        }
    }
}
