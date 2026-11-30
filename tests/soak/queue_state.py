#!/usr/bin/env python3
"""Print, for every virtio queue in a cloud-hypervisor snapshot, how many
requests the guest had made available (avail.idx) and how many the device
had completed (used.idx) when the snapshot was taken. A queue with
avail != used held requests the device had not completed.

Usage: queue_state.py <snapshot-dir>   (holds state.json and memory-ranges)
"""
import json
import struct
import sys


def decode(v):
    """state.json nests each component's state as a JSON string."""
    if isinstance(v, str):
        try:
            return decode(json.loads(v))
        except (ValueError, TypeError):
            return v
    if isinstance(v, dict):
        return {k: decode(x) for k, x in v.items()}
    if isinstance(v, list):
        return [decode(x) for x in v]
    return v


def walk(v, path=""):
    yield path, v
    if isinstance(v, dict):
        for k, x in v.items():
            yield from walk(x, f"{path}/{k}")
    elif isinstance(v, list):
        for i, x in enumerate(v):
            yield from walk(x, f"{path}[{i}]")


def main(snap):
    state = decode(json.load(open(f"{snap}/state.json")))
    # Guest RAM in memory-ranges is the memory table's ranges, in order.
    table = None
    for path, v in walk(state):
        if isinstance(v, list) and v and all(isinstance(r, dict) and {"gpa", "length"} <= r.keys() for r in v):
            table = v
            break
    if table is None:
        sys.exit("no memory range table in state.json")
    ranges, off = [], 0
    for r in table:
        ranges.append((r["gpa"], r["length"], off))
        off += r["length"]
    mem = open(f"{snap}/memory-ranges", "rb")

    def read_u16(gpa):
        for base, length, file_off in ranges:
            if base <= gpa < base + length:
                mem.seek(file_off + gpa - base)
                return struct.unpack("<H", mem.read(2))[0]
        return None

    for path, v in walk(state):
        if isinstance(v, dict) and {"avail_ring", "used_ring", "ready"} <= v.keys():
            if not v["ready"]:
                continue
            avail = read_u16(v["avail_ring"] + 2)  # struct vring_avail { flags; idx; ... }
            used = read_u16(v["used_ring"] + 2)    # struct vring_used  { flags; idx; ... }
            pending = (avail - used) % 65536 if avail is not None and used is not None else None
            print(f"{path} size={v.get('size')} avail_idx={avail} used_idx={used} pending={pending}")


if __name__ == "__main__":
    main(sys.argv[1])
