#!/usr/bin/env bash
# Windows guest test for meda, safe to run on a host that also runs a live
# meda install. Run as root from a checkout of this repo:
#
#   sudo scripts/windows/test-on-kvm-host.sh [--remove-downloads] [--keep-image]
#
# It builds a Windows Server 2025 Evaluation image (QEMU + OVMF, unattended,
# virtio-win drivers, OpenSSH Server, SAC/EMS, Cloudbase-Init), imports it
# into this checkout's meda, then boots it through meda and records:
#   - cold boot to SSH-ready, qcow2 overlay root disk
#   - cold boot to SSH-ready, raw root disk
#   - interactive mode (--windows-autologon): cirun logged in on the console
#   - whether snapshot + restore of a running Windows guest works, and the
#     restore-to-SSH time
#   - what Cloudbase-Init did with meda's cidata ISO (user, key, static IP,
#     hostname), image size and memory use
# Progress goes to stdout; answers go to $WORK/results.md (printed at the
# end). docs/spikes/windows-guest.md lists every question it answers.
#
# Isolation from the host and any live meda install:
#   - Own meda build (target/release/meda of this checkout), own HOME, meda
#     state, SSH key and downloads, all under $WORK (default
#     /var/lib/meda-windows-test). /root/.meda is never read or written.
#   - Everything after the downloads runs inside a private network
#     namespace (medawin-<random>) with no uplink: meda's taps, veths,
#     iptables rules and sysctls land in that namespace, never on the host.
#     The host's links, bridges and firewall are not listed, changed or
#     deleted.
#   - Per-VM netns names are global. meda runs with MEDA_NETNS_MUST_BE_NEW=1,
#     so it refuses to reuse an existing netns. The script deletes only
#     netns it saw appear during its own meda runs; it hands a VM to
#     `meda delete` only when that VM's netns is one of those.
#   - No port opens anywhere: QEMU's network is restricted (restrict=on),
#     QMP is a unix socket, and there is no VNC or display.
#   - On any exit (including Ctrl-C) it removes its VMs, netns, processes
#     and state, and checks that none is left.
#
# Needs: root, x86_64 with /dev/kvm, ~60 GB free under $WORK, free RAM of
# 2x MEM + 6 GB, internet for the downloads and the cargo build, root's
# PATH with cargo (rustup), and apt packages qemu-system-x86 qemu-utils
# ovmf genisoimage sudo.
#
# Environment: WORK, MEM (4G), CPUS (2), INSTALL_TIMEOUT (7200 s),
# SSH_TIMEOUT (1800 s).

set -euo pipefail

PHASE=outer
if [[ ${1:-} == --inner ]]; then PHASE=inner; shift; fi
REMOVE_DOWNLOADS=${REMOVE_DOWNLOADS:-false}
KEEP_IMAGE=${KEEP_IMAGE:-false}
for arg in "$@"; do
    case "$arg" in
        --remove-downloads) REMOVE_DOWNLOADS=true ;;
        --keep-image) KEEP_IMAGE=true ;;
        -h | --help) sed -n '2,44p' "$0"; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done
export REMOVE_DOWNLOADS KEEP_IMAGE

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
export WORK=${WORK:-/var/lib/meda-windows-test}
export MEM=${MEM:-4G}
export CPUS=${CPUS:-2}
export INSTALL_TIMEOUT=${INSTALL_TIMEOUT:-7200}
export SSH_TIMEOUT=${SSH_TIMEOUT:-1800}

