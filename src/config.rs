use crate::chunking::ChunkingConfig;
use crate::error::{Error, Result};
use std::env;
use std::path::PathBuf;

/// A release binary meda downloads, pinned to an exact version and SHA-256.
pub struct PinnedBinary {
    pub url: &'static str,
    pub sha256: &'static str,
}

pub const FIRMWARE: PinnedBinary = PinnedBinary {
    url: "https://github.com/cloud-hypervisor/rust-hypervisor-firmware/releases/download/0.5.0/hypervisor-fw",
    sha256: "4a0a1e977368f6b15d2198a216bdedf9a350bf5e5ae07e29e695373ec16ad958",
};

/// UEFI firmware (EDK2 built for cloud-hypervisor) that Windows guests
/// boot with. Tag ch-a54f262b09 is the build cloud-hypervisor v51.2's own
/// CI uses (scripts/test-util.sh `OVMF_FW_TAG` at tag v51.2). Upstream
/// publishes no checksum; the sha256 was computed from the release asset.
/// Downloaded only when a Windows VM is created.
pub const UEFI_FIRMWARE: PinnedBinary = PinnedBinary {
    url: "https://github.com/cloud-hypervisor/edk2/releases/download/ch-a54f262b09/CLOUDHV.fd",
    sha256: "0624c06c5d07cb8efe38806890ce7076c41c0902f2fcd5b2376f107033e3222b",
};

pub const CLOUD_HYPERVISOR: PinnedBinary = PinnedBinary {
    url: "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v54.1/cloud-hypervisor-static",
    sha256: "f9ffb9646783233d1f0fb09e77db1fca66499d1041e63bc011b90683c0d49933",
};

pub const CH_REMOTE: PinnedBinary = PinnedBinary {
    url: "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v54.1/ch-remote-static",
    sha256: "06c111b691ee085c0392e6d53f6600131e425e54669546dd0f2c40bdedc8e5ce",
};

#[derive(Clone)]
pub struct Config {
    pub ch_home: PathBuf,
    pub asset_dir: PathBuf,
    pub vm_root: PathBuf,
    pub os_url: String,
    pub oras_url: String,
    pub base_raw: PathBuf,
    pub fw_bin: PathBuf,
    /// UEFI firmware for Windows guests ([`UEFI_FIRMWARE`]).
    pub uefi_fw_bin: PathBuf,
    pub ch_bin: PathBuf,
    pub cr_bin: PathBuf,
    pub oras_bin: PathBuf,
    pub cpus: usize,
    pub mem: String,
    pub disk_size: String,
    pub chunking: ChunkingConfig,
    /// [`crate::guest::WINDOWS_SNAPSHOT_ENV`] is set to `1`.
    pub windows_snapshot: bool,
}

