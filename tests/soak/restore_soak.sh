#!/bin/bash
# Restore soak: build ROUNDS templates (one fresh image each) and restore
# PER_ROUND VMs from each. `meda run` fails when the restored guest never
# answers SSH, so every failure is a restore that hung. Keeps the logs of
# every failure: the guest serial log and cloud-hypervisor logs of the VM
# and of its template, and the template snapshot's disk queue indexes.
# Exits non-zero if any restore failed.
#
# Usage: restore_soak.sh <out-dir>
# Env:   MEDA (binary), ROUNDS, PER_ROUND, MEDA_ASSET_DIR / MEDA_VM_DIR.

set -uo pipefail

OUT="${1:?usage: restore_soak.sh <out-dir>}"
MEDA="${MEDA:-meda}"
ROUNDS="${ROUNDS:-12}"
PER_ROUND="${PER_ROUND:-2}"
SOAK_DIR="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$OUT"
RESULTS="$OUT/results.tsv"
printf 'round\tvm\tresult\tseconds\n' > "$RESULTS"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.1f", b - a }'; }

# Logs of one VM dir, plus its snapshot's disk queue indexes.
keep() {
  local src=$1 dest=$2
  mkdir -p "$dest"
  for f in ch.log ch.err start.sh; do
    [ -f "$src/$f" ] && sudo cp "$src/$f" "$dest/" 2>/dev/null
  done
  if [ -f "$src/snapshot/state.json" ]; then
    python3 -I "$SOAK_DIR/queue_state.py" "$src/snapshot" > "$dest/queue-state.txt" 2>&1
  fi
}

# On GitHub runners the runner user's ACL on /dev/kvm disappears after a
# VM exits; put it back before each VM so the soak measures restores.
kvm_acl() {
  getfacl -p /dev/kvm 2>/dev/null | grep -q "^user:$USER:rw" || sudo setfacl -m "u:$USER:rw" /dev/kvm
}

echo "host: $(uname -r) $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2)" | tee "$OUT/host.txt"
fails=0
total=0
for round in $(seq "$ROUNDS"); do
  image="soak-image-$round"
  "$MEDA" create-image "$image" --json > "$OUT/create-image-$round.log" 2>&1 || exit 1
  for i in $(seq "$PER_ROUND"); do
    vm="r$round-$i"
    kvm_acl
    t0=$(now)
    RUST_LOG=meda=info timeout 180 "$MEDA" run "$image:latest" --name "$vm" --json \
      > "$OUT/$vm.log" 2>&1
    rc=$?
    total=$((total + 1))
    result=ok
    if [ "$rc" -ne 0 ]; then
      result=FAIL
      fails=$((fails + 1))
      keep "$MEDA_VM_DIR/$vm" "$OUT/fail-$vm"
      for t in "$MEDA_VM_DIR"/__tpl_*; do
        [ -d "$t" ] && keep "$t" "$OUT/fail-$vm/template"
      done
      cp "$OUT/$vm.log" "$OUT/fail-$vm/meda.log"
    fi
    printf '%s\t%s\t%s\t%s\n' "$round" "$vm" "$result" "$(since "$t0")" | tee -a "$RESULTS"
    "$MEDA" delete "$vm" --json >/dev/null 2>&1
  done
  # One template per round: drop it with its image.
  for t in "$MEDA_VM_DIR"/__tpl_*; do
    [ -d "$t" ] && "$MEDA" delete "$(basename "$t")" --json >/dev/null 2>&1
  done
  "$MEDA" rmi "$image" --force --json >/dev/null 2>&1
done
echo "restores: $total failures: $fails" | tee "$OUT/summary.txt"
[ "$fails" -eq 0 ]