# --- Pinned downloads -------------------------------------------------------
# Neither Microsoft nor virtio-win publishes a sha256 for these ISOs; the
# values were computed from the files served by the official URLs below.
WIN_ISO_URL='https://go.microsoft.com/fwlink/?linkid=2293312&clcid=0x409&culture=en-us&country=us'
WIN_ISO_SHA256='d0ef4502e350e3c6c53c15b1b3020d38a5ded011bf04998e950720ac8579b23d'
WIN_DRV=2k25 # virtio-win driver subdirectory for Windows Server 2025
VIRTIO_URL='https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso'
VIRTIO_SHA256='303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d'
# GitHub release asset; its sha256 matches GitHub's published asset digest.
CBI_URL='https://github.com/cloudbase/cloudbase-init/releases/download/1.1.9/CloudbaseInitSetup_1_1_9_x64.msi'
CBI_SHA256='ffbf80515a7311ed00800276a6af7aab23b41d7acf13e79ce3d2d56844f638f7'
# meda downloads oras at bootstrap without a pin; the namespace has no
# internet, so it is fetched here against oras' published checksums file.
ORAS_URL='https://github.com/oras-project/oras/releases/download/v1.2.3/oras_1.2.3_linux_amd64.tar.gz'
ORAS_SHA256='b4efc97a91f471f323f193ea4b4d63d8ff443ca3aab514151a30751330852827'
# cloud-hypervisor, ch-remote, hypervisor-fw and CLOUDHV.fd: url + sha256
# are read from src/config.rs, the pins meda itself checks.

DL="$WORK/downloads"
BUILD="$WORK/build"
DISK="$BUILD/windows.raw"
export MEDA_ASSET_DIR="$WORK/meda/assets"
export MEDA_VM_DIR="$WORK/meda/vms"
MEDA_HOME="$WORK/home"
MEDA="$REPO/target/release/meda"
KEY="$MEDA_HOME/.meda/ssh/id_ed25519"
IMAGE=meda-windows-test:latest
IMG_ARGS=(--registry local.test --org example)
RESULTS="$WORK/results.md"
OWNED="$WORK/owned-netns.txt" # netns this run created; the only ones it deletes
MARKER="$WORK/.meda-windows-test"

