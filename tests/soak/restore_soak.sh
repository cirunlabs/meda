#!/bin/bash
# Restore soak: build a template, then restore VMs from it over and over,
# recording per restore how long each step took and, for every restore
# whose guest does not answer SSH, everything needed to see why: guest
# serial log, cloud-hypervisor logs, the VM state cloud-hypervisor
# reports, its threads' CPU time, and the tap's packet counters.
#
# Usage: restore_soak.sh <out-dir>
# Env:   MEDA (binary), ROUNDS (templates built), PER_ROUND (restores per
#        template), MEDA_ASSET_DIR / MEDA_VM_DIR as for meda itself.

set -uo pipefail

OUT="${1:?usage: restore_soak.sh <out-dir>}"
MEDA="${MEDA:-meda}"
ROUNDS="${ROUNDS:-4}"
PER_ROUND="${PER_ROUND:-10}"
mkdir -p "$OUT"
SOAK_DIR="$(cd "$(dirname "$0")" && pwd)"
RESULTS="$OUT/results.tsv"
printf 'round\tindex\tvm\tresult\trun_s\tping_s\ttcp22_s\tbanner_s\tstate\n' > "$RESULTS"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.2f", b - a }'; }

# Poll the guest from inside its netns from the moment meda writes the
# netns spec, and record when it first answers ping, accepts TCP on 22,
# and sends an SSH banner. Stops when all three are seen or after 70 s.
monitor() {
  local vm_dir=$1 t0=$2 log=$3
  local ns="" ip="" ping="" tcp="" banner=""
  for _ in $(seq 700); do
    if [ -z "$ns" ] && [ -f "$vm_dir/netns.json" ] && [ -f "$vm_dir/subnet" ]; then
      ns=$(jq -r .netns "$vm_dir/netns.json")
      ip="$(cat "$vm_dir/subnet").2"
    fi
    if [ -n "$ns" ]; then
      [ -z "$ping" ] && sudo ip netns exec "$ns" ping -c1 -W0.2 "$ip" >/dev/null 2>&1 && ping=$(since "$t0")
      if [ -z "$tcp" ] || [ -z "$banner" ]; then
        b=$(sudo ip netns exec "$ns" timeout 0.5 bash -c "exec 3<>/dev/tcp/$ip/22 && echo open && head -c 4 <&3" 2>/dev/null)
        [ -z "$tcp" ] && [[ $b == open* ]] && tcp=$(since "$t0")
        [ -z "$banner" ] && [[ $b == *SSH- ]] && banner=$(since "$t0")
      fi
      [ -n "$ping" ] && [ -n "$tcp" ] && [ -n "$banner" ] && break
    fi
    sleep 0.1
  done
  printf '%s\t%s\t%s\n' "${ping:--}" "${tcp:--}" "${banner:--}" > "$log"
}