impl Config {
    pub fn new() -> Result<Self> {
        let home = dirs::home_dir().ok_or_else(|| Error::HomeDirNotFound)?;
        let ch_home = home.join(".meda");

        let asset_dir = env::var("MEDA_ASSET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| ch_home.join("assets"));

        let vm_root = env::var("MEDA_VM_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| ch_home.join("vms"));

        let os_url = env::var("MEDA_OS_URL").unwrap_or_else(|_| {
            "https://cloud-images.ubuntu.com/jammy/current/jammy-server-cloudimg-amd64.img"
                .to_string()
        });
        let oras_url = "https://github.com/oras-project/oras/releases/download/v1.2.3/oras_1.2.3_linux_amd64.tar.gz".to_string();

        let base_raw = asset_dir.join("ubuntu-base.raw");
        let fw_bin = asset_dir.join("hypervisor-fw");
        let uefi_fw_bin = asset_dir.join("CLOUDHV.fd");
        let ch_bin = asset_dir.join("cloud-hypervisor");
        let cr_bin = asset_dir.join("ch-remote");
        let oras_bin = asset_dir.join("oras");

        let cpus = env::var("MEDA_CPUS")
            .map(|v| v.parse().unwrap_or(2))
            .unwrap_or(2);

        let mem = env::var("MEDA_MEM").unwrap_or_else(|_| "1024M".to_string());
        let disk_size = env::var("MEDA_DISK_SIZE").unwrap_or_else(|_| "10G".to_string());

        // Initialize chunking configuration with environment variable overrides
        let mut chunking = ChunkingConfig::default();

        // Override ORAS concurrency settings from environment variables
        if let Ok(concurrency) = env::var("MEDA_ORAS_CONCURRENCY") {
            if let Ok(parsed) = concurrency.parse::<u32>() {
                chunking.oras_concurrency = parsed.clamp(1, 50); // Limit between 1-50
            }
        }

        if let Ok(push_concurrency) = env::var("MEDA_ORAS_PUSH_CONCURRENCY") {
            if let Ok(parsed) = push_concurrency.parse::<u32>() {
                chunking.oras_push_concurrency = Some(parsed.clamp(1, 50));
            }
        }

        if let Ok(pull_concurrency) = env::var("MEDA_ORAS_PULL_CONCURRENCY") {
            if let Ok(parsed) = pull_concurrency.parse::<u32>() {
                chunking.oras_pull_concurrency = Some(parsed.clamp(1, 50));
            }
        }

        Ok(Self {
            ch_home,
            asset_dir,
            vm_root,
            os_url,
            oras_url,
            base_raw,
            fw_bin,
            uefi_fw_bin,
            ch_bin,
            cr_bin,
            oras_bin,
            cpus,
            mem,
            disk_size,
            chunking,
            windows_snapshot: env::var(crate::guest::WINDOWS_SNAPSHOT_ENV).as_deref() == Ok("1"),
        })
    }

    pub fn vm_dir(&self, name: &str) -> PathBuf {
        self.vm_root.join(name)
    }

    pub fn ssh_dir(&self) -> PathBuf {
        self.ch_home.join("ssh")
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.ch_home)?;
        std::fs::create_dir_all(&self.asset_dir)?;
        std::fs::create_dir_all(&self.vm_root)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    #[test]
    #[serial]
    fn test_config_new_with_defaults() {
        // Save existing env vars
        let saved_asset_dir = env::var("MEDA_ASSET_DIR").ok();
        let saved_vm_dir = env::var("MEDA_VM_DIR").ok();
        let saved_cpus = env::var("MEDA_CPUS").ok();
        let saved_mem = env::var("MEDA_MEM").ok();
        let saved_disk_size = env::var("MEDA_DISK_SIZE").ok();
        let saved_os_url = env::var("MEDA_OS_URL").ok();

        // Remove all env vars to test defaults
        env::remove_var("MEDA_ASSET_DIR");
        env::remove_var("MEDA_VM_DIR");
        env::remove_var("MEDA_CPUS");
        env::remove_var("MEDA_MEM");
        env::remove_var("MEDA_DISK_SIZE");
        env::remove_var("MEDA_OS_URL");

        let config = Config::new().unwrap();

        assert!(config.ch_home.ends_with(".meda"));
        assert!(config.asset_dir.ends_with("assets"));
        assert!(config.vm_root.ends_with("vms"));
        assert_eq!(config.cpus, 2);
        assert_eq!(config.mem, "1024M");
        assert_eq!(config.disk_size, "10G");
        assert_eq!(
            config.os_url,
            "https://cloud-images.ubuntu.com/jammy/current/jammy-server-cloudimg-amd64.img"
        );

        // Restore env vars
        if let Some(val) = saved_asset_dir {
            env::set_var("MEDA_ASSET_DIR", val);
        }
        if let Some(val) = saved_vm_dir {
            env::set_var("MEDA_VM_DIR", val);
        }
        if let Some(val) = saved_cpus {
            env::set_var("MEDA_CPUS", val);
        }
        if let Some(val) = saved_mem {
            env::set_var("MEDA_MEM", val);
        }
        if let Some(val) = saved_disk_size {
            env::set_var("MEDA_DISK_SIZE", val);
        }
        if let Some(val) = saved_os_url {
            env::set_var("MEDA_OS_URL", val);
        }
    }

    #[test]
    #[serial]
    fn test_config_new_with_env_vars() {
        let temp_dir = TempDir::new().unwrap();
        let asset_dir = temp_dir.path().join("custom_assets");
        let vm_dir = temp_dir.path().join("custom_vms");

        env::set_var("MEDA_ASSET_DIR", asset_dir.to_str().unwrap());
        env::set_var("MEDA_VM_DIR", vm_dir.to_str().unwrap());
        env::set_var("MEDA_CPUS", "4");
        env::set_var("MEDA_MEM", "2048M");
        env::set_var("MEDA_DISK_SIZE", "20G");

        let config = Config::new().unwrap();

        assert_eq!(config.asset_dir, asset_dir);
        assert_eq!(config.vm_root, vm_dir);
        assert_eq!(config.cpus, 4);
        assert_eq!(config.mem, "2048M");
        assert_eq!(config.disk_size, "20G");

        env::remove_var("MEDA_ASSET_DIR");
        env::remove_var("MEDA_VM_DIR");
        env::remove_var("MEDA_CPUS");
        env::remove_var("MEDA_MEM");
        env::remove_var("MEDA_DISK_SIZE");
        env::remove_var("MEDA_OS_URL");
    }

    #[test]
    #[serial]
    fn test_config_os_url_from_env() {
        let custom_url = "https://cloud-images.ubuntu.com/minimal/releases/noble/release/ubuntu-24.04-minimal-cloudimg-amd64.img";
        env::set_var("MEDA_OS_URL", custom_url);

        let config = Config::new().unwrap();
        assert_eq!(config.os_url, custom_url);

        env::remove_var("MEDA_OS_URL");
    }

    #[test]
    #[serial]
    fn test_vm_dir() {
        env::remove_var("MEDA_VM_DIR");
        let config = Config::new().unwrap();
        let vm_dir = config.vm_dir("test-vm");
        assert!(vm_dir.ends_with("vms/test-vm"));
    }

    #[test]
    #[serial]
    fn test_ensure_dirs() {
        let temp_dir = TempDir::new().unwrap();
        let asset_dir = temp_dir.path().join("assets");
        let vm_dir = temp_dir.path().join("vms");

        env::set_var("MEDA_ASSET_DIR", asset_dir.to_str().unwrap());
        env::set_var("MEDA_VM_DIR", vm_dir.to_str().unwrap());

        let config = Config::new().unwrap();
        config.ensure_dirs().unwrap();

        assert!(config.ch_home.exists());
        assert!(config.asset_dir.exists());
        assert!(config.vm_root.exists());

        env::remove_var("MEDA_ASSET_DIR");
        env::remove_var("MEDA_VM_DIR");
    }

    #[test]
    #[serial]
    fn test_oras_concurrency_env_vars() {
        // Test ORAS concurrency environment variables
        env::set_var("MEDA_ORAS_CONCURRENCY", "15");
        env::set_var("MEDA_ORAS_PUSH_CONCURRENCY", "20");
        env::set_var("MEDA_ORAS_PULL_CONCURRENCY", "25");

        let config = Config::new().unwrap();

        assert_eq!(config.chunking.oras_concurrency, 15);
        assert_eq!(config.chunking.get_push_concurrency(), 20);
        assert_eq!(config.chunking.get_pull_concurrency(), 25);

        // Clean up
        env::remove_var("MEDA_ORAS_CONCURRENCY");
        env::remove_var("MEDA_ORAS_PUSH_CONCURRENCY");
        env::remove_var("MEDA_ORAS_PULL_CONCURRENCY");
    }

    #[test]
    #[serial]
    fn test_oras_concurrency_bounds() {
        // Test that concurrency values are bounded
        env::set_var("MEDA_ORAS_CONCURRENCY", "100"); // Should be clamped to 50
        env::set_var("MEDA_ORAS_PUSH_CONCURRENCY", "0"); // Should be clamped to 1

        let config = Config::new().unwrap();

        assert_eq!(config.chunking.oras_concurrency, 50); // Max bound
        assert_eq!(config.chunking.get_push_concurrency(), 1); // Min bound

        // Clean up
        env::remove_var("MEDA_ORAS_CONCURRENCY");
        env::remove_var("MEDA_ORAS_PUSH_CONCURRENCY");
    }
}