log() { printf '[%s %s] %s\n' "$(date +%H:%M:%S)" "$PHASE" "$*"; }
result() { printf '%s\n' "$*" >>"$RESULTS"; log "RESULT: $*"; }
die() { log "ERROR: $*"; [[ -d "$WORK" ]] && result "- ABORTED: $*"; exit 1; }
netns_names() { ls -1 /var/run/netns 2>/dev/null | sort; }
spec_field() { python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$1" "$2"; }
is_owned() { [[ -f "$OWNED" ]] && grep -qx -- "$1" "$OWNED"; }

# Kill a process only if it is a cloud-hypervisor of this run.
kill_ours() { # pid
    local pid=$1
    [[ -n "$pid" && -r /proc/$pid/cmdline ]] || return 0
    if tr '\0' ' ' </proc/"$pid"/cmdline | grep -q -- "$MEDA_VM_DIR"; then
        kill -TERM "$pid" 2>/dev/null; sleep 2; kill -KILL "$pid" 2>/dev/null
    fi
    return 0
}

###############################################################################
# Outer phase: host network namespace. Preflight, build, downloads, then the
# inner phase inside a private netns, then final cleanup.
###############################################################################
TESTNS="${TESTNS:-}" # set by the outer phase for the inner one

outer_cleanup() {
    local rc=$?
    trap '' INT TERM HUP
    set +e
    log "cleanup: start"
    # The inner phase deletes its VMs. Anything left: processes inside this
    # run's netns, then the netns themselves, never any other.
    local ns
    if [[ -f "$OWNED" ]]; then
        while read -r ns; do
            [[ -n "$ns" && -e /var/run/netns/$ns ]] || continue
            log "cleanup: removing leftover netns $ns (created by this run)"
            ip netns pids "$ns" | xargs -r kill -KILL
            ip netns del "$ns"
        done <"$OWNED"
    fi
    if [[ -n "$TESTNS" && -e /var/run/netns/$TESTNS ]]; then
        ip netns pids "$TESTNS" | xargs -r kill -KILL
        ip netns del "$TESTNS"
    fi
    local leaks=0
    if [[ -f "$OWNED" ]]; then
        while read -r ns; do
            if [[ -n "$ns" && -e /var/run/netns/$ns ]]; then log "LEAK: netns $ns"; leaks=1; fi
        done <"$OWNED"
    fi
    if [[ -n "$TESTNS" && -e /var/run/netns/$TESTNS ]]; then log "LEAK: netns $TESTNS"; leaks=1; fi
    if pgrep -f -- "$WORK/" >/dev/null; then
        log "LEAK: processes still using $WORK: $(pgrep -af -- "$WORK/" | head -5)"
        leaks=1
    fi
    if ((leaks == 0)); then
        rm -rf --one-file-system -- "$WORK/meda" "$MEDA_HOME"
        [[ "$KEEP_IMAGE" == true ]] || rm -rf --one-file-system -- "$BUILD"
        [[ "$REMOVE_DOWNLOADS" == false ]] || rm -rf --one-file-system -- "$DL"
    else
        log "cleanup: leaks found, keeping $WORK for inspection"
    fi
    if [[ -f "$RESULTS" ]]; then
        if ((leaks == 0)); then result "- Cleanup: every VM, netns and process of this run removed"; else result "- Cleanup: LEAKS, see log"; fi
        echo; echo "===== $RESULTS ====="; cat "$RESULTS"
    fi
    log "cleanup: done (exit $rc)"
}

fetch() { # url sha256 dest
    local url=$1 sum=$2 dest=$3
    if [[ -f "$dest" ]] && echo "$sum  $dest" | sha256sum -c --quiet 2>/dev/null; then
        log "have $(basename "$dest") (sha256 ok)"; return
    fi
    log "downloading $(basename "$dest")"
    curl -fL --proto '=https' --tlsv1.2 --retry 3 -o "$dest.part" "$url"
    echo "$sum  $dest.part" | sha256sum -c --quiet || { rm -f "$dest.part"; die "sha256 mismatch for $url"; }
    mv "$dest.part" "$dest"
}

# Pre-install the binaries meda's bootstrap would download, at meda's own
# pins, so nothing needs the network inside the namespace.
seed_meda_assets() {
    local pins name url sum
    pins=$(python3 -I - "$REPO/src/config.rs" <<'PY'
import re, sys
src = open(sys.argv[1]).read()
names = {"FIRMWARE": "hypervisor-fw", "UEFI_FIRMWARE": "CLOUDHV.fd",
         "CLOUD_HYPERVISOR": "cloud-hypervisor", "CH_REMOTE": "ch-remote"}
for const, url, sha in re.findall(r'pub const (\w+): PinnedBinary = PinnedBinary \{\s*url: "([^"]+)",\s*sha256: "([0-9a-f]{64})"', src):
    if const in names:
        print(names[const], url, sha)
PY
)
    [[ $(wc -l <<<"$pins") -eq 4 ]] || die "could not read the 4 binary pins from src/config.rs"
    while read -r name url sum; do
        fetch "$url" "$sum" "$MEDA_ASSET_DIR/$name"
        chmod 0755 "$MEDA_ASSET_DIR/$name"
    done <<<"$pins"
    fetch "$ORAS_URL" "$ORAS_SHA256" "$DL/oras.tar.gz"
    tar -xzf "$DL/oras.tar.gz" -C "$MEDA_ASSET_DIR" oras
    chmod 0755 "$MEDA_ASSET_DIR/oras"
}

outer_main() {
    [[ $EUID -eq 0 ]] || { echo "run as root: sudo $0 $*" >&2; exit 2; }
    # Cleanup deletes subdirs of $WORK, so $WORK must be a dir this script
    # made: new, or holding the marker from an earlier run.
    if [[ -e "$WORK" && ! -f "$MARKER" ]]; then
        echo "WORK=$WORK exists and was not made by this script; pick a new dir" >&2
        exit 2
    fi
    [[ -c /dev/kvm ]] || { echo "/dev/kvm missing" >&2; exit 2; }
    grep -qwE 'vmx|svm' /proc/cpuinfo || { echo "CPU exposes no vmx/svm flag" >&2; exit 2; }
    local t
    for t in qemu-system-x86_64 qemu-img genisoimage curl sha256sum openssl iconv base64 ssh ssh-keygen python3 cargo git ip iptables sudo pgrep tar timeout; do
        command -v "$t" >/dev/null || { echo "missing tool: $t (apt: qemu-system-x86 qemu-utils ovmf genisoimage sudo)" >&2; exit 2; }
    done
    [[ -f /usr/share/OVMF/OVMF_CODE_4M.fd || -f /usr/share/OVMF/OVMF_CODE.fd ]] || { echo "OVMF not found (apt install ovmf)" >&2; exit 2; }
    [[ "$MEM" =~ ^[0-9]+G$ ]] || { echo "MEM must look like 4G" >&2; exit 2; }
    local need_kb=$(( (2 * ${MEM%G} + 6) * 1024 * 1024 )) avail_kb
    avail_kb=$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)
    ((avail_kb >= need_kb)) || { echo "need $((need_kb / 1048576)) GB free RAM, have $((avail_kb / 1048576)) GB" >&2; exit 2; }
    mkdir -p "$WORK" && touch "$MARKER"
    local free_gb; free_gb=$(df -BG --output=avail "$WORK" | tail -1 | tr -dc 0-9)
    ((free_gb >= 60)) || { echo "need 60 GB free under $WORK, have ${free_gb} GB" >&2; exit 2; }
    if pgrep -f -- "$WORK/" >/dev/null; then echo "processes already use $WORK; another run?" >&2; exit 2; fi

    TESTNS="medawin-$(openssl rand -hex 4)"
    [[ ! -e /var/run/netns/$TESTNS ]] || { echo "netns $TESTNS exists; rerun" >&2; exit 2; }

    rm -f "$OWNED"; : >"$OWNED"
    : >"$RESULTS"
    {
        echo "# meda Windows guest test, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo
        echo "- Host: $(uname -r), $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs), $(nproc) CPUs"
        echo "- meda: $(git -C "$REPO" rev-parse --short HEAD), VM size: $CPUS vCPU, $MEM"
    } >>"$RESULTS"
    trap outer_cleanup EXIT
    trap 'exit 130' INT TERM HUP

    log "building meda (release) in $REPO"
    (cd "$REPO" && CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-8} cargo build --release --quiet)
    mkdir -p "$DL" "$BUILD" "$MEDA_ASSET_DIR" "$MEDA_VM_DIR" "$MEDA_HOME"
    if [[ ! -f "$DISK.done" ]]; then
        fetch "$WIN_ISO_URL" "$WIN_ISO_SHA256" "$DL/windows-server-2025-eval.iso"
        fetch "$VIRTIO_URL" "$VIRTIO_SHA256" "$DL/virtio-win.iso"
        fetch "$CBI_URL" "$CBI_SHA256" "$DL/CloudbaseInitSetup_x64.msi"
    fi
    seed_meda_assets

    log "creating private network namespace $TESTNS"
    ip netns add "$TESTNS"
    ip -n "$TESTNS" link set lo up
    local rc=0
    ip netns exec "$TESTNS" env HOME="$MEDA_HOME" MEDA_NETNS_MUST_BE_NEW=1 TESTNS="$TESTNS" \
        "$0" --inner || rc=$?
    log "inner phase exited with $rc"
    return "$rc"
}

