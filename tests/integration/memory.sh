#!/bin/bash
# Host memory held by meda VMs: RssAnon of each VM's cloud-hypervisor
# process, compared with what the guest itself uses (MemTotal - MemFree).
#
#   cold      a VM cold-booted with `meda create` + `meda start`
#   restored  RESTORES VMs fast-booted at once from a snapshot of the cold
#             VM (`meda snapshot`, `meda clone`, `meda restore`: the steps
#             `meda run` takes with its template).
#   dense     one more clone, restored at the same time, whose memory file
#             has its holes filled in: every restore loaded the whole file
#             like this before zero pages were punched out.
#
# Restore times are from `meda restore` until the VM is running and
# until SSH answers.
#
# Checks, each polled against a DEADLINE_S deadline instead of slept on:
#   idle   an idle restored VM and the idle cold VM hold at most what
#          their guest uses plus MARGIN_MIB;
#   freed  in a restored VM, the guest touches HOLD_MIB of huge pages
#          (host RSS must grow by at least half of it) and frees them; the
#          host must then hold at most what the guest uses plus MARGIN_MIB
#          again. Free page reporting hands memory back in 2 MiB blocks, so
#          scattered 4 KiB frees are only returned once they merge; freeing
#          huge pages makes the test independent of the guest's
#          fragmentation;
#   time   the median time until a restored VM is running is at most the
#          dense one's plus SLACK_MS (one-sample noise between restores
#          that run at the same time).
#
# Run on a linux meda host with KVM:
#   MEDA=target/debug/meda ./tests/integration/memory.sh
# MEDA_TEST_SEED_ASSETS (as in CI) points at a bootstrapped asset dir to
# hardlink instead of bootstrapping.
#
# Requires: sudo NOPASSWD, jq, ssh, python3 on the host and in the guest.

set -euo pipefail

MEDA="${MEDA:-meda}"
MEMORY="${MEMORY:-1536M}"
CPUS="${CPUS:-4}"
RESTORES="${RESTORES:-3}"
MARGIN_MIB="${MARGIN_MIB:-160}"
HOLD_MIB="${HOLD_MIB:-256}"
DEADLINE_S="${DEADLINE_S:-15}"
SLACK_MS="${SLACK_MS:-100}"
KEY="$HOME/.meda/ssh/id_ed25519"
export MEDA_VM_DIR="${MEDA_VM_DIR:-$HOME/.meda/vms}"
OUT=$(mktemp -d)
TMP_OUT=$(mktemp -d)

if [[ -n "${MEDA_TEST_SEED_ASSETS:-}" ]]; then
  export MEDA_ASSET_DIR="${MEDA_TEST_SEED_ASSETS%/}-memory"
  mkdir -p "$MEDA_ASSET_DIR"
  find "$MEDA_TEST_SEED_ASSETS" -maxdepth 1 -type f -exec ln -f {} "$MEDA_ASSET_DIR/" \;
fi

# Deletes the test VMs; on a CI runner, which is thrown away after the
# job, they are left running to save the time.
cleanup() {
  local status=$? vm
  for vm in $("$MEDA" list --json 2>/dev/null | jq -r '.[]?.name // empty' | grep '^mem-' || true); do
    if ((status != 0)) && [[ -f "$MEDA_VM_DIR/$vm/ch.err" ]]; then
      echo "=== $vm ch.err"
      tail -5 "$MEDA_VM_DIR/$vm/ch.err"
    fi
    [[ -n "${CI:-}" ]] || "$MEDA" delete "$vm" --json >/dev/null 2>&1 &
  done
  wait
}
trap cleanup EXIT
CH_REMOTE="${MEDA_ASSET_DIR:-$HOME/.meda/assets}/ch-remote"

