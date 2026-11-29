//! Guest operating system of an image or VM.
//!
//! The OS is stored as the `os` key of an image manifest's metadata and
//! copied into each VM dir as an `os` file when the VM is created. Anything
//! other than `windows` (including a missing key, and the `ubuntu` value
//! meda has always written) means a Linux guest, so images and VMs made
//! before this field existed behave exactly as they did.

use crate::error::Result;
use std::collections::HashMap;
use std::path::Path;

/// Manifest metadata key and VM dir file name holding the guest OS.
pub const OS_KEY: &str = "os";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum GuestOs {
    #[default]
    Linux,
    Windows,
}

impl GuestOs {
    fn parse(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("windows") {
            GuestOs::Windows
        } else {
            GuestOs::Linux
        }
    }

    /// Guest OS named by an image manifest's metadata.
    pub fn of_metadata(metadata: &HashMap<String, String>) -> Self {
        metadata
            .get(OS_KEY)
            .map_or(GuestOs::Linux, |v| Self::parse(v))
    }

    /// Guest OS recorded in a VM dir by [`GuestOs::record`].
    pub fn of_vm(vm_dir: &Path) -> Self {
        std::fs::read_to_string(vm_dir.join(OS_KEY)).map_or(GuestOs::Linux, |v| Self::parse(&v))
    }

    /// Record this OS in a VM dir.
    pub fn record(self, vm_dir: &Path) -> Result<()> {
        std::fs::write(vm_dir.join(OS_KEY), self.as_str())?;
        Ok(())
    }

    /// Value written to manifest metadata and VM dirs.
    pub fn as_str(self) -> &'static str {
        match self {
            GuestOs::Linux => "linux",
            GuestOs::Windows => "windows",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn metadata(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn image_without_os_key_is_linux() {
        assert_eq!(
            GuestOs::of_metadata(&metadata(&[("pulled_from", "x")])),
            GuestOs::Linux
        );
    }

    #[test]
    fn image_tagged_ubuntu_is_linux() {
        assert_eq!(
            GuestOs::of_metadata(&metadata(&[("os", "ubuntu")])),
            GuestOs::Linux
        );
    }

    #[test]
    fn image_tagged_windows_is_windows_in_any_case() {
        assert_eq!(
            GuestOs::of_metadata(&metadata(&[("os", "Windows")])),
            GuestOs::Windows
        );
    }

    #[test]
    fn vm_dir_without_os_file_is_linux() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(GuestOs::of_vm(tmp.path()), GuestOs::Linux);
    }

    #[test]
    fn recorded_os_is_read_back_from_vm_dir() {
        let tmp = TempDir::new().unwrap();
        GuestOs::Windows.record(tmp.path()).unwrap();
        assert_eq!(GuestOs::of_vm(tmp.path()), GuestOs::Windows);
    }
}
