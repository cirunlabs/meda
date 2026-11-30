#!/bin/bash
# Comparison benchmark (not a pass/fail check; see memory.sh for that).
# Host memory held by meda VMs: VmRSS / RssAnon / RssFile of each VM's
# cloud-hypervisor process, plus restore and cold-boot times.
#
#   restored  idle VM fast-booted from the image's template
#   cold      idle VM cold-booted with `meda run --cold`
#   +workN    the same VM after the Nth run of a guest process that touches
#             70% of guest RAM and exits, then 30 s for the guest to hand
#             the pages back
#
# Times are from `meda run` start until SSH answers. Prints one line per
# sample and a median table; writes the table to $GITHUB_STEP_SUMMARY when
# set.
#
# Run on a linux meda host with KVM (bootstraps assets on first use):
#   MEDA=target/debug/meda ./tests/integration/memory-compare.sh
#
# Requires: sudo NOPASSWD, jq, ssh, python3 in the guest image.

set -euo pipefail

MEDA="${MEDA:-meda}"
MEMORY="${MEMORY:-4G}"
CPUS="${CPUS:-2}"
RESTORES="${RESTORES:-5}"
COLD_BOOTS="${COLD_BOOTS:-3}"
IDLE_WAIT="${IDLE_WAIT:-20}"
LABEL="${LABEL:-meda}"
IMAGE=memtest
KEY="$HOME/.meda/ssh/id_ed25519"
VM_ROOT="${MEDA_VM_DIR:-$HOME/.meda/vms}"
SAMPLES=$(mktemp)

cleanup() {
  local status=$?
  if ((status != 0)); then
    for f in "$VM_ROOT"/__tpl_*/ch.log "$VM_ROOT"/__tpl_*/ch.err; do
      [[ -f "$f" ]] && { echo "=== $f"; tail -30 "$f"; }
    done
  fi
  for vm in $("$MEDA" list --json 2>/dev/null | jq -r '.[]?.name // empty' | grep '^mem-' || true); do
    if ((status != 0)); then
      for f in "$VM_ROOT/$vm"/ch.log "$VM_ROOT/$vm"/ch.err; do
        [[ -f "$f" ]] && { echo "=== $f"; tail -30 "$f"; }
      done
    fi
    "$MEDA" delete "$vm" --json >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

now_ms() { local up; read -r up _ < /proc/uptime; echo $((10#${up/./} * 10)); }

guest() {
  ssh -i "$KEY" -o BatchMode=yes -o ConnectTimeout=2 -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "cirun@$1" "${@:2}"
}

wait_ssh() {
  for _ in $(seq 1 600); do
    guest "$1" true 2>/dev/null && return 0
    sleep 0.2
  done
  echo "FAIL: no SSH at $1" >&2
  return 1
}

ch_pid() {
  local pid
  for pid in $(pgrep -f -- "$VM_ROOT/$1/api.sock"); do
    if [[ "$(cat "/proc/$pid/comm" 2>/dev/null)" == cloud-hyperviso* ]]; then
      echo "$pid"
      return 0
    fi
  done
  echo "FAIL: no cloud-hypervisor process for $1" >&2
  return 1
}

# Prints "<VmRSS MiB> <RssAnon MiB> <RssFile MiB>" of the VM's CH process.
rss() {
  sudo awk '/^(VmRSS|RssAnon|RssFile):/ { printf "%d ", $2 / 1024 } END { print "" }' \
    "/proc/$(ch_pid "$1")/status"
}

record() { # kind vm ms
  local r
  r=$(rss "$2")
  echo "$LABEL $1 $3 $r" | tee -a "$SAMPLES"
}

# Allocates and touches 70% of guest RAM, then exits (freeing it).
workload() {
  guest "$1" python3 - <<'PY'
kb = int(next(l for l in open("/proc/meminfo") if l.startswith("MemTotal")).split()[1])
n = kb * 1024 * 7 // 10
b = bytearray(n)
for i in range(0, n, 4096):
    b[i] = 1
PY
}

measure() { # kind vm ip start_ms
  local kind=$1 vm=$2 ip=$3 start=$4 ms
  wait_ssh "$ip"
  ms=$(($(now_ms) - start))
  sleep "$IDLE_WAIT"
  record "$kind" "$vm" "$ms"
  if [[ "${5:-}" == work ]]; then
    for run in 1 2; do
      start=$(now_ms)
      workload "$ip"
      ms=$(($(now_ms) - start))
      sleep 30
      record "$kind+work$run" "$vm" "$ms"
    done
  fi
  "$MEDA" delete "$vm" --json >/dev/null
}

"$MEDA" --version || true
cloud-hypervisor --version 2>/dev/null || "${MEDA_ASSET_DIR:-$HOME/.meda/assets}/cloud-hypervisor" --version 2>/dev/null || true
echo "THP enabled: $(cat /sys/kernel/mm/transparent_hugepage/enabled)"
echo "KSM run: $(cat /sys/kernel/mm/ksm/run 2>/dev/null || echo n/a)"

"$MEDA" images --json 2>/dev/null | grep -q "\"$IMAGE\"" || "$MEDA" create-image "$IMAGE" --json >/dev/null

# The first fast run builds the template (cold boot + snapshot); not timed.
"$MEDA" run "$IMAGE:latest" --name mem-warmup --memory "$MEMORY" --cpus "$CPUS" --json >/dev/null
"$MEDA" delete mem-warmup --json >/dev/null

echo "label kind ms VmRSS_MiB RssAnon_MiB RssFile_MiB"
for i in $(seq 1 "$RESTORES"); do
  vm="mem-restore-$i"
  start=$(now_ms)
  ip=$("$MEDA" run "$IMAGE:latest" --name "$vm" --memory "$MEMORY" --cpus "$CPUS" --json | jq -r "select(.host) | .host")
  echo "meda run returned after $(($(now_ms) - start)) ms"
  measure restored "$vm" "$ip" "$start" "$([[ $i == 1 ]] && echo work)"
done
for i in $(seq 1 "$COLD_BOOTS"); do
  vm="mem-cold-$i"
  start=$(now_ms)
  "$MEDA" run "$IMAGE:latest" --cold --name "$vm" --memory "$MEMORY" --cpus "$CPUS" --json >/dev/null
  grep -o -- '--balloon [^ ]*' "$VM_ROOT/$vm/start.sh" || echo "no balloon device"
  ip=$("$MEDA" get "$vm" --json | jq -r .ip)
  measure cold "$vm" "$ip" "$start" "$([[ $i == 1 ]] && echo work)"
done

table=$(python3 -I - "$SAMPLES" "$MEMORY" <<'PY'
import statistics, sys
rows = [l.split() for l in open(sys.argv[1])]
print(f"VM size {sys.argv[2]}; medians over runs (n). ms = time to SSH, or workload time for +work.")
print()
print("| meda | state | n | ms | VmRSS MiB | RssAnon MiB | RssFile MiB |")
print("|---|---|---|---|---|---|---|")
for kind in ("restored", "restored+work1", "restored+work2", "cold", "cold+work1", "cold+work2"):
    sel = [r for r in rows if r[1] == kind]
    if not sel:
        continue
    med = [int(statistics.median(int(r[i]) for r in sel)) for i in range(2, 6)]
    print(f"| {sel[0][0]} | {kind} | {len(sel)} | " + " | ".join(map(str, med)) + " |")
PY
)
echo "$table"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then echo "$table" >> "$GITHUB_STEP_SUMMARY"; fi