###############################################################################
# Inner phase: inside $TESTNS. Image build, meda boots, VM cleanup.
###############################################################################
QEMU_PID=""
TAIL_PID=""

# $TAIL_PID is the sed at the end of a `tail | sed` pipeline; the tail is
# this shell's other child.
stop_tail() {
    if [[ -n "$TAIL_PID" ]]; then
        pkill -P $$ -x tail 2>/dev/null || true
        kill "$TAIL_PID" 2>/dev/null || true
        wait "$TAIL_PID" 2>/dev/null || true
    fi
    TAIL_PID=""
}

# Record netns that appeared during a meda run and belong to one of this
# run's VM dirs. Only these are ever deleted.
claim_new_netns() { # names-before
    local before=$1 dir ns
    for dir in "$MEDA_VM_DIR"/*/; do
        [[ -f "$dir/netns.json" ]] || continue
        ns=$(spec_field "$dir/netns.json" netns)
        is_owned "$ns" && continue
        if [[ -e /var/run/netns/$ns ]] && ! grep -qx -- "$ns" <<<"$before"; then
            echo "$ns" >>"$OWNED"
            log "netns $ns created for $(basename "$dir")"
        fi
    done
}

# Delete one VM of this run. `meda delete` destroys the VM's netns (or
# the one its name hashes to), so it runs only when that netns is ours or
# absent; otherwise the VM's own files and process are removed by hand.
delete_vm() { # name
    local name=$1 dir="$MEDA_VM_DIR/$1" ns=""
    [[ -d "$dir" ]] || return 0
    [[ -f "$dir/netns.json" ]] && ns=$(spec_field "$dir/netns.json" netns)
    if [[ -n "$ns" ]] && { is_owned "$ns" || [[ ! -e /var/run/netns/$ns ]]; }; then
        log "meda delete $name"
        "$MEDA" --json delete "$name" >/dev/null || log "meda delete $name failed"
    else
        log "removing $name by hand (its netns ${ns:-<none>} is not this run's)"
        kill_ours "$(cat "$dir/pid" 2>/dev/null)"
    fi
    rm -rf --one-file-system -- "$dir"
}

inner_cleanup() {
    local rc=$?
    trap '' INT TERM HUP
    set +e
    stop_tail
    if [[ -n "$QEMU_PID" ]] && kill -0 "$QEMU_PID" 2>/dev/null; then
        log "stopping QEMU $QEMU_PID"
        kill "$QEMU_PID"; wait "$QEMU_PID" 2>/dev/null
    fi
    local dir
    for dir in "$MEDA_VM_DIR"/*/; do
        [[ -d "$dir" ]] && delete_vm "$(basename "$dir")"
    done
    exit "$rc"
}