# Milliseconds since boot (CLOCK_BOOTTIME, 10 ms steps): unlike the wall
# clock, never stepped while the runner syncs time.
now_ms() {
  local up
  read -r up _ < /proc/uptime
  echo $((10#${up/./} * 10))
}
T0=$(now_ms)
log() { echo "[$((($(now_ms) - T0) / 1000))s] $*"; }

guest() {
  ssh -i "$KEY" -o BatchMode=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "cirun@$1" "${@:2}"
}

wait_ssh() {
  local end=$(($(now_ms) + 120000))
  until guest "$1" true 2>/dev/null; do
    (($(now_ms) < end)) || { echo "FAIL: no SSH at $1" >&2; return 1; }
    sleep 0.1
  done
}

# RssAnon (MiB) of the VM's cloud-hypervisor process.
host_mib() {
  local pid
  for pid in $(pgrep -f -- "$MEDA_VM_DIR/$1/api.sock"); do
    if [[ "$(cat "/proc/$pid/comm" 2>/dev/null)" == cloud-hyperviso* ]]; then
      sudo awk '/^RssAnon:/ { print int($2 / 1024) }' "/proc/$pid/status"
      return 0
    fi
  done
  echo "FAIL: no cloud-hypervisor process for $1" >&2
  return 1
}

# MemTotal - MemFree (MiB) inside the guest.
guest_mib() {
  guest "$1" "awk '/^MemTotal:/{t=\$2} /^MemFree:/{f=\$2} END{print int((t-f)/1024)}' /proc/meminfo"
}

# Appends "<case> <check> <values...>" to $OUT/<vm>, prefixed with FAIL
# when the check failed.
result() { # vm ok case check values...
  local vm=$1 ok=$2
  shift 2
  if ((ok)); then echo "$*" >> "$OUT/$vm"; else echo "FAIL $*" >> "$OUT/$vm"; fi
  log "$vm: $([[ $ok == 1 ]] || echo 'FAIL ')$*"
}

# idle: host <= guest + MARGIN_MIB. Records "<ms waited> <host> <guest>".
check_idle() { # case vm ip
  local start h g ok=0
  start=$(now_ms)
  while :; do
    h=$(host_mib "$2")
    g=$(guest_mib "$3")
    ((h <= g + MARGIN_MIB)) && { ok=1; break; }
    (($(now_ms) - start < DEADLINE_S * 1000)) || break
    sleep 0.2
  done
  result "$2" "$ok" "$1" idle "$(($(now_ms) - start)) $h $g"
}

# freed: the guest reserves HOLD_MIB of 2 MiB huge pages, touches them
# (host RSS must grow by at least half of HOLD_MIB), and releases them to
# its page allocator as whole 2 MiB blocks; the host must then hold at most
# what the guest uses plus MARGIN_MIB again. Records "<base> <peak>
# <after> <guest> <ms until back>" in MiB.
check_freed() { # case vm ip
  local base peak=0 h g start ok=0 pid
  base=$(host_mib "$2")
  guest "$3" "sudo sysctl -qw vm.nr_hugepages=$((HOLD_MIB / 2)) &&
    python3 -c '
import mmap, time
n = int(open(\"/proc/sys/vm/nr_hugepages\").read()) << 21
m = mmap.mmap(-1, n, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS | 0x40000)
for i in range(0, n, 1 << 21):
    m[i] = 1
time.sleep(0.5)
' && sudo sysctl -qw vm.nr_hugepages=0" &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    h=$(host_mib "$2")
    ((h > peak)) && peak=$h
    sleep 0.1
  done
  wait "$pid" || peak=0
  h=$peak g=0
  start=$(now_ms)
  if ((peak >= base + HOLD_MIB / 2)); then
    while :; do
      h=$(host_mib "$2")
      g=$(guest_mib "$3")
      ((h <= g + MARGIN_MIB)) && { ok=1; break; }
      (($(now_ms) - start < DEADLINE_S * 1000)) || break
      sleep 0.2
    done
  fi
  result "$2" "$ok" "$1" freed "$base $peak $h $g $(($(now_ms) - start))"
}

# Restores a clone. Records "<ms until running> <ms until SSH>": running
# is when cloud-hypervisor reports the VM running, i.e. guest memory is
# loaded and the vCPUs are resumed.
restore() { # case vm
  local start ip running end pid
  start=$(now_ms)
  end=$((start + DEADLINE_S * 1000))
  # `meda restore` returns only once the guest answers SSH (it sets the
  # guest clock then), so "running" is watched while it is still busy.
  "$MEDA" restore "$2" --json > "$TMP_OUT/$2.json" &
  pid=$!
  until "$CH_REMOTE" --api-socket "$MEDA_VM_DIR/$2/api.sock" info 2>/dev/null |
    jq -e '.state == "Running"' >/dev/null; do
    (($(now_ms) < end)) || { echo "FAIL: $2 never running" >&2; return 1; }
    sleep 0.02
  done
  running=$(($(now_ms) - start))
  wait "$pid"
  ip=$(jq -r .host "$TMP_OUT/$2.json")
  rm -f "$TMP_OUT/$2.json"
  wait_ssh "$ip"
  result "$2" 1 "$1" restore_ms "$running $(($(now_ms) - start))"
  case $2 in
    mem-restore-1) check_idle restored "$2" "$ip" ;;
    mem-restore-2) check_freed restored "$2" "$ip" ;;
  esac
}

"$MEDA" create mem-cold --memory "$MEMORY" --cpus "$CPUS" --json >/dev/null
"$MEDA" start mem-cold --json >/dev/null
ip=$("$MEDA" get mem-cold --json | jq -r .ip)
wait_ssh "$ip"
log "mem-cold: SSH up"
check_idle cold mem-cold "$ip"
"$MEDA" snapshot mem-cold --json >/dev/null
# Clones overlay mem-cold's disk, so it stops before they start, as a
# template does.
"$MEDA" stop mem-cold --json >/dev/null
log "mem-cold: snapshot written, VM stopped"

for vm in mem-dense $(seq -f "mem-restore-%g" 1 "$RESTORES"); do
  "$MEDA" clone mem-cold "$vm" --json >/dev/null
done
dense="$MEDA_VM_DIR/mem-dense/snapshot/memory-ranges"
cp --sparse=never "$dense" "$dense.tmp"
mv -f "$dense.tmp" "$dense"
log "clones ready"

pids=()
restore dense mem-dense &
pids+=($!)
for i in $(seq 1 "$RESTORES"); do
  restore restored "mem-restore-$i" &
  pids+=($!)
done
wait "${pids[@]}" || true
log "done"

python3 -I - "$OUT" "$MEMORY" "$MARGIN_MIB" "$HOLD_MIB" "$RESTORES" "$SLACK_MS" <<'PY'
import glob, statistics, sys
out, size, margin, hold, n_restores, slack = sys.argv[1:]
rows = [l.split() for f in glob.glob(out + "/*") for l in open(f)]
ok = not any(r[0] == "FAIL" for r in rows)
body = [r[1:] if r[0] == "FAIL" else r for r in rows]
def got(case, check):
    return [b for b in body if b[:2] == [case, check]]
for case, check in (("restored", "idle"), ("restored", "freed"), ("cold", "idle")):
    if not got(case, check):
        print(f"FAIL: {case} {check} did not run")
        ok = False
restores = [int(b[2]) for b in got("restored", "restore_ms")]
dense = [int(b[2]) for b in got("dense", "restore_ms")]
med = int(statistics.median(restores)) if restores else None
print(f"VM size {size}; idle margin {margin} MiB; workload {hold} MiB")
print("idle: ms host guest | freed: base peak after guest ms (MiB) | restore_ms: running ssh")
for r in sorted(rows, key=lambda r: r[1:] if r[0] == "FAIL" else r):
    print("  " + " ".join(r))
print(f"restore until running: median {med} ms of {restores}; dense {dense} ms")
if len(restores) < int(n_restores) or not dense:
    print(f"FAIL: {len(restores)} of {n_restores} restores and {len(dense)} of 1 dense restore reached SSH")
    ok = False
elif med > dense[0] + int(slack):
    print(f"FAIL: median restore {med} ms is slower than the dense restore {dense[0]} ms + {slack} ms")
    ok = False
print("PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
PY
