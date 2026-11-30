use crate::config::Config;
use crate::error::{Error, Result};
use crate::util::{run_command, run_command_quietly, run_command_with_output};
use log::{debug, info, warn};
use rand::Rng;
use std::collections::HashSet;
use std::fs;

pub fn generate_random_mac() -> String {
    let mut rng = rand::thread_rng();
    format!(
        "52:54:{:02x}:{:02x}:{:02x}:{:02x}",
        rng.gen::<u8>(),
        rng.gen::<u8>(),
        rng.gen::<u8>(),
        rng.gen::<u8>()
    )
}

pub fn generate_random_octet() -> u8 {
    let mut rng = rand::thread_rng();
    16 + rng.gen::<u8>() % 200
}

/// Parse the kernel routing table for `192.168.X.0/24` connected routes and
/// return the set of third-octet values already claimed by the kernel.
///
/// Used as a second source of truth alongside on-disk VM dirs when choosing a
/// subnet for a new VM. A previous `cleanup_networking` that failed to run
/// `ip link del` leaves a stale tap device plus its connected route in the
/// kernel even though the VM dir is gone; reusing that subnet would silently
/// route new traffic via the stale (linkdown) tap.
///
/// Returns an empty set if `ip` is unavailable (macOS dev machines) — the
/// on-disk scan is still consulted by `generate_unique_subnet`.
fn kernel_subnet_octets_in_use() -> HashSet<u8> {
    let mut used = HashSet::new();
    let Ok(output) = run_command_with_output("ip", &["-o", "route", "show"]) else {
        return used;
    };
    if !output.status.success() {
        return used;
    }
    let out = String::from_utf8_lossy(&output.stdout);
    for line in out.lines() {
        // Destination is the first whitespace-separated field, e.g.
        // "192.168.26.0/24 dev tap-66c39bfa proto kernel scope link ..."
        let Some(dest) = line.split_whitespace().next() else {
            continue;
        };
        if let Some(octet) = parse_192_168_slash_24_octet(dest) {
            used.insert(octet);
        }
    }
    used
}

/// Parse a CIDR string of the form "192.168.X.0/24" and return X, or None.
fn parse_192_168_slash_24_octet(dest: &str) -> Option<u8> {
    let net = dest.strip_suffix("/24")?;
    let rest = net.strip_prefix("192.168.")?;
    let third = rest.strip_suffix(".0")?;
    third.parse::<u8>().ok()
}

pub async fn generate_unique_subnet(config: &Config) -> Result<String> {
    // Start with subnets the kernel still has a connected route for. This
    // catches leaks from earlier delete attempts that failed to remove a tap
    // device — the VM dir is gone but the route survives, and picking that
    // subnet would break the new VM's networking.
    let mut used_subnets: HashSet<u8> = kernel_subnet_octets_in_use();

    // Union with subnets claimed by existing VM dirs on disk.
    if let Ok(entries) = fs::read_dir(&config.vm_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let subnet_file = path.join("subnet");
                if subnet_file.exists() {
                    if let Ok(subnet) = fs::read_to_string(subnet_file) {
                        let subnet = subnet.trim();
                        if let Some(octet_str) = subnet.strip_prefix("192.168.") {
                            if let Ok(octet) = octet_str.parse::<u8>() {
                                used_subnets.insert(octet);
                            }
                        }
                    }
                }
            }
        }
    }

    let mut attempts = 0;
    let max_attempts = 200;

    while attempts < max_attempts {
        let octet = generate_random_octet();
        if !used_subnets.contains(&octet) {
            return Ok(format!("192.168.{}", octet));
        }
        attempts += 1;
    }

    Err(Error::Other(
        "Could not generate a unique subnet after multiple attempts".to_string(),
    ))
}

