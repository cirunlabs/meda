//! Guest operating system of an image or VM.
//!
//! The OS is stored as the `os` key of an image manifest's metadata and
//! copied into each VM dir as an `os` file when the VM is created. Anything
//! other than `windows` (including a missing key, and the `ubuntu` value
//! meda has always written) means a Linux guest, so images and VMs made
//! before this field existed behave exactly as they did.

use crate::config::Config;
use crate::error::Result;
use std::collections::HashMap;
use std::path::Path;

/// Set to `1` to let Windows guests be snapshotted and take `meda run`'s
/// template fast path. Off by default: snapshot/restore of Windows guests
/// has not been tested on real hardware yet.
pub const WINDOWS_SNAPSHOT_ENV: &str = "MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT";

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

    /// cloud-hypervisor flags that load the guest's firmware and size its
    /// vCPUs. The one place these differ by guest OS; every start script
    /// builder uses it.
    pub fn boot_flags(self, config: &Config, cpus: u8, has_devices: bool) -> String {
        let cpus = crate::util::cpus_flag_value(cpus, has_devices);
        match self {
            GuestOs::Linux => format!("--kernel \"{}\" --cpus {cpus}", config.fw_bin.display()),
            // Cloud Hypervisor's Windows guide: UEFI only (CLOUDHV.fd) and
            // `kvm_hyperv=on` is always required.
            // https://github.com/cloud-hypervisor/cloud-hypervisor/blob/6406c0d107352a56a5a0ec91df8798ca671b79ce/docs/windows.md#L120-L136
            GuestOs::Windows => format!(
                "--firmware \"{}\" --cpus {cpus},kvm_hyperv=on",
                config.uefi_fw_bin.display()
            ),
        }
    }

    /// Download the firmware this guest OS needs beyond what bootstrap
    /// installs for every VM.
    pub async fn ensure_firmware(self, config: &Config) -> Result<()> {
        if self == GuestOs::Windows {
            let pin = &crate::config::UEFI_FIRMWARE;
            crate::util::ensure_pinned_binary(pin.url, pin.sha256, &config.uefi_fw_bin).await?;
        }
        Ok(())
    }

    /// Why this guest may not be snapshotted, or None when it may.
    pub fn snapshot_blocker(self, config: &Config) -> Option<String> {
        if self == GuestOs::Windows && !config.windows_snapshot {
            return Some(format!(
                "snapshot/restore of Windows guests is untested; set {WINDOWS_SNAPSHOT_ENV}=1 to try it"
            ));
        }
        None
    }

    /// user-data meda puts on the `cidata` seed ISO when the caller gives
    /// none: user `cirun`, administrator, logging in with `public_key`.
    pub fn default_user_data(self, public_key: &str) -> String {
        match self {
            GuestOs::Linux => format!(
                r#"#cloud-config
users:
  - name: cirun
    sudo: ALL=(ALL) NOPASSWD:ALL
    passwd: $6$ep7LxhhmhQHf.TiY$qPJVJQCnPMnyFdmD0ymP7CH2dos0awET8JlSzDqoiK6AOQwDpx8fCLJ1C5c7nvkVJbIpQCOalC8l2BGkRzogM.
    lock_passwd: false
    inactive: false
    groups: sudo
    shell: /bin/bash
    ssh_authorized_keys:
      - {public_key}
ssh_pwauth: true
"#
            ),
            // Read by Cloudbase-Init's cloud-config plugin, which supports
            // write_files, set_hostname, ntp, groups, users and runcmd:
            // https://github.com/cloudbase/cloudbase-init/blob/734e2df01ea2195ba3dc886b5fd256e3e7ee3c66/cloudbaseinit/plugins/common/userdataplugins/cloudconfigplugins/factory.py#L22-L41
            // `users` creates cirun with a random password and puts the key
            // in its profile's .ssh/authorized_keys (users.py#L34-L175).
            // OpenSSH for Windows ignores that file for members of
            // Administrators and reads administrators_authorized_keys,
            // which must be accessible only to SYSTEM and Administrators:
            // https://learn.microsoft.com/en-us/windows-server/administration/openssh/openssh_keymanagement
            // runcmd runs under cmd.exe. SIDs instead of group names keep
            // the ACL right on localized Windows.
            GuestOs::Windows => format!(
                r#"#cloud-config
users:
  - name: cirun
    groups: Administrators
    ssh_authorized_keys:
      - {public_key}
write_files:
  - path: C:\ProgramData\ssh\administrators_authorized_keys
    content: "{public_key}\n"
runcmd:
  - 'icacls.exe C:\ProgramData\ssh\administrators_authorized_keys /inheritance:r /grant *S-1-5-32-544:F /grant *S-1-5-18:F'
"#
            ),
        }
    }

    /// network-config for the guest NIC with MAC `mac`: static
    /// `<subnet>.2/24` behind gateway `<subnet>.1`.
    pub fn network_config(self, mac: &str, subnet: &str) -> String {
        match self {
            GuestOs::Linux => crate::network::guest_network_config(mac, subnet),
            // Cloudbase-Init's NoCloud netplan v2 parser reads
            // match.macaddress (required to find the adapter), addresses
            // (CIDR), gateway4 and nameservers; the adapter is renamed to
            // the YAML key unless set-name is given:
            // https://github.com/cloudbase/cloudbase-init/blob/734e2df01ea2195ba3dc886b5fd256e3e7ee3c66/cloudbaseinit/metadata/services/nocloudservice.py#L285-L527
            GuestOs::Windows => format!(
                r#"version: 2
ethernets:
  Ethernet:
    match:
      macaddress: {mac}
    addresses: [{subnet}.2/24]
    gateway4: {subnet}.1
    nameservers:
      addresses: [8.8.8.8, 1.1.1.1]
"#
            ),
        }
    }

    /// How long `meda run` waits for a freshly booted template's sshd.
    /// The Windows figure covers specialize, Cloudbase-Init and its
    /// possible hostname reboot; it is an estimate until measured.
    pub fn ssh_ready_timeout(self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            GuestOs::Linux => 120,
            GuestOs::Windows => 900,
        })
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

    fn config_in(tmp: &TempDir) -> Config {
        let mut config = Config::new().unwrap();
        config.asset_dir = tmp.path().join("assets");
        config.fw_bin = config.asset_dir.join("hypervisor-fw");
        config.uefi_fw_bin = config.asset_dir.join("CLOUDHV.fd");
        config
    }

    #[test]
    fn linux_boots_hypervisor_fw_as_kernel() {
        let tmp = TempDir::new().unwrap();
        let config = config_in(&tmp);
        let flags = GuestOs::Linux.boot_flags(&config, 2, false);
        assert_eq!(
            flags,
            format!("--kernel \"{}\" --cpus boot=2", config.fw_bin.display())
        );
    }

    #[test]
    fn windows_boots_uefi_firmware_with_hyperv_enlightenments() {
        let tmp = TempDir::new().unwrap();
        let config = config_in(&tmp);
        let flags = GuestOs::Windows.boot_flags(&config, 4, false);
        assert_eq!(
            flags,
            format!(
                "--firmware \"{}\" --cpus boot=4,kvm_hyperv=on",
                config.uefi_fw_bin.display()
            )
        );
    }

    #[test]
    fn windows_with_devices_keeps_the_phys_bits_cap() {
        let tmp = TempDir::new().unwrap();
        let config = config_in(&tmp);
        let flags = GuestOs::Windows.boot_flags(&config, 4, true);
        assert!(flags.contains("--cpus boot=4,max_phys_bits="), "{flags}");
        assert!(flags.ends_with(",kvm_hyperv=on"), "{flags}");
    }

    #[tokio::test]
    async fn linux_guest_does_not_fetch_uefi_firmware() {
        let tmp = TempDir::new().unwrap();
        let config = config_in(&tmp);
        GuestOs::Linux.ensure_firmware(&config).await.unwrap();
        assert!(!config.uefi_fw_bin.exists());
    }

    #[test]
    fn windows_snapshots_are_blocked_unless_opted_in() {
        let tmp = TempDir::new().unwrap();
        let mut config = config_in(&tmp);
        config.windows_snapshot = false;
        let reason = GuestOs::Windows.snapshot_blocker(&config).unwrap();
        assert!(reason.contains(WINDOWS_SNAPSHOT_ENV), "{reason}");
        assert_eq!(GuestOs::Linux.snapshot_blocker(&config), None);

        config.windows_snapshot = true;
        assert_eq!(GuestOs::Windows.snapshot_blocker(&config), None);
    }

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAexample cirun@example.com";

    #[test]
    fn linux_user_data_is_cloud_init_with_the_key_for_cirun() {
        let ud = GuestOs::Linux.default_user_data(KEY);
        assert!(
            ud.starts_with("#cloud-config\nusers:\n  - name: cirun\n"),
            "{ud}"
        );
        assert!(ud.contains("    shell: /bin/bash\n"), "{ud}");
        assert!(
            ud.contains(&format!("    ssh_authorized_keys:\n      - {KEY}\n")),
            "{ud}"
        );
    }

    #[test]
    fn windows_user_data_makes_cirun_an_administrator_with_the_key() {
        let ud = GuestOs::Windows.default_user_data(KEY);
        assert!(ud.starts_with("#cloud-config\n"), "{ud}");
        assert!(
            ud.contains("  - name: cirun\n    groups: Administrators\n"),
            "{ud}"
        );
        // No Linux-only fields: Cloudbase-Init would read passwd as a
        // plain-text password and the shell does not exist.
        assert!(!ud.contains("passwd:"), "{ud}");
        assert!(!ud.contains("/bin/bash"), "{ud}");
    }

    #[test]
    fn windows_user_data_writes_the_key_where_sshd_reads_it_for_admins() {
        let ud = GuestOs::Windows.default_user_data(KEY);
        assert!(
            ud.contains("  - path: C:\\ProgramData\\ssh\\administrators_authorized_keys\n"),
            "{ud}"
        );
        assert!(ud.contains(&format!("    content: \"{KEY}\\n\"\n")), "{ud}");
        // sshd ignores the file unless only SYSTEM and Administrators
        // can access it.
        assert!(ud.contains("/inheritance:r"), "{ud}");
        assert!(ud.contains("*S-1-5-32-544:F"), "{ud}");
        assert!(ud.contains("*S-1-5-18:F"), "{ud}");
    }

    #[test]
    fn linux_network_config_is_meda_netplan() {
        assert_eq!(
            GuestOs::Linux.network_config("52:54:00:aa:bb:cc", "192.168.7"),
            crate::network::guest_network_config("52:54:00:aa:bb:cc", "192.168.7")
        );
    }

    #[test]
    fn windows_network_config_sets_static_ip_by_mac_without_linux_keys() {
        let nc = GuestOs::Windows.network_config("52:54:00:aa:bb:cc", "192.168.7");
        assert!(nc.starts_with("version: 2\nethernets:\n"), "{nc}");
        assert!(nc.contains("      macaddress: 52:54:00:aa:bb:cc\n"), "{nc}");
        assert!(nc.contains("    addresses: [192.168.7.2/24]\n"), "{nc}");
        assert!(nc.contains("    gateway4: 192.168.7.1\n"), "{nc}");
        assert!(nc.contains("      addresses: [8.8.8.8, 1.1.1.1]\n"), "{nc}");
        for linux_only in ["ens4", "accept-ra", "link-local"] {
            assert!(!nc.contains(linux_only), "{linux_only} in {nc}");
        }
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
