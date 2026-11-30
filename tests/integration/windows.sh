#!/bin/bash
# Windows guest on a KVM host: boot, network integrity, snapshot/restore
# and host memory (RssAnon of each VM's cloud-hypervisor process against
# the guest's own use). Prints one "result" line per measurement and fails
# if the VM does not boot to SSH, a file copied in arrives corrupted, or
# (with SNAPSHOT=1) a restored clone does not answer SSH.
#
#   IMAGE      image reference, pulled by digest (name:tag@sha256:...)
#   MEDA       meda binary that runs the VMs
#   PULL_MEDA  meda binary that pulls (default MEDA); it must accept a
#              pinned digest
#   SKIP_PULL  1: the image was pulled already (CI pulls it in its own
#              step, the only one that sees the registry token)
#   OFFLOADS   "off" (meda's NetKVM flags) or "on" (flags removed from
#              the start script, the guest's defaults)
#   SNAPSHOT   1: also build a template, restore clones of it and measure
#
# Requires: sudo NOPASSWD, jq, ssh, scp, iconv, python3, and unless
# SKIP_PULL=1, GITHUB_TOKEN with read access to the image when it is private.

set -euo pipefail

MEDA="${MEDA:-meda}"
PULL_MEDA="${PULL_MEDA:-$MEDA}"
IMAGE="${IMAGE:?set IMAGE to name:tag@sha256:...}"
MEMORY="${MEMORY:-4G}"
CPUS="${CPUS:-2}"
OFFLOADS="${OFFLOADS:-off}"
SNAPSHOT="${SNAPSHOT:-}"
BOOT_TIMEOUT_S="${BOOT_TIMEOUT_S:-900}"
SETTLE_S="${SETTLE_S:-90}"
KEY="$HOME/.meda/ssh/id_ed25519"
export MEDA_VM_DIR="${MEDA_VM_DIR:-$HOME/.meda/vms}"
TAGGED="${IMAGE%@*}"

now_s() { local up; read -r up _ < /proc/uptime; echo "${up%.*}"; }
T0=$(now_s)
log() { echo "[$(($(now_s) - T0))s] $*"; }
result() { echo "result $*"; }