# Everything about a restored VM that did not answer, while it still runs.
collect() {
  local vm=$1 vm_dir=$2 dest=$3
  mkdir -p "$dest"
  for f in ch.log ch.err resume.log netns.json subnet tapdev pid; do
    [ -f "$vm_dir/$f" ] && sudo cp "$vm_dir/$f" "$dest/" 2>/dev/null
  done
  [ -f "$vm_dir/snapshot/config.json" ] && cp "$vm_dir/snapshot/config.json" "$dest/snapshot-config.json"
  local cr="$MEDA_ASSET_DIR/ch-remote" sock="$vm_dir/api.sock"
  sudo "$cr" --api-socket "$sock" info > "$dest/ch-info.json" 2> "$dest/ch-info.err"
  local pid ns tap ip
  pid=$(pgrep -f "cloud-hypervisor --api-socket path=$sock" | head -1)
  ns=$(jq -r .netns "$vm_dir/netns.json" 2>/dev/null)
  tap=$(cat "$vm_dir/tapdev" 2>/dev/null)
  ip="$(cat "$vm_dir/subnet" 2>/dev/null).2"
  {
    echo "== ch pid $pid"
    [ -n "$pid" ] && ps -L -o tid,stat,time,wchan:32,comm -p "$pid"
    [ -n "$pid" ] && sudo cat "/proc/$pid/status" | grep -E 'State|Threads|VmRSS'
    echo "== tap $tap in $ns"
    sudo ip netns exec "$ns" ip -s link show "$tap"
    echo "== neighbours"
    sudo ip netns exec "$ns" ip neigh
    echo "== ping $ip"
    sudo ip netns exec "$ns" ping -c3 -W1 "$ip"
    echo "== host"
    uname -r
    grep -m1 'model name' /proc/cpuinfo
    sudo dmesg | tail -30
  } > "$dest/state.txt" 2>&1
  # The host's side: meda reaches the guest from the host through the
  # netns veth, not from inside the netns as the monitor does.
  local nsip vh
  nsip=$(jq -r .netns_ip "$vm_dir/netns.json" 2>/dev/null)
  vh=$(jq -r .veth_host "$vm_dir/netns.json" 2>/dev/null)
  {
    echo "== host route to $nsip"; ip route get "$nsip"
    echo "== host ping $nsip"; ping -c2 -W1 "$nsip"
    echo "== host link $vh"; ip -s link show "$vh"; ip addr show "$vh"
    echo "== host neighbours"; ip neigh show dev "$vh"
    echo "== netns addrs/routes"; sudo ip netns exec "$ns" ip addr; sudo ip netns exec "$ns" ip route
    echo "== sysctl"; sysctl net.ipv4.ip_forward net.ipv4.conf.all.rp_filter "net.ipv4.conf.$vh.rp_filter" 2>&1
    echo "== docker"; systemctl show docker -p ActiveState -p ActiveEnterTimestamp 2>&1
    echo "== offloads"; sudo ip netns exec "$ns" ethtool -k "$tap" 2>&1 | grep -E 'offload|checksum|segmentation' | grep -v fixed
    echo "== ssh -v from host, with a capture on the tap"
    sudo ip netns exec "$ns" timeout 20 tcpdump -nni "$tap" -s 200 -w "$dest/tap.pcap" tcp port 22 >/dev/null 2>&1 &
    local cap=$!
    sleep 1
    timeout 15 ssh -v -i "$HOME/.meda/ssh/id_ed25519" -o IdentitiesOnly=yes -o BatchMode=yes \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 \
      "cirun@$nsip" true 2>&1 | grep -v 'Reading configuration\|Applying options'
    echo "ssh exit ${PIPESTATUS[0]}"
    sudo kill -INT "$cap" 2>/dev/null; sleep 1
    echo "== capture on tap (host -> guest via DNAT)"
    sudo tcpdump -nnr "$dest/tap.pcap" -tt 2>&1 | head -60
    echo "== ssh -v from inside the netns straight to $ip (no NAT)"
    sudo ip netns exec "$ns" timeout 15 ssh -v -i "$HOME/.meda/ssh/id_ed25519" -o IdentitiesOnly=yes \
      -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 \
      "cirun@$ip" true 2>&1 | grep -v 'Reading configuration\|Applying options'
    echo "ssh exit ${PIPESTATUS[0]}"
  } > "$dest/host-net.txt" 2>&1
  sudo iptables-save > "$dest/iptables-save.txt" 2>&1
  sudo nft list ruleset > "$dest/nft-ruleset.txt" 2>&1
  # Same counters 5 s later: is the guest sending anything at all?
  sleep 5
  { echo "== 5 s later"; [ -n "$pid" ] && ps -L -o tid,stat,time,comm -p "$pid"; sudo ip netns exec "$ns" ip -s link show "$tap"; } >> "$dest/state.txt" 2>&1
}

echo "host: $(uname -r) $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2)" | tee "$OUT/host.txt"

# Logs of every template dir, for a run that failed before any restore.
collect_templates() {
  local dest=$1
  for d in "$MEDA_VM_DIR"/__tpl_*; do
    [ -d "$d" ] || continue
    mkdir -p "$dest/$(basename "$d")"
    for f in ch.log ch.err start.sh pid tapdev subnet; do
      [ -f "$d/$f" ] && sudo cp "$d/$f" "$dest/$(basename "$d")/" 2>/dev/null
    done
    if [ -f "$d/snapshot/state.json" ]; then
      cp "$d/snapshot/state.json" "$dest/$(basename "$d")/"
      python3 -I "$SOAK_DIR/queue_state.py" "$d/snapshot" > "$dest/$(basename "$d")/queue-state.txt" 2>&1
    fi
  done
}