pub async fn generate_unique_tap_name(_config: &Config, vm_name: &str) -> Result<String> {
    // Get all currently active TAP devices on the system (authoritative source)
    let mut used_tap_names = std::collections::HashSet::new();

    if let Ok(output) = run_command_with_output("ip", &["link", "show"]) {
        if output.status.success() {
            let output_str = String::from_utf8_lossy(&output.stdout);
            for line in output_str.lines() {
                if line.contains("tap-") {
                    if let Some(tap_start) = line.find("tap-") {
                        let tap_part = &line[tap_start..];
                        if let Some(colon_pos) = tap_part.find(':') {
                            let tap_name = tap_part[..colon_pos].to_string();
                            used_tap_names.insert(tap_name);
                        }
                    }
                }
            }
        }
    }

    // Use a deterministic approach: hash of VM name + timestamp for uniqueness
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    vm_name.hash(&mut hasher);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .hash(&mut hasher);

    let hash = hasher.finish();

    // Create TAP name with strict length limit (Linux max is 15 chars)
    // Format: tap-XXXXXXXX (4 + 8 = 12 chars, well under limit)
    let candidate = format!("tap-{:08x}", (hash % 0xFFFFFFFF) as u32);

    // Double-check it's not in use (extremely unlikely with hash)
    if !used_tap_names.contains(&candidate) {
        return Ok(candidate);
    }

    // Fallback: increment hash until we find unused name
    for i in 1..=1000 {
        let fallback = format!("tap-{:07x}{:x}", (hash % 0xFFFFFFF) as u32, i % 16);
        if !used_tap_names.contains(&fallback) {
            return Ok(fallback);
        }
    }

    Err(Error::Other(
        "Could not generate a unique TAP device name after extensive attempts".to_string(),
    ))
}

/// TAP devices in `ip link show` output that no VM in `vm_taps` references
/// and that no process holds open. The kernel reports a TAP with an attached
/// process as LOWER_UP; such a tap belongs to a running VM, possibly one from
/// another meda instance (different HOME / MEDA_VM_DIR) that this vm_root
/// can't see, so it is never an orphan.
fn orphaned_taps(ip_link: &str, vm_taps: &HashSet<String>) -> Vec<String> {
    let mut system_taps = HashSet::new();
    for line in ip_link.lines() {
        if line.contains("tap-") {
            if let Some(tap_start) = line.find("tap-") {
                let tap_part = &line[tap_start..];
                if let Some(colon_pos) = tap_part.find(':') {
                    let in_use = link_flags(tap_part).any(|f| f == "LOWER_UP");
                    if !in_use {
                        system_taps.insert(tap_part[..colon_pos].to_string());
                    }
                }
            }
        }
    }
    system_taps
        .into_iter()
        .filter(|tap| !vm_taps.contains(tap))
        .collect()
}

/// The `<FLAG,FLAG,...>` list on an `ip link show` line.
fn link_flags(line: &str) -> impl Iterator<Item = &str> {
    let flags = line
        .split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or("", |(flags, _)| flags);
    flags.split(',').filter(|f| !f.is_empty())
}

/// Orphaned TAP devices on this host, without touching them. See
/// [`orphaned_taps`] for what counts as an orphan.
pub fn find_orphaned_tap_devices(config: &Config) -> Vec<String> {
    // Get `ip link show` output for every device on the system
    let ip_link = match run_command_with_output("ip", &["link", "show"]) {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => String::new(),
    };

    // Get all TAP devices referenced by VMs
    let mut vm_taps = HashSet::new();
    if let Ok(entries) = fs::read_dir(&config.vm_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let tapdev_file = path.join("tapdev");
                if let Ok(tap_name) = fs::read_to_string(tapdev_file) {
                    vm_taps.insert(tap_name.trim().to_string());
                }
            }
        }
    }

    orphaned_taps(&ip_link, &vm_taps)
}

/// Clean up orphaned TAP devices (TAP devices with no corresponding VM)
pub async fn cleanup_orphaned_tap_devices(config: &Config) -> Result<Vec<String>> {
    let mut cleaned_up = Vec::new();

    // Flush the connected route first so a half-failed `ip link del` cannot
    // leave the `192.168.X.0/24` route hanging; then verify the tap is gone.
    for tap_name in find_orphaned_tap_devices(config) {
        let _ = run_command_quietly("sudo", &["ip", "route", "flush", "dev", &tap_name]);
        if delete_tap_device_verified(&tap_name).is_ok() {
            cleaned_up.push(tap_name);
        }
    }

    Ok(cleaned_up)
}