build_image() {
    if [[ -f "$DISK.done" ]]; then log "reusing built image $DISK"; return; fi
    local ovmf_code ovmf_vars f
    for f in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd; do [[ -f $f ]] && { ovmf_code=$f; break; }; done
    for f in /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd; do [[ -f $f ]] && { ovmf_vars=$f; break; }; done

    local cfg="$BUILD/config"
    rm -rf "$cfg"; mkdir -p "$cfg"
    local pw; pw="Aa1!$(openssl rand -hex 16)"
    (umask 077; echo "$pw" >"$BUILD/admin-password")
    sed -e "s/@ADMIN_PASSWORD@/$pw/g" -e "s/@WIN_DRV@/$WIN_DRV/g" "$HERE/autounattend.xml" >"$cfg/autounattend.xml"
    cp "$HERE/meda-setup.ps1" "$HERE/cloudbase-init.conf" "$cfg/"
    cp "$DL/CloudbaseInitSetup_x64.msi" "$cfg/"
    echo "$WIN_DRV" >"$cfg/win-drv.txt"
    genisoimage -quiet -output "$BUILD/config.iso" -volid MEDACFG -joliet -rock "$cfg"
    rm -f "$cfg/autounattend.xml" # holds the password; the ISO copy goes with $BUILD

    rm -f "$DISK"
    qemu-img create -f raw "$DISK" 40G >/dev/null
    cp "$ovmf_vars" "$BUILD/OVMF_VARS.fd"
    local serial="$BUILD/install-serial.log" qmp="$BUILD/qmp.sock"
    : >"$serial"; rm -f "$qmp"
    mkdir -p "$BUILD/screens"

    log "QEMU install starting (serial log: $serial, screenshots: $BUILD/screens)"
    local t0=$SECONDS
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp "$CPUS" -m 4096 \
        -drive if=pflash,format=raw,readonly=on,file="$ovmf_code" \
        -drive if=pflash,format=raw,file="$BUILD/OVMF_VARS.fd" \
        -drive file="$DISK",if=none,id=root,format=raw,cache=unsafe \
        -device virtio-blk-pci,drive=root,disable-legacy=on \
        -drive file="$DL/windows-server-2025-eval.iso",media=cdrom,readonly=on \
        -drive file="$DL/virtio-win.iso",media=cdrom,readonly=on \
        -drive file="$BUILD/config.iso",media=cdrom,readonly=on \
        -netdev user,id=n0,restrict=on -device virtio-net-pci,netdev=n0 \
        -serial file:"$serial" -display none -vga std \
        -qmp unix:"$qmp",server=on,wait=off &
    QEMU_PID=$!
    tail --pid="$QEMU_PID" -n +1 -F "$serial" 2>/dev/null | sed -u 's/^/[install serial] /' &
    TAIL_PID=$!
    for _ in $(seq 50); do [[ -S "$qmp" ]] && break; sleep 0.2; done
    # Get past OVMF's "Press any key to boot from CD or DVD".
    python3 -I "$HERE/qmp.py" "$qmp" press-enter 30 || true
    local last_shot=$SECONDS
    while kill -0 "$QEMU_PID" 2>/dev/null; do
        ((SECONDS - t0 < INSTALL_TIMEOUT)) || die "install did not finish in ${INSTALL_TIMEOUT}s; screenshots in $BUILD/screens"
        if grep -q 'meda-setup: FAILED' "$serial"; then die "meda-setup.ps1 failed: $(grep 'meda-setup: FAILED' "$serial")"; fi
        if ((SECONDS - last_shot >= 60)); then
            python3 -I "$HERE/qmp.py" "$qmp" screendump "$BUILD/screens/$((SECONDS - t0)).ppm" 2>/dev/null || true
            log "install running for $((SECONDS - t0))s"
            last_shot=$SECONDS
        fi
        sleep 5
    done
    wait "$QEMU_PID" || true
    QEMU_PID=""
    stop_tail
    if grep -q 'meda-setup: FAILED' "$serial"; then die "meda-setup.ps1 failed: $(grep 'meda-setup: FAILED' "$serial")"; fi
    grep -q 'meda-setup: sysprep' "$serial" || die "QEMU exited before meda-setup.ps1 reached sysprep"
    touch "$DISK.done"
    result "- Image build: OK in $((SECONDS - t0))s (QEMU install + setup + sysprep)"
    if grep -q 'meda-setup: WARN' "$serial"; then
        result "  - image setup warnings (settings that did not apply):"
        grep 'meda-setup: WARN' "$serial" | tr -d '\r' | sed 's/^/    > /' >>"$RESULTS"
    fi
}

