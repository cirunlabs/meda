//! Disk requests a cloud-hypervisor snapshot left unfinished.
//!
//! A guest hands a virtio disk a request by putting it in the queue's
//! "available" ring and bumping `avail.idx`; the device bumps `used.idx`
//! when it completes one. A snapshot taken between the two holds a request
//! the device never completed. After `--restore`, cloud-hypervisor (v51)
//! reads a queue again only when the guest notifies it or a request
//! completes, and the guest is already waiting for this one, so it never
//! completes: every VM restored from that snapshot hangs at its first
//! disk read that is not already cached.

use crate::error::{Error, Result};
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// One line per disk queue of the snapshot in `snap_dir` (its `state.json`
/// and `memory-ranges`) that holds requests the device had not completed,
/// e.g. `_disk0 queue 0: 1 unfinished`. Empty when every disk queue is
/// drained.
pub fn unfinished_disk_requests(snap_dir: &Path) -> Result<Vec<String>> {
    let bad = |what: &str| Error::Other(format!("snapshot in {}: {what}", snap_dir.display()));
    let state: Value = serde_json::from_reader(File::open(snap_dir.join("state.json"))?)?;
    let ram = GuestRam::open(snap_dir, &state).ok_or_else(|| bad("no guest memory table"))?;
    let devices = state["snapshots"]["device-manager"]["snapshots"]
        .as_object()
        .ok_or_else(|| bad("no device states"))?;
    let mut unfinished = vec![];
    for (id, device) in devices {
        // Disks are the devices whose state names a disk image.
        if component_state(device).get("disk_path").is_none() {
            continue;
        }
        let transport = devices
            .get(&format!("_virtio-pci-{id}"))
            .map(component_state)
            .ok_or_else(|| bad(&format!("no virtio state for {id}")))?;
        let queues = transport["queues"].as_array().cloned().unwrap_or_default();
        for (n, q) in queues.iter().enumerate() {
            if q["ready"] != Value::Bool(true) {
                continue;
            }
            // struct vring_avail / vring_used { le16 flags; le16 idx; ... }
            let idx = |ring: &str| {
                q[ring]
                    .as_u64()
                    .and_then(|gpa| ram.read_u16(gpa + 2))
                    .ok_or_else(|| bad(&format!("{id} queue {n}: unreadable {ring}")))
            };
            let pending = idx("avail_ring")?.wrapping_sub(idx("used_ring")?);
            if pending != 0 {
                unfinished.push(format!("{id} queue {n}: {pending} unfinished"));
            }
        }
    }
    Ok(unfinished)
}

/// A component's state: cloud-hypervisor stores each as a JSON string.
fn component_state(component: &Value) -> Value {
    match &component["snapshot_data"]["state"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        v => v.clone(),
    }
}

/// Guest RAM as saved in `memory-ranges`: the memory table's ranges, back
/// to back, in table order.
struct GuestRam {
    file: std::cell::RefCell<File>,
    /// (guest address, length, offset in the file)
    ranges: Vec<(u64, u64, u64)>,
}

impl GuestRam {
    fn open(snap_dir: &Path, state: &Value) -> Option<Self> {
        let table = component_state(&state["snapshots"]["memory-manager"]);
        let mut ranges = vec![];
        let mut offset = 0;
        for r in table["memory_ranges"]["data"].as_array()? {
            let (gpa, len) = (r["gpa"].as_u64()?, r["length"].as_u64()?);
            ranges.push((gpa, len, offset));
            offset += len;
        }
        let file = File::open(snap_dir.join("memory-ranges")).ok()?;
        Some(Self {
            file: file.into(),
            ranges,
        })
    }

    fn read_u16(&self, gpa: u64) -> Option<u16> {
        let &(base, _, offset) = self
            .ranges
            .iter()
            .find(|&&(base, len, _)| base <= gpa && gpa + 2 <= base + len)?;
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(offset + gpa - base)).ok()?;
        let mut b = [0u8; 2];
        file.read_exact(&mut b).ok()?;
        Some(u16::from_le_bytes(b))
    }
}

/// Writes cloud-hypervisor-shaped snapshots for tests.
#[cfg(test)]
pub mod test_support {
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    /// (device id, is a disk, [(avail.idx, used.idx)] per queue)
    pub type Device<'a> = (&'a str, bool, &'a [(u16, u16)]);

    const RAM_GPA: u64 = 0x10_0000;

    /// A queue's (avail ring, used ring) addresses: `n` pages into RAM.
    fn rings(n: u64) -> (u64, u64) {
        (RAM_GPA + n * 0x1000, RAM_GPA + n * 0x1000 + 0x800)
    }

    /// Snapshot in `dir` shaped like cloud-hypervisor's: components'
    /// states are JSON strings, queue rings live in guest RAM, which
    /// `memory-ranges` holds.
    pub fn write_snapshot(dir: &Path, queues: &[Device]) {
        let ram_len = 0x10_0000u64;
        let mut ram = vec![0u8; ram_len as usize];
        let mut devices = serde_json::Map::new();
        let mut page = 0;
        for (id, is_disk, qs) in queues {
            let mut states = vec![];
            for (avail, used) in qs.iter() {
                let (a, u) = rings(page);
                page += 1;
                let put = |ram: &mut Vec<u8>, gpa: u64, v: u16| {
                    let off = (gpa - RAM_GPA + 2) as usize;
                    ram[off..off + 2].copy_from_slice(&v.to_le_bytes());
                };
                put(&mut ram, a, *avail);
                put(&mut ram, u, *used);
                states.push(json!({"size": 128, "ready": true, "avail_ring": a, "used_ring": u}));
            }
            let dev_state = if *is_disk {
                json!({"disk_path": "/vms/x/rootfs.qcow2", "disk_nsectors": 8})
            } else {
                json!({"avail_features": 1, "acked_features": 1})
            };
            devices.insert(
                id.to_string(),
                json!({"snapshots": {}, "snapshot_data": {"state": dev_state.to_string()}}),
            );
            devices.insert(
                format!("_virtio-pci-{id}"),
                json!({"snapshots": {}, "snapshot_data": {"state":
                    json!({"device_activated": true, "queues": states}).to_string()}}),
            );
        }
        let state = json!({"snapshots": {
            "memory-manager": {"snapshots": {}, "snapshot_data": {"state":
                json!({"memory_ranges": {"data": [{"gpa": RAM_GPA, "length": ram_len}]}}).to_string()}},
            "device-manager": {"snapshots": devices, "snapshot_data": {"state": "{}"}},
        }});
        fs::write(dir.join("state.json"), state.to_string()).unwrap();
        fs::write(dir.join("memory-ranges"), ram).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::write_snapshot;
    use super::*;

    #[test]
    fn reports_a_disk_queue_holding_an_unfinished_request() {
        let dir = tempfile::tempdir().unwrap();
        write_snapshot(
            dir.path(),
            &[
                ("_disk0", true, &[(4861, 4860)]),
                ("_disk1", true, &[(90, 90)]),
                // A network receive queue always holds buffers the guest
                // posted for packets yet to come: not unfinished work.
                ("_net2", false, &[(74, 62), (47, 47)]),
            ],
        );
        assert_eq!(
            unfinished_disk_requests(dir.path()).unwrap(),
            vec!["_disk0 queue 0: 1 unfinished".to_string()]
        );
    }
}
