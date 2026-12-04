//! Read static host capacity for the admission layer: total RAM, total
//! cores, total disk under `~/.meda`. All values returned in GiB / u32
//! cores so the admission module can compare against request bodies
//! without unit confusion.
//!
//! Detection is best-effort: failure to read `/proc/meminfo` or
//! `statvfs` falls back to a tiny safe value so the admission layer
//! reflexively denies new requests rather than over-accept on a bad
//! probe. The reasoning is the same as the admission module: better
//! 503s than an OOM-kill that drags down the user's systemd session.

use std::fs;
use std::path::Path;

/// Read MemTotal from /proc/meminfo, return as GiB (floor). On failure
/// returns 0 — admission layer will then deny everything, which is the
/// safe direction.
pub fn total_mem_gb() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|body| meminfo_gb(&body, "MemTotal:"))
        .unwrap_or(0)
}

/// Read MemAvailable from /proc/meminfo as GiB (floor), for
/// MEDA_MEMORY_ACCOUNTING=available. `None` when it cannot be read; the
/// admission layer then denies, the safe direction.
pub fn mem_available_gb() -> Option<u64> {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|body| meminfo_gb(&body, "MemAvailable:"))
}

/// The value of `key` in a /proc/meminfo body ("MemTotal:  102400000 kB"),
/// KiB converted to GiB, floored.
fn meminfo_gb(body: &str, key: &str) -> Option<u64> {
    body.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / (1024 * 1024))
}

/// Number of logical CPUs visible to this process. Uses
/// `num_cpus::get()` via the standard library on Linux (relies on
/// /sys/devices/system/cpu/online). Falls back to 1 if the syscall
/// fails — better to throttle severely than over-accept.
pub fn total_cpu() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Total filesystem capacity (GiB) of the partition that holds
/// `vm_root`. `statvfs(2)` via libc would be the right primitive,
/// but we already have `nix` in the dep tree and `nix::sys::statvfs`
/// gives the same numbers in a safer wrapper.
pub fn total_disk_gb(vm_root: &Path) -> u64 {
    // statvfs requires an extant entry, and on a fresh install neither
    // ~/.meda/vms nor ~/.meda exists yet: measure the closest ancestor that
    // does, which is on the partition the VMs will be created on.
    let Some(probe) = vm_root.ancestors().find(|p| p.exists()) else {
        return 0;
    };
    match nix::sys::statvfs::statvfs(probe) {
        Ok(st) => {
            // blocks × frsize → bytes. nix exposes these as
            // `fsblkcnt_t` / `fsfilcnt_t`, which is u32 on macOS dev
            // boxes but u64 on Linux CI; `as u64` is a no-op on the
            // wider platform and a safe widening cast on the narrower.
            #[allow(clippy::unnecessary_cast)]
            let total: u64 = (st.blocks() as u64) * (st.fragment_size() as u64);
            total / (1024 * 1024 * 1024)
        }
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_gb_reads_total_and_available() {
        let body = "MemTotal:       65848324 kB\nMemFree:  100 kB\nMemAvailable:   21495808 kB\n";
        assert_eq!(meminfo_gb(body, "MemTotal:"), Some(62));
        assert_eq!(meminfo_gb(body, "MemAvailable:"), Some(20));
        assert_eq!(meminfo_gb("MemTotal: 1 kB\n", "MemAvailable:"), None);
    }

    #[test]
    fn total_disk_gb_measures_partition_before_meda_dirs_exist() {
        // Fresh install: neither ~/.meda nor ~/.meda/vms exists yet.
        let home = tempfile::tempdir().unwrap();
        let vm_root = home.path().join(".meda").join("vms");

        assert_eq!(total_disk_gb(&vm_root), total_disk_gb(home.path()));
        assert!(total_disk_gb(&vm_root) > 0);
    }
}