# Run a PowerShell script in the guest. OpenSSH for Windows hands remote
# commands to cmd.exe, which would split a script on its | and newlines,
# so the script travels base64-encoded (UTF-16LE, as -EncodedCommand wants).
ps_cmd() { # host script
    local enc
    enc=$(printf '%s' "$2" | iconv -f UTF-8 -t UTF-16LE | base64 -w0)
    ssh_cmd "$1" powershell -NoProfile -NonInteractive -EncodedCommand "$enc"
}

ssh_cmd() { # host command...
    local host=$1; shift
    ssh -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o ConnectTimeout=5 -o LogLevel=ERROR "cirun@$host" "$@"
}

# Wait until SSH as cirun runs a PowerShell command; prints seconds waited.
wait_ssh() { # host deadline_seconds
    local host=$1 limit=$2 t0=$SECONDS
    while ((SECONDS - t0 < limit)); do
        if ssh_cmd "$host" powershell -NoProfile -Command "exit 0" 2>/dev/null; then
            echo $((SECONDS - t0)); return 0
        fi
        sleep 2
    done
    return 1
}

# meda run --json; the summary is its last stdout line. Claims the netns
# the run created, whether or not it succeeded.
meda_run() { # name extra-args...
    local name=$1; shift
    local before rc=0 out err="$WORK/meda-run-$name.err"
    before=$(netns_names)
    out=$("$MEDA" --json run "$IMAGE" "${IMG_ARGS[@]}" --name "$name" --memory "$MEM" --cpus "$CPUS" "$@" 2>"$err") || rc=$?
    cat "$err" >&2
    # A refused netns belongs to someone else even if it appeared during
    # this run; claim nothing from such a run.
    if grep -q 'forbids reusing it' "$err"; then
        log "meda refused to reuse an existing netns for $name; claiming nothing"
    else
        claim_new_netns "$before"
    fi
    ((rc == 0)) || return "$rc"
    tail -n 1 <<<"$out"
}

json_field() { python3 -I -c 'import json,sys; print(json.loads(sys.argv[1])[sys.argv[2]])' "$1" "$2"; }

stream_serial() { # vm name
    local f="$MEDA_VM_DIR/$1/ch.log"
    tail --pid=$$ -n +1 -F "$f" 2>/dev/null | sed -u "s/^/[$1 serial] /" &
    TAIL_PID=$!
}