pub async fn setup_networking(
    _config: &Config,
    name: &str,
    tap_name: &str,
    subnet: &str,
) -> Result<()> {
    debug!("Setting up networking for VM {}", name);

    // Fold every sudo'd network-plumbing call into a single bash
    // invocation. Each individual `sudo` spawn costs 20-50ms on this
    // host — doing 10 of them sequentially dominated the ~600ms
    // per-VM create latency. One `sudo bash -c '…'` cuts that to a
    // single sudo round-trip plus cheap in-shell forks.
    //
    // Idempotent by construction: tap creation checks /sys (world-
    // readable, no sudo cost) and bails early if the tap already
    // has the right config; iptables calls use `-C … || -A …` so
    // an already-present rule short-circuits the add.
    let script = format!(
        r#"set -e

# 1) Tap device. Creating a tap that already exists errors out
#    with EEXIST; skip if /sys already knows about it.
if [ ! -e /sys/class/net/{tap_name} ]; then
  ip tuntap add {tap_name} mode tap
  ip addr add {subnet}.1/24 dev {tap_name}
  ip link set {tap_name} up
fi

# 2) IPv4 forwarding — set-and-forget; no-op after first run.
sysctl -qw net.ipv4.ip_forward=1

# 3) NAT MASQUERADE for the tap's subnet. Idempotent via -C gate.
iptables -w -t nat -C POSTROUTING -s {subnet}.0/24 -j MASQUERADE 2>/dev/null \
  || iptables -w -t nat -A POSTROUTING -s {subnet}.0/24 -j MASQUERADE

# 4) FORWARD accept-rules for packets into/out-of the tap.
iptables -w -C FORWARD -i {tap_name} -j ACCEPT 2>/dev/null \
  || iptables -w -A FORWARD -i {tap_name} -j ACCEPT

iptables -w -C FORWARD -o {tap_name} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT 2>/dev/null \
  || iptables -w -A FORWARD -o {tap_name} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
"#,
        tap_name = tap_name,
        subnet = subnet,
    );

    run_command("sudo", &["bash", "-c", &script])?;
    Ok(())
}

/// cloud-init network-config (netplan v2) for a guest NIC with a static
/// IPv4 address on the VM's tap subnet.
///
/// Guest networking is IPv4-only: the tap never sends router
/// advertisements. With IPv6 RA and link-local addressing left on,
/// systemd-networkd-wait-online held boot for ~13 s waiting for IPv6
/// configuration, and sshd starts only after it.
pub fn guest_network_config(mac: &str, subnet: &str) -> String {
    format!(
        r#"version: 2
ethernets:
  ens4:
    match:
       macaddress: "{mac}"
    addresses: [{subnet}.2/24]
    gateway4: {subnet}.1
    set-name: ens4
    accept-ra: false
    link-local: []
    nameservers:
      addresses: [8.8.8.8, 1.1.1.1]
"#
    )
}

/// The three nat-table rules behind one `host_port -> target:guest_port`
/// forward, without the `-A`/`-D` verb so adding and removing share them:
/// - PREROUTING DNAT for connections arriving from other machines;
/// - OUTPUT DNAT for connections made on the host itself (to 127.0.0.1 or
///   any other local address), which never pass through PREROUTING;
/// - POSTROUTING MASQUERADE so such packets leave with the outgoing
///   interface's address instead of 127.0.0.1, which the VM cannot answer.
fn port_forward_rules(target: &str, host_port: u16, guest_port: u16) -> [String; 3] {
    [
        format!("PREROUTING -p tcp --dport {host_port} -j DNAT --to-destination {target}:{guest_port}"),
        format!("OUTPUT -p tcp -m addrtype --dst-type LOCAL --dport {host_port} -j DNAT --to-destination {target}:{guest_port}"),
        format!("POSTROUTING -p tcp -s 127.0.0.0/8 -d {target} --dport {guest_port} -j MASQUERADE"),
    ]
}