# The runner user's ACL on /dev/kvm (set once by the workflow) has been
# seen disappearing mid-job. Record when, with the device node's inode
# and change time, then put it back so the soak can go on.
kvm_check() {
  if ! getfacl -p /dev/kvm 2>/dev/null | grep -q "^user:$USER:rw"; then
    echo "$(date -u +%FT%T.%N) kvm ACL missing before $1: $(stat -c 'inode=%i ctime=%z mode=%A owner=%U:%G' /dev/kvm)" | tee -a "$OUT/kvm-acl.log"
    sudo setfacl -m "u:$USER:rw" /dev/kvm
  fi
}
sudo nft list ruleset > "$OUT/nft-start.txt" 2>&1
systemctl show docker -p ActiveState -p ActiveEnterTimestamp > "$OUT/docker-start.txt" 2>&1
echo "$(date -u +%FT%T.%N) start: $(stat -c 'inode=%i ctime=%z mode=%A owner=%U:%G' /dev/kvm)" > "$OUT/kvm-acl.log"

fails=0
total=0
for round in $(seq "$ROUNDS"); do
  # A fresh image, so a fresh template, each round: the first restore
  # after a build is one of the cases seen failing.
  IMAGE="soak-image-$round"
  sudo nft list ruleset > "$OUT/nft-round-$round.txt" 2>&1
  ip route > "$OUT/routes-round-$round.txt" 2>&1
  "$MEDA" create-image "$IMAGE" --json > "$OUT/create-image-$round.json" 2> "$OUT/create-image-$round.err" || exit 1
  for i in $(seq "$PER_ROUND"); do
    vm="r${round}-${i}"
    vm_dir="$MEDA_VM_DIR/$vm"
    kvm_check "$vm"
    t0=$(now)
    monitor "$vm_dir" "$t0" "$OUT/$vm.monitor" &
    mon=$!
    RUST_LOG=meda=info timeout 120 "$MEDA" run "$IMAGE:latest" --name "$vm" --json \
      > "$OUT/$vm.out" 2> "$OUT/$vm.meda.log"
    rc=$?
    run_s=$(since "$t0")
    # A run that failed fast never got a guest to watch.
    if [ "$rc" -ne 0 ] && [ "${run_s%.*}" -lt 10 ]; then
      kill "$mon" 2>/dev/null
      printf -- '-\t-\t-\n' > "$OUT/$vm.monitor"
      collect_templates "$OUT/fail-$vm-templates"
    fi
    state=$(sudo "$MEDA_ASSET_DIR/ch-remote" --api-socket "$vm_dir/api.sock" info 2>/dev/null | jq -r .state 2>/dev/null)
    wait "$mon" 2>/dev/null
    IFS=$'\t' read -r ping tcp banner < "$OUT/$vm.monitor"
    total=$((total + 1))
    if [ "$rc" -eq 0 ]; then
      result=ok
      # Keep the first good restore's logs of each round for comparison.
      [ "$i" -le 2 ] && collect "$vm" "$vm_dir" "$OUT/ok-$vm"
      [ "$i" -eq 1 ] && collect_templates "$OUT/ok-$vm-templates"
    else
      result=FAIL
      fails=$((fails + 1))
      collect "$vm" "$vm_dir" "$OUT/fail-$vm"
      collect_templates "$OUT/fail-$vm-templates"
    fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$round" "$i" "$vm" "$result" "$run_s" \
      "$ping" "$tcp" "$banner" "${state:--}" | tee -a "$RESULTS"
    "$MEDA" delete "$vm" --json >/dev/null 2>&1
  done
  # Free this round's template and image (a 3 GB disk copy in /dev/shm),
  # except in the last round, which the rebuild check below reuses.
  if [ "$round" -lt "$ROUNDS" ]; then
    for d in "$MEDA_VM_DIR"/__tpl_*; do
      [ -d "$d" ] && "$MEDA" delete "$(basename "$d")" --json >/dev/null 2>&1
    done
    "$MEDA" rmi "$IMAGE" --force --json >/dev/null 2>&1
  fi
done
echo "restores: $total failures: $fails" | tee "$OUT/summary.txt"

# Deleting a template and building it again: seen failing at start.
tpl=$(basename "$(ls -d "$MEDA_VM_DIR"/__tpl_* | head -1)")
"$MEDA" delete "$tpl" --json > "$OUT/rebuild-delete.out" 2>&1
kvm_check rebuild-check
RUST_LOG=meda=info "$MEDA" run "$IMAGE:latest" --name rebuild-check --json > "$OUT/rebuild.out" 2> "$OUT/rebuild.meda.log"
echo "template rebuild after delete: exit $?" | tee -a "$OUT/summary.txt"
collect_templates "$OUT/rebuild-templates"