# Inspect a booted guest: user, admin rights, static IP, hostname,
# Cloudbase-Init log, exposed ports, memory.
inspect_guest() { # name host label
    local name=$1 host=$2 label=$3 subnet
    subnet=$(cat "$MEDA_VM_DIR/$name/subnet")
    local out
    out=$(ps_cmd "$host" '
        "whoami=" + (whoami)
        "admin=" + ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
        "hostname=" + $env:COMPUTERNAME
        "os=" + (Get-CimInstance Win32_OperatingSystem).Caption
        "ipv4=" + ((Get-NetIPAddress -AddressFamily IPv4 | Where-Object IPAddress -ne "127.0.0.1").IPAddress -join ",")
        "prefixorigin=" + ((Get-NetIPAddress -AddressFamily IPv4 | Where-Object IPAddress -ne "127.0.0.1").PrefixOrigin -join ",")
        "gateway=" + ((Get-NetRoute -DestinationPrefix 0.0.0.0/0 -ErrorAction SilentlyContinue).NextHop -join ",")
        "dns=" + ((Get-DnsClientServerAddress -AddressFamily IPv4 | Where-Object ServerAddresses).ServerAddresses -join ",")
        "freemem_mb=" + [int]((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory / 1024)
        "usedmem_mb=" + [int](((Get-CimInstance Win32_OperatingSystem).TotalVisibleMemorySize - (Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory) / 1024)
        "listening=" + ((Get-NetTCPConnection -State Listen | Where-Object LocalAddress -ne "127.0.0.1" | Select-Object -ExpandProperty LocalPort -Unique | Sort-Object) -join ",")
        "wuauserv=" + (Get-Service wuauserv).StartType
        "uac_admin_prompt=" + (Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System).ConsentPromptBehaviorAdmin
        "oobe_privacy_off=" + (Get-ItemProperty HKLM:\SOFTWARE\Policies\Microsoft\Windows\OOBE -ErrorAction SilentlyContinue).DisablePrivacyExperience
        "wer_ui_off=" + (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting" -ErrorAction SilentlyContinue).DontShowUI
        "power=" + (powercfg /getactivescheme)
        "autologon=" + (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon").AutoAdminLogon
        "autologon_password_set=" + [bool](Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon").DefaultPassword
        "sessions=" + ((quser 2>&1 | Out-String).Trim() -replace "\s+", " ")
    ' 2>&1) || out="ssh command failed: $out"
    printf '%s\n' "$out" | sed "s/^/[$label guest] /"
    {
        echo "  - $label guest facts (expected IP $subnet.2/24, gateway $subnet.1):"
        printf '%s\n' "$out" | tr -d '\r' | sed 's/^/    - /'
    } >>"$RESULTS"
    local cbi
    cbi=$(ps_cmd "$host" \
        'Select-String -Path "C:\Program Files\Cloudbase Solutions\Cloudbase-Init\log\cloudbase-init*.log" -Pattern "ERROR|WARNING|not supported|Executing plugin|Plugin .* execution" | ForEach-Object { $_.Line }' 2>&1 | tr -d '\r' | tail -n 60) || cbi="could not read the Cloudbase-Init log: $cbi"
    printf '%s\n' "$cbi" >"$WORK/$label-cloudbase-init.txt"
    echo "  - $label Cloudbase-Init plugin lines and errors (also in $WORK/$label-cloudbase-init.txt):" >>"$RESULTS"
    printf '%s\n' "$cbi" | sed 's/^/    > /' >>"$RESULTS"
    # From outside the guest: only port 22 should answer on its netns IP.
    local p open=""
    for p in 22 135 445 3389 5985 5986; do
        if timeout 3 bash -c "</dev/tcp/$host/$p" 2>/dev/null; then open+="$p "; fi
    done
    result "  - $label ports answering on $host: ${open:-none}"
    local pid; pid=$(cat "$MEDA_VM_DIR/$name/pid" 2>/dev/null)
    if [[ -n "$pid" ]]; then
        result "  - $label cloud-hypervisor RSS: $(( $(ps -o rss= -p "$pid" 2>/dev/null || echo 0) / 1024 )) MiB"
    fi
}

cold_boot() { # label disk-format [extra meda run args]
    local label=$1 fmt=$2 name="w-$1"
    shift 2
    log "cold boot ($label, --disk-format $fmt $*)"
    local t0=$SECONDS out host ssh_s
    if ! out=$(meda_run "$name" --disk-format "$fmt" "$@"); then
        result "- Cold boot $label: FAIL, meda run errored (see output above; serial: $MEDA_VM_DIR/$name/ch.log)"
        delete_vm "$name"
        return
    fi
    host=$(json_field "$out" host)
    local t_run=$((SECONDS - t0))
    stream_serial "$name"
    if ssh_s=$(wait_ssh "$host" "$SSH_TIMEOUT"); then
        stop_tail
        result "- Cold boot $label: OK, SSH as cirun + PowerShell after $((SECONDS - t0))s (meda run returned in ${t_run}s)"
        { grep -o -- '--disk path=[^ ]*' "$MEDA_VM_DIR/$name/start.sh" || true; } | sed "s/^/  - $label root disk flag: /" >>"$RESULTS"
        inspect_guest "$name" "$host" "$label"
    else
        stop_tail
        result "- Cold boot $label: FAIL, no SSH within ${SSH_TIMEOUT}s; last serial lines:"
        tail -n 30 "$MEDA_VM_DIR/$name/ch.log" 2>/dev/null | sed 's/^/    > /' >>"$RESULTS"
    fi
    delete_vm "$name"
}

snapshot_restore() {
    log "snapshot/restore (MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1)"
    export MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1
    local t0=$SECONDS out host ssh_s
    # First run: cold-boots the hidden template, waits for its sshd,
    # snapshots it, then clones and restores w-snap1.
    if ! out=$(meda_run w-snap1); then
        result "- Snapshot/restore: FAIL, template build or first restore errored (see output above)"
        unset MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT; return
    fi
    host=$(json_field "$out" host)
    result "- Template build + first restore: meda run returned in $((SECONDS - t0))s"
    local snapdir; snapdir=$(ls -d "$MEDA_VM_DIR"/__tpl_*/snapshot 2>/dev/null | head -1)
    [[ -z "$snapdir" ]] || result "  - snapshot size: $(du -sh --apparent-size "$snapdir" | cut -f1) apparent, $(du -sh "$snapdir" | cut -f1) on disk"
    if ssh_s=$(wait_ssh "$host" 300); then
        result "- Restored clone w-snap1: OK, SSH + PowerShell ${ssh_s}s after meda run returned"
        inspect_guest w-snap1 "$host" restored
    else
        result "- Restored clone w-snap1: FAIL, no SSH within 300s after restore; last serial lines:"
        tail -n 30 "$MEDA_VM_DIR/w-snap1/ch.log" 2>/dev/null | sed 's/^/    > /' >>"$RESULTS"
    fi
    # Second run: the template exists, so this is the pure restore path.
    t0=$SECONDS
    if out=$(meda_run w-snap2); then
        host=$(json_field "$out" host)
        local t_run=$((SECONDS - t0))
        if ssh_s=$(wait_ssh "$host" 300); then
            result "- Restore from ready template (w-snap2): OK, meda run ${t_run}s, SSH-ready $((SECONDS - t0))s total"
        else
            result "- Restore from ready template (w-snap2): FAIL, no SSH within 300s"
        fi
    else
        result "- Restore from ready template (w-snap2): FAIL, meda run errored"
    fi
    unset MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT
}

inner_main() {
    [[ -n "${TESTNS:-}" && "$(ip netns identify $$)" == "$TESTNS" ]] || die "inner phase must run inside its private netns"
    trap inner_cleanup EXIT
    trap 'exit 130' INT TERM HUP
    build_image
    result "- Image disk: $(du -h --apparent-size "$DISK" | cut -f1) virtual, $(du -h "$DISK" | cut -f1) allocated"
    "$MEDA" --json create-image meda-windows-test --tag latest "${IMG_ARGS[@]}" --from-disk "$DISK" --os windows >/dev/null
    result "- Imported into meda as a windows image"
    printf '\n## Results\n' >>"$RESULTS"
    cold_boot qcow2 qcow2
    cold_boot raw raw
    # Interactive-mode runner: expect autologon=1, a password set, and a
    # console session for cirun in `sessions=`.
    cold_boot autologon qcow2 --windows-autologon
    snapshot_restore
}

if [[ $PHASE == outer ]]; then outer_main "$@"; else inner_main; fi