/// Forward `host_port` on every host address (including localhost) to
/// `guest_port` on the VM, via the VM's host-routable IP (the netns side of
/// its veth for netns VMs, the tap subnet's `.2` for legacy VMs).
pub async fn port_forward(
    config: &Config,
    name: &str,
    host_port: u16,
    guest_port: u16,
) -> Result<()> {
    let vm_dir = config.vm_dir(name);

    if !vm_dir.exists() {
        return Err(Error::VmNotFound(name.to_string()));
    }
    if !vm_dir.join("subnet").exists() {
        return Err(Error::NetworkConfigMissing(name.to_string()));
    }

    let target = crate::vm::get_routable_ip(config, name)?;
    let rules = port_forward_rules(&target, host_port, guest_port);
    // Packets from 127.0.0.1 may only be routed out of a non-loopback
    // interface when route_localnet is on for that interface, so enable
    // it just on the interface that leads to this VM.
    let script = format!(
        r#"set -e
dev=$(ip -o route get {target} | sed -n 's/.* dev \([^ ]*\).*/\1/p')
sysctl -qw "net.ipv4.conf.$dev.route_localnet=1"
for rule in "{r0}" "{r1}" "{r2}"; do
  iptables -w -t nat -C $rule 2>/dev/null || iptables -w -t nat -A $rule
done
"#,
        r0 = rules[0],
        r1 = rules[1],
        r2 = rules[2],
    );
    run_command("sudo", &["bash", "-c", &script])?;

    // Record the forward so `meda delete` can remove its rules.
    let ports_file = vm_dir.join("ports");
    let entry = format!("{}->{}", host_port, guest_port);
    let existing = fs::read_to_string(&ports_file).unwrap_or_default();
    if !existing.lines().any(|l| l == entry) {
        let mut body = existing;
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&entry);
        body.push('\n');
        fs::write(&ports_file, body)?;
    }

    info!(
        "Port forwarding set up: *:{} -> {}:{}",
        host_port, target, guest_port
    );

    Ok(())
}

/// Remove the nat rules of every forward recorded in `<vmdir>/ports`.
/// Best-effort: a rule that is already gone is not an error.
fn remove_port_forwards(config: &Config, name: &str) {
    let vm_dir = config.vm_dir(name);
    let Ok(body) = fs::read_to_string(vm_dir.join("ports")) else {
        return;
    };
    let Ok(target) = crate::vm::get_routable_ip(config, name) else {
        return;
    };
    for line in body.lines() {
        let Some((host, guest)) = line.split_once("->") else {
            continue;
        };
        let (Ok(host), Ok(guest)) = (host.trim().parse(), guest.trim().parse()) else {
            continue;
        };
        for rule in port_forward_rules(&target, host, guest) {
            let mut args = vec!["iptables", "-w", "-t", "nat", "-D"];
            args.extend(rule.split_whitespace());
            let _ = run_command_quietly("sudo", &args);
        }
    }
}

/// Delete a tap device and verify it is gone from the kernel.
///
/// Treats "already absent" as success regardless of how `ip link del` exited,
/// and retries once after a brief pause to tolerate a race where qemu has not
/// yet released its tun fd.
fn delete_tap_device_verified(tap_name: &str) -> Result<()> {
    if run_command_quietly("sudo", &["ip", "link", "del", tap_name]).is_ok() {
        return Ok(());
    }
    if !tap_exists(tap_name) {
        return Ok(());
    }

    std::thread::sleep(std::time::Duration::from_millis(500));

    if run_command_quietly("sudo", &["ip", "link", "del", tap_name]).is_ok() {
        return Ok(());
    }
    if !tap_exists(tap_name) {
        return Ok(());
    }

    warn!(
        "cleanup_networking: tap device {} still present after delete attempts",
        tap_name
    );
    Err(Error::Other(format!(
        "failed to delete tap device {tap_name}: still present after retry"
    )))
}

