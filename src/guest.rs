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

    /// Extra `--net` options for this guest. NetKVM (virtio-win 0.1.302)
    /// stops with Code 43 ("miniport has detected an internal error") on
    /// cloud-hypervisor's virtio-net unless TSO, UFO and checksum
    /// offloads are off, as seen on a real host; Linux keeps them.
    pub fn net_flags(self) -> &'static str {
        match self {
            GuestOs::Linux => "",
            GuestOs::Windows => ",offload_tso=off,offload_ufo=off,offload_csum=off",
        }
    }

    /// cloud-hypervisor flags that load the guest's firmware and size its
    /// vCPUs. The one place these differ by guest OS; every start script
    /// builder uses it.
    pub fn boot_flags(self, config: &Config, cpus: u8, has_devices: bool) -> String {
        match self {
            GuestOs::Linux => format!(
                "--kernel \"{}\" --cpus {}",
                config.fw_bin.display(),
                crate::util::cpus_flag_value(cpus, has_devices)
            ),
            // Cloud Hypervisor's Windows guide: UEFI only (CLOUDHV.fd) and
            // `kvm_hyperv=on` is always required.
            // https://github.com/cloud-hypervisor/cloud-hypervisor/blob/6406c0d107352a56a5a0ec91df8798ca671b79ce/docs/windows.md#L120-L136
            // The same guide: Windows "was tested to support at least
            // 39-bit address space", and hosts with more may need
            // max_phys_bits (cloud-hypervisor defaults to 46). 39 bits is
            // also no wider than common IOMMUs, so it covers VFIO too.
            GuestOs::Windows => format!(
                "--firmware \"{}\" --cpus boot={cpus},max_phys_bits=39,kvm_hyperv=on",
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

    /// Whether `meda restore` sets this guest's wall clock to the host's
    /// with [`crate::guest_clock::step`]. That step is a Linux shell
    /// command, so a Windows guest keeps the clock of its snapshot.
    pub fn clock_step_on_restore(self) -> bool {
        self == GuestOs::Linux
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
            GuestOs::Windows => windows_user_data(public_key, None),
        }
    }

    /// user-data for `meda run --windows-autologon`: Windows auto-login as
    /// `cirun` with a password made for this VM alone. Errors for Linux.
    pub fn autologon_user_data(self, public_key: &str) -> Result<String> {
        if self != GuestOs::Windows {
            return Err(crate::error::Error::Other(
                "--windows-autologon needs a Windows image".to_string(),
            ));
        }
        Ok(Self::windows_autologon_user_data(
            public_key,
            &Self::autologon_password(),
        ))
    }

    /// A fresh auto-login password for one Windows VM: 32 letters and
    /// digits from the OS random source (about 190 bits), always with an
    /// upper-case letter, a lower-case letter and a digit, as Windows'
    /// default password complexity policy requires.
    pub fn autologon_password() -> String {
        use rand::distributions::{Alphanumeric, DistString};
        loop {
            let pw = Alphanumeric.sample_string(&mut rand::rngs::OsRng, 32);
            let has = |f: fn(&char) -> bool| pw.chars().any(|c| f(&c));
            if has(char::is_ascii_uppercase)
                && has(char::is_ascii_lowercase)
                && has(char::is_ascii_digit)
            {
                return pw;
            }
        }
    }

    /// Windows user-data for an interactive runner: the default
    /// Windows user-data plus auto-login as `cirun` with `password`.
    ///
    /// Cloudbase-Init's service applies user-data at first boot, after the
    /// logon screen is up, so the script schedules one reboot (30 s later,
    /// once Cloudbase-Init has recorded user-data as done) for Winlogon to
    /// log `cirun` in. Winlogon's `DefaultPassword` holds the password in
    /// plain text by design (Microsoft's documented auto-logon method). The
    /// password reaches it through files that the script deletes, never
    /// through a command line, so it is not in Cloudbase-Init's command
    /// logs. `password` must be letters and digits only.
    pub fn windows_autologon_user_data(public_key: &str, password: &str) -> String {
        windows_user_data(public_key, Some(password))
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

    /// Whether a booted VM's guest finished its first-boot setup, so a
    /// snapshot of it restores a ready machine. Linux: always (sshd up is
    /// enough). Windows: the image's boot-status task printed
    /// `meda-boot: ready` on the serial console (in the VM dir's ch.log)
    /// once sshd runs, the key is in place and Cloudbase-Init finished.
    pub fn boot_ready(self, vm_dir: &Path) -> bool {
        match self {
            GuestOs::Linux => true,
            // The serial log is raw bytes; search it as bytes.
            GuestOs::Windows => std::fs::read(vm_dir.join("ch.log")).is_ok_and(|log| {
                log.windows(b"meda-boot: ready".len())
                    .any(|w| w == b"meda-boot: ready")
            }),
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

/// runcmd also sets up the CI tools the image carries (as on the image
/// kept on a real host): curl 8.23 first on the machine PATH, ahead of
/// System32's 8.8.0 whose TLS 1.2 handshakes fail from these VMs (HTTP
/// 000); the runner tool cache at C:\hostedtoolcache\windows (as on
/// GitHub's images); Git, PowerShell 7 and zstd on PATH; Defender
/// real-time scanning off in these ephemeral VMs.
///
/// runcmd also deletes Winlogon's AutoLogonCount: the image install can
/// leave it at 0, and then Winlogon ignores AutoAdminLogon, which
/// interactive runners set at provision time (seen on a real host). cmd
/// runs on past a failing line, so a missing value is harmless.
/// The sshd firewall rule ships for the Private profile only, and a meda
/// VM's NIC is on an unidentified (Public) network, so runcmd opens it for
/// every profile (as observed on Windows Server 2025 under
/// cloud-hypervisor).
/// Windows cloud-config for Cloudbase-Init: `cirun` in Administrators with
/// `public_key`, and auto-login with `autologon` as its password if given
/// (see [`GuestOs::windows_autologon_user_data`]).
fn windows_user_data(public_key: &str, autologon: Option<&str>) -> String {
    let (passwd, autologon_files, autologon_cmd) = match autologon {
        None => (String::new(), String::new(), ""),
        Some(pw) => (
            format!("    passwd: {pw}\n"),
            format!(
                r#"  - path: C:\Windows\Temp\meda-autologon.txt
    content: "{pw}"
  - path: C:\Windows\Temp\meda-autologon.ps1
    content: |
      $winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
      $pw = (Get-Content -Raw C:\Windows\Temp\meda-autologon.txt).Trim()
      Set-ItemProperty $winlogon AutoAdminLogon '1'
      Set-ItemProperty $winlogon DefaultUserName 'cirun'
      Set-ItemProperty $winlogon DefaultDomainName '.'
      Set-ItemProperty $winlogon DefaultPassword $pw
      Remove-Item -Force C:\Windows\Temp\meda-autologon.txt, C:\Windows\Temp\meda-autologon.ps1
      shutdown.exe /r /t 30 /c 'meda: apply auto-logon'
"#
            ),
            "  - 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\\Windows\\Temp\\meda-autologon.ps1'\n",
        ),
    };
    format!(
        r#"#cloud-config
users:
  - name: cirun
    groups: Administrators
{passwd}    ssh_authorized_keys:
      - {public_key}
write_files:
  - path: C:\ProgramData\ssh\administrators_authorized_keys
    content: "{public_key}\n"
{autologon_files}runcmd:
  - 'icacls.exe C:\ProgramData\ssh\administrators_authorized_keys /inheritance:r /grant *S-1-5-32-544:F /grant *S-1-5-18:F'
  - 'netsh.exe advfirewall firewall set rule name="OpenSSH SSH Server (sshd)" new profile=any'
  - 'reg.exe delete "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoLogonCount /f'
  - 'powershell.exe -NoProfile -Command "$p=[Environment]::GetEnvironmentVariable(''Path'',''Machine''); [Environment]::SetEnvironmentVariable(''Path'', ''C:\Program Files\curl\bin;'' + $p, ''Machine'')"'
  - 'setx.exe /M AGENT_TOOLSDIRECTORY C:\hostedtoolcache\windows'
  - 'powershell.exe -NoProfile -Command "$p=[Environment]::GetEnvironmentVariable(''Path'',''Machine''); [Environment]::SetEnvironmentVariable(''Path'', $p + '';C:\Program Files\Git\cmd;C:\Program Files\PowerShell\7;C:\Program Files\zstd'', ''Machine'')"'
  - 'powershell.exe -NoProfile -Command "Set-MpPreference -DisableRealtimeMonitoring $true -ErrorAction SilentlyContinue"'
{autologon_cmd}"#
    )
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
                "--firmware \"{}\" --cpus boot=4,max_phys_bits=39,kvm_hyperv=on",
                config.uefi_fw_bin.display()
            )
        );
    }

    #[test]
    fn windows_caps_phys_bits_at_39_with_devices_too() {
        let tmp = TempDir::new().unwrap();
        let config = config_in(&tmp);
        let flags = GuestOs::Windows.boot_flags(&config, 4, true);
        assert!(
            flags.ends_with("--cpus boot=4,max_phys_bits=39,kvm_hyperv=on"),
            "{flags}"
        );
    }

    #[test]
    fn windows_nic_runs_without_offloads_and_linux_keeps_them() {
        assert_eq!(GuestOs::Linux.net_flags(), "");
        let w = GuestOs::Windows.net_flags();
        for off in ["offload_tso=off", "offload_ufo=off", "offload_csum=off"] {
            assert!(w.contains(off), "{off} missing in {w}");
        }
        assert!(w.starts_with(','), "{w} must append to --net tap=..,mac=..");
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

    // The clock step is a Linux shell command run over SSH.
    #[test]
    fn restore_sets_the_clock_of_linux_guests_and_leaves_windows_alone() {
        let tmp = TempDir::new().unwrap();
        // A VM made before the OS was recorded is a Linux guest.
        assert!(GuestOs::of_vm(tmp.path()).clock_step_on_restore());
        GuestOs::Linux.record(tmp.path()).unwrap();
        assert!(GuestOs::of_vm(tmp.path()).clock_step_on_restore());

        GuestOs::Windows.record(tmp.path()).unwrap();
        assert!(
            !GuestOs::of_vm(tmp.path()).clock_step_on_restore(),
            "restore would send the Linux clock step to a Windows guest"
        );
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

    const PW: &str = "Kq3examplePassw0rdOnlyForTests9z";

    #[test]
    fn autologon_user_data_gives_cirun_the_password_and_keeps_the_key() {
        let ud = GuestOs::windows_autologon_user_data(KEY, PW);
        assert!(ud.starts_with("#cloud-config\n"), "{ud}");
        assert!(
            ud.contains(&format!(
                "  - name: cirun\n    groups: Administrators\n    passwd: {PW}\n"
            )),
            "{ud}"
        );
        assert!(ud.contains("administrators_authorized_keys"), "{ud}");
    }

    #[test]
    fn autologon_user_data_sets_winlogon_from_files_it_then_deletes() {
        let ud = GuestOs::windows_autologon_user_data(KEY, PW);
        assert!(
            ud.contains(&format!(
                "  - path: C:\\Windows\\Temp\\meda-autologon.txt\n    content: \"{PW}\"\n"
            )),
            "{ud}"
        );
        for line in [
            "Set-ItemProperty $winlogon AutoAdminLogon '1'",
            "Set-ItemProperty $winlogon DefaultUserName 'cirun'",
            "Set-ItemProperty $winlogon DefaultPassword $pw",
            "Remove-Item -Force C:\\Windows\\Temp\\meda-autologon.txt, C:\\Windows\\Temp\\meda-autologon.ps1",
        ] {
            assert!(ud.contains(line), "{line} missing in {ud}");
        }
        assert!(
            ud.contains("  - 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\\Windows\\Temp\\meda-autologon.ps1'\n"),
            "{ud}"
        );
    }

    #[test]
    fn autologon_passwords_are_long_complex_and_fresh_each_time() {
        let a = GuestOs::autologon_password();
        let b = GuestOs::autologon_password();
        assert_ne!(a, b);
        for pw in [&a, &b] {
            assert_eq!(pw.len(), 32);
            assert!(pw.chars().all(|c| c.is_ascii_alphanumeric()), "{pw}");
            assert!(pw.chars().any(|c| c.is_ascii_uppercase()), "{pw}");
            assert!(pw.chars().any(|c| c.is_ascii_lowercase()), "{pw}");
            assert!(pw.chars().any(|c| c.is_ascii_digit()), "{pw}");
        }
    }

    #[test]
    fn autologon_is_windows_only_and_uses_a_fresh_password() {
        assert!(GuestOs::Linux.autologon_user_data(KEY).is_err());
        let a = GuestOs::Windows.autologon_user_data(KEY).unwrap();
        let b = GuestOs::Windows.autologon_user_data(KEY).unwrap();
        assert!(
            a.contains("Set-ItemProperty $winlogon AutoAdminLogon '1'"),
            "{a}"
        );
        assert_ne!(a, b, "two VMs must not share a password");
    }

    #[test]
    fn autologon_reboots_once_after_cloudbase_init_records_it() {
        let ud = GuestOs::windows_autologon_user_data(KEY, PW);
        // Winlogon reads the values only at the next logon screen; the
        // delay lets Cloudbase-Init mark user-data done first, so the
        // reboot happens once.
        assert!(
            ud.contains("      shutdown.exe /r /t 30 /c 'meda: apply auto-logon'\n"),
            "{ud}"
        );
        assert!(!GuestOs::Windows
            .default_user_data(KEY)
            .contains("shutdown.exe"));
    }

    #[test]
    fn autologon_password_never_appears_in_a_command_line() {
        let ud = GuestOs::windows_autologon_user_data(KEY, PW);
        let runcmd = &ud[ud.find("runcmd:").unwrap()..];
        assert!(!runcmd.contains(PW), "{runcmd}");
    }

    #[test]
    fn windows_user_data_opens_sshd_on_every_network_profile() {
        let line = "  - 'netsh.exe advfirewall firewall set rule name=\"OpenSSH SSH Server (sshd)\" new profile=any'\n";
        for ud in [
            GuestOs::Windows.default_user_data(KEY),
            GuestOs::windows_autologon_user_data(KEY, PW),
        ] {
            let runcmd = &ud[ud.find("runcmd:").unwrap()..];
            assert!(runcmd.contains(line), "{ud}");
        }
    }

    #[test]
    fn windows_user_data_clears_a_leftover_autologon_count() {
        // AutoLogonCount=0 left by the image install makes Winlogon ignore
        // AutoAdminLogon, which interactive runners set at provision time.
        let line = "  - 'reg.exe delete \"HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon\" /v AutoLogonCount /f'\n";
        for ud in [
            GuestOs::Windows.default_user_data(KEY),
            GuestOs::windows_autologon_user_data(KEY, PW),
        ] {
            let runcmd = &ud[ud.find("runcmd:").unwrap()..];
            assert!(runcmd.contains(line), "{ud}");
        }
    }

    #[test]
    fn windows_user_data_sets_up_the_ci_tool_paths() {
        let lines = [
            // curl 8.23 ahead of System32's 8.8.0, whose TLS 1.2 handshakes fail.
            r#"  - 'powershell.exe -NoProfile -Command "$p=[Environment]::GetEnvironmentVariable(''Path'',''Machine''); [Environment]::SetEnvironmentVariable(''Path'', ''C:\Program Files\curl\bin;'' + $p, ''Machine'')"'"#,
            r#"  - 'setx.exe /M AGENT_TOOLSDIRECTORY C:\hostedtoolcache\windows'"#,
            r#"  - 'powershell.exe -NoProfile -Command "$p=[Environment]::GetEnvironmentVariable(''Path'',''Machine''); [Environment]::SetEnvironmentVariable(''Path'', $p + '';C:\Program Files\Git\cmd;C:\Program Files\PowerShell\7;C:\Program Files\zstd'', ''Machine'')"'"#,
            r#"  - 'powershell.exe -NoProfile -Command "Set-MpPreference -DisableRealtimeMonitoring $true -ErrorAction SilentlyContinue"'"#,
        ];
        for ud in [
            GuestOs::Windows.default_user_data(KEY),
            GuestOs::windows_autologon_user_data(KEY, PW),
        ] {
            let runcmd = &ud[ud.find("runcmd:").unwrap()..];
            for line in lines {
                assert!(
                    runcmd.contains(&format!("{line}\n")),
                    "{line} missing in {ud}"
                );
            }
        }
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
    fn windows_is_ready_only_after_its_boot_status_says_so() {
        let tmp = TempDir::new().unwrap();
        assert!(GuestOs::Linux.boot_ready(tmp.path()));
        assert!(!GuestOs::Windows.boot_ready(tmp.path()));

        let log = tmp.path().join("ch.log");
        std::fs::write(
            &log,
            "meda-boot: start\r\nmeda-boot: cloudbase-init=Running sshd=Running\r\n",
        )
        .unwrap();
        assert!(!GuestOs::Windows.boot_ready(tmp.path()));

        std::fs::write(
            &log,
            b"meda-boot: start\r\n\x00\xffmeda-boot: ready after 12s\r\n",
        )
        .unwrap();
        assert!(GuestOs::Windows.boot_ready(tmp.path()));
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