cleanup() {
  local vm
  for vm in $("$MEDA" list --json 2>/dev/null | jq -r '.[]?.name // empty' | grep '^win-' || true); do
    [[ -f "$MEDA_VM_DIR/$vm/ch.log" ]] && { echo "=== $vm ch.log (meda-boot lines)"; grep -a 'meda-boot' "$MEDA_VM_DIR/$vm/ch.log" | tail -5 || true; }
    [[ -n "${CI:-}" ]] || "$MEDA" delete "$vm" --json >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

ssh_cmd() { # host command...
  local host=$1
  shift
  ssh -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=5 -o LogLevel=ERROR "cirun@$host" "$@"
}

# PowerShell script, base64 UTF-16LE so cmd.exe does not split it.
ps_cmd() { # host script
  local enc
  enc=$(printf '%s' "$2" | iconv -f UTF-8 -t UTF-16LE | base64 -w0)
  ssh_cmd "$1" powershell -NoProfile -NonInteractive -EncodedCommand "$enc"
}

wait_ssh() { # host timeout_s
  local end=$(($(now_s) + $2))
  until ssh_cmd "$1" powershell -NoProfile -Command "exit 0" 2>/dev/null; do
    (($(now_s) < end)) || return 1
    sleep 2
  done
}

host_mib() {
  local pid
  for pid in $(pgrep -f -- "$MEDA_VM_DIR/$1/api.sock"); do
    if [[ "$(cat "/proc/$pid/comm" 2>/dev/null)" == cloud-hyperviso* ]]; then
      sudo awk '/^RssAnon:/ { print int($2 / 1024) }' "/proc/$pid/status"
      return 0
    fi
  done
  echo 0
}

# Guest use: total visible memory minus free (MiB).
guest_mib() {
  ps_cmd "$1" '$o = Get-CimInstance Win32_OperatingSystem; [int](($o.TotalVisibleMemorySize - $o.FreePhysicalMemory) / 1024)' | tr -d '\r'
}

# Polls for SETTLE_S, recording the lowest host RSS seen and the guest's
# use at that moment.
settle() { # label vm host
  local end=$(($(now_s) + SETTLE_S)) h g best=999999 bestg=0
  while (($(now_s) < end)); do
    h=$(host_mib "$2")
    if ((h < best)); then
      best=$h
      bestg=$(guest_mib "$3")
    fi
    sleep 3
  done
  result "$1 rss_anon_mib=$best guest_used_mib=$bestg"
}

# Allocates 1 GiB in the guest, touches every page, exits.
workload() { # label vm host
  local before after
  before=$(host_mib "$2")
  ps_cmd "$3" '$b = New-Object byte[] (1GB); for ($i = 0; $i -lt $b.Length; $i += 4096) { $b[$i] = 1 }; "touched"' >/dev/null
  after=$(host_mib "$2")
  result "$1 rss_anon_mib_before=$before rss_anon_mib_peak=$after"
  settle "$1 after" "$2" "$3"
}

# Copies 200 MiB of random bytes into the guest and compares hashes.
net_check() { # label host
  local f
  f=$(mktemp)
  head -c 200M /dev/urandom > "$f"
  local want got start
  want=$(sha256sum "$f" | cut -d' ' -f1)
  start=$(now_s)
  scp -q -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o LogLevel=ERROR "$f" "cirun@$2:C:/Windows/Temp/net-check.bin"
  got=$(ps_cmd "$2" '(Get-FileHash C:\Windows\Temp\net-check.bin -Algorithm SHA256).Hash.ToLower()' | tr -d '\r')
  rm -f "$f"
  result "$1 copy_200mib_s=$(($(now_s) - start)) hash_ok=$([[ "$got" == "$want" ]] && echo yes || echo no)"
  [[ "$got" == "$want" ]]
}

balloon_check() { # host
  ps_cmd "$1" '
    $d = Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object { $_.FriendlyName -match "Balloon" -or $_.HardwareID -match "VEN_1AF4&DEV_(1002|1045)" }
    if ($d) { $d | ForEach-Object { "balloon_device=" + $_.FriendlyName + " status=" + $_.Status + " problem=" + $_.Problem } } else { "balloon_device=none" }
    $s = Get-Service -Name BalloonService, balloon -ErrorAction SilentlyContinue
    if ($s) { $s | ForEach-Object { "balloon_service=" + $_.Name + " " + $_.Status } } else { "balloon_service=none" }
  ' | tr -d '\r' | sed 's/^/result balloon /'
}

ch_version=$("${MEDA_ASSET_DIR:-$HOME/.meda/assets}/cloud-hypervisor" --version 2>/dev/null || echo "not installed yet")
if [[ -z "${SKIP_PULL:-}" ]]; then
  log "pulling $IMAGE"
  start=$(now_s)
  "$PULL_MEDA" pull "$IMAGE" --json >/dev/null
  result "pull_s=$(($(now_s) - start))"
fi

# Cold boot: create, edit the NetKVM flags if asked, start.
start=$(now_s)
"$MEDA" run "$TAGGED" --name win-cold --memory "$MEMORY" --cpus "$CPUS" --no-start --json >/dev/null
if [[ "$OFFLOADS" == on ]]; then
  sed -i 's/,offload_tso=off,offload_ufo=off,offload_csum=off//' "$MEDA_VM_DIR/win-cold/start.sh"
fi
grep -o -- '--net [^ ]*' "$MEDA_VM_DIR/win-cold/start.sh" | sed 's/^/result net_flags /'
grep -o -- '--balloon [^ ]*' "$MEDA_VM_DIR/win-cold/start.sh" | sed 's/^/result /' || result "no balloon device"
"$MEDA" start win-cold --json >/dev/null
log "cloud-hypervisor: $("${MEDA_ASSET_DIR:-$HOME/.meda/assets}/cloud-hypervisor" --version 2>/dev/null || echo "$ch_version")"
host=$("$MEDA" get win-cold --json | jq -r .ip)
if ! wait_ssh "$host" "$BOOT_TIMEOUT_S"; then
  result "cold boot_to_ssh=FAIL after ${BOOT_TIMEOUT_S}s"
  tail -c 2000 "$MEDA_VM_DIR/win-cold/ch.log" | tr -cd '[:print:]\n'
  exit 1
fi
result "cold boot_to_ssh_s=$(($(now_s) - start))"
net_check "cold offloads=$OFFLOADS" "$host"
balloon_check "$host"
settle "cold idle" win-cold "$host"
workload "cold workload" win-cold "$host"

if [[ -n "$SNAPSHOT" ]]; then
  "$MEDA" stop win-cold --json >/dev/null || true
  export MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1
  start=$(now_s)
  # The first run builds the template: cold boot, wait for meda-boot
  # ready, snapshot. Then it restores a clone of it.
  r0=$("$MEDA" run "$TAGGED" --name win-restore-0 --memory "$MEMORY" --cpus "$CPUS" --json | jq -r 'select(.host) | .host')
  wait_ssh "$r0" 120 || { result "template+restore boot_to_ssh=FAIL"; exit 1; }
  result "template build + first restore to ssh_s=$(($(now_s) - start))"
  tpl=$(ls "$MEDA_VM_DIR" | grep '^__tpl_' | head -1)
  result "template snapshot memory_ranges_bytes=$(stat -c %s "$MEDA_VM_DIR/$tpl/snapshot/memory-ranges") allocated_mib=$(($(du -k "$MEDA_VM_DIR/$tpl/snapshot/memory-ranges" | cut -f1) / 1024))"
  for i in 1 2; do
    start=$(date +%s%3N)
    ri=$("$MEDA" run "$TAGGED" --name "win-restore-$i" --memory "$MEMORY" --cpus "$CPUS" --json | jq -r 'select(.host) | .host')
    if ! wait_ssh "$ri" 120; then
      result "restore $i boot_to_ssh=FAIL"
      exit 1
    fi
    result "restore $i to_ssh_ms=$(($(date +%s%3N) - start))"
  done
  net_check "restored" "$r0"
  settle "restored idle" win-restore-1 "$("$MEDA" get win-restore-1 --json | jq -r .ip)"
  workload "restored workload" win-restore-0 "$r0"
fi
log "done"