/// Report whether a tap device is currently known to the kernel.
fn tap_exists(tap_name: &str) -> bool {
    match run_command_with_output("ip", &["link", "show", tap_name]) {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

pub async fn cleanup_networking(config: &Config, name: &str) -> Result<()> {
    let vm_dir = config.vm_dir(name);

    remove_port_forwards(config, name);

    // Clean up iptables FORWARD rules for this VM's TAP device
    if let Ok(tap_name) = fs::read_to_string(vm_dir.join("tapdev")) {
        let tap_name = tap_name.trim();

        // Remove FORWARD rules referencing this TAP device (inbound and outbound).
        // Best-effort: the rule may have already been reaped by an earlier pass
        // (e.g. the per-VM netns went down and took its iptables chains with
        // it). Use the _quietly variant so the harmless "Bad rule" stderr
        // doesn't spam meda-stderr.log on every delete — when 50 VMs tear
        // down at once the noise drowns out real errors.
        let _ = run_command_quietly(
            "sudo",
            &[
                "iptables", "-w", "-D", "FORWARD", "-i", tap_name, "-j", "ACCEPT",
            ],
        );
        let _ = run_command_quietly(
            "sudo",
            &[
                "iptables",
                "-w",
                "-D",
                "FORWARD",
                "-o",
                tap_name,
                "-m",
                "conntrack",
                "--ctstate",
                "RELATED,ESTABLISHED",
                "-j",
                "ACCEPT",
            ],
        );

        // Flush connected routes pointing at this tap before deleting the
        // device. `ip link del` normally auto-removes them, but being explicit
        // means a half-successful delete cannot leave a stale route behind.
        let _ = run_command_quietly("sudo", &["ip", "route", "flush", "dev", tap_name]);

        // Delete the tap device and verify it is actually gone. Previously
        // this call was `let _ = run_command(...)`, which silently swallowed
        // failures and let `vm::delete` continue on to `remove_dir_all(vm_dir)`
        // — orphaning the tap + its connected route in the kernel. The next
        // VM that generated the same subnet (disk-only check) would then
        // route via the stale linkdown tap and fail with "No route to host".
        delete_tap_device_verified(tap_name)?;
    }

    // Clean up iptables MASQUERADE rule if this is the last VM using this subnet
    if let Ok(subnet) = fs::read_to_string(vm_dir.join("subnet")) {
        let subnet = subnet.trim();

        // Check if any other VM is using this subnet
        let mut found = false;
        for entry in fs::read_dir(&config.vm_root)? {
            let entry = entry?;
            let path = entry.path();

            if path != vm_dir && path.is_dir() {
                let subnet_file = path.join("subnet");
                if subnet_file.exists() {
                    if let Ok(other_subnet) = fs::read_to_string(subnet_file) {
                        if other_subnet.trim() == subnet {
                            found = true;
                            break;
                        }
                    }
                }
            }
        }

        if !found {
            // Remove MASQUERADE rule. _quietly because the netns destroy may
            // have already torn down the per-netns nat table (see comment
            // above on the FORWARD pair).
            let _ = run_command_quietly(
                "sudo",
                &[
                    "iptables",
                    "-w",
                    "-t",
                    "nat",
                    "-D",
                    "POSTROUTING",
                    "-s",
                    &format!("{}.0/24", subnet),
                    "-j",
                    "MASQUERADE",
                ],
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use tempfile::TempDir;

    /// `ip link show` output: one tap in use by a running VM (LOWER_UP),
    /// one left behind by a VM that no longer exists (NO-CARRIER).
    const IP_LINK: &str = "\
1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000
    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00
12: tap-2e5c0829: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc fq_codel state UP mode DEFAULT group default qlen 1000
    link/ether 6a:1f:00:00:00:01 brd ff:ff:ff:ff:ff:ff
13: tap-707e130b: <NO-CARRIER,BROADCAST,MULTICAST,UP> mtu 1500 qdisc fq_codel state DOWN mode DEFAULT group default qlen 1000
    link/ether 6a:1f:00:00:00:02 brd ff:ff:ff:ff:ff:ff
";

    #[test]
    fn orphaned_taps_spares_tap_in_use_by_a_vm_this_meda_does_not_own() {
        // Another meda instance's running VM: not in our vm_root, but a
        // process is attached. Deleting it kills that VM.
        let orphans = orphaned_taps(IP_LINK, &HashSet::new());
        assert!(
            !orphans.contains(&"tap-2e5c0829".to_string()),
            "{orphans:?}"
        );
    }

    #[test]
    fn orphaned_taps_reaps_detached_tap_with_no_vm() {
        // A VM that died without cleanup: no process, no VM dir.
        let orphans = orphaned_taps(IP_LINK, &HashSet::new());
        assert_eq!(orphans, vec!["tap-707e130b".to_string()]);
    }

    #[test]
    fn orphaned_taps_spares_detached_tap_of_own_vm() {
        // One of this meda's stopped VMs: no process, but its dir names it.
        let owned = HashSet::from(["tap-707e130b".to_string()]);
        assert!(orphaned_taps(IP_LINK, &owned).is_empty());
    }

    // cloud-init reads network-config as YAML 1.1, where an unquoted
    // 52:54:46:14:07:22 is the base-60 integer 41145026842: the guest then
    // waits for a NIC with that "MAC" and never brings up its network.
    #[test]
    fn guest_network_config_quotes_the_mac() {
        let config = guest_network_config("52:54:46:14:07:22", "10.1.2");
        assert!(
            config.contains(r#"macaddress: "52:54:46:14:07:22""#),
            "{config}"
        );
    }

    #[test]
    fn test_generate_random_mac() {
        let mac = generate_random_mac();
        assert!(mac.starts_with("52:54:"));
        assert_eq!(mac.len(), 17); // XX:XX:XX:XX:XX:XX format
        assert_eq!(mac.chars().filter(|&c| c == ':').count(), 5);
    }

    #[test]
    fn test_generate_random_octet() {
        let octet = generate_random_octet();
        assert!(octet >= 16);
        assert!(octet <= 215); // 16 + 199
    }

    #[tokio::test]
    async fn test_generate_unique_subnet_empty_dir() {
        let temp_dir = TempDir::new().unwrap();

        env::set_var("MEDA_VM_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_VM_DIR");

        let subnet = generate_unique_subnet(&config).await.unwrap();
        assert!(subnet.starts_with("192.168."));

        let parts: Vec<&str> = subnet.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "192");
        assert_eq!(parts[1], "168");

        let octet: u8 = parts[2].parse().unwrap();
        assert!(octet >= 16);
        assert!(octet <= 215);
    }

    #[tokio::test]
    async fn test_generate_unique_subnet_with_existing() {
        let temp_dir = TempDir::new().unwrap();

        let vm_dir = temp_dir.path().join("test-vm");
        std::fs::create_dir_all(&vm_dir).unwrap();
        std::fs::write(vm_dir.join("subnet"), "192.168.100").unwrap();

        env::set_var("MEDA_VM_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_VM_DIR");

        let subnet = generate_unique_subnet(&config).await.unwrap();
        assert!(subnet.starts_with("192.168."));
        assert_ne!(subnet, "192.168.100");
    }

    #[test]
    fn test_mac_address_uniqueness() {
        let mut macs = std::collections::HashSet::new();

        for _ in 0..100 {
            let mac = generate_random_mac();
            assert!(!macs.contains(&mac), "Generated duplicate MAC: {}", mac);
            macs.insert(mac);
        }
    }

    #[test]
    fn test_octet_range() {
        for _ in 0..1000 {
            let octet = generate_random_octet();
            assert!((16..=215).contains(&octet));
        }
    }

    #[tokio::test]
    async fn test_cleanup_networking_missing_vm() {
        let temp_dir = TempDir::new().unwrap();

        env::set_var("MEDA_VM_DIR", temp_dir.path().to_str().unwrap());
        let config = Config::new().unwrap();
        env::remove_var("MEDA_VM_DIR");

        let result = cleanup_networking(&config, "nonexistent-vm").await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_192_168_slash_24_octet() {
        assert_eq!(parse_192_168_slash_24_octet("192.168.26.0/24"), Some(26));
        assert_eq!(parse_192_168_slash_24_octet("192.168.0.0/24"), Some(0));
        assert_eq!(parse_192_168_slash_24_octet("192.168.255.0/24"), Some(255));

        // Reject non-/24, non-192.168, or non-.0 destinations so we never
        // falsely claim an octet from an unrelated route.
        assert_eq!(parse_192_168_slash_24_octet("10.0.0.0/24"), None);
        assert_eq!(parse_192_168_slash_24_octet("192.168.26.0/16"), None);
        assert_eq!(parse_192_168_slash_24_octet("192.168.26.1/32"), None);
        assert_eq!(parse_192_168_slash_24_octet("192.168.26.0"), None);
        assert_eq!(parse_192_168_slash_24_octet("192.168.999.0/24"), None);
        assert_eq!(parse_192_168_slash_24_octet(""), None);
    }
}
