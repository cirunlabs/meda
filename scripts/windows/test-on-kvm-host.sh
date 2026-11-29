#!/usr/bin/env bash
# Windows guest test for meda, for a Linux host with KVM.
#
# One command:
#   scripts/windows/test-on-kvm-host.sh [--remove-downloads] [--keep-image]
#
# It builds a Windows Server 2025 Evaluation image (QEMU + OVMF, unattended,
# virtio-win drivers, OpenSSH Server, SAC/EMS, Cloudbase-Init), imports it
# into meda, then boots it through meda and records:
#   - cold boot to SSH-ready, qcow2 overlay root disk
#   - cold boot to SSH-ready, raw root disk
#   - whether snapshot + restore of a running Windows guest works, and the
#     restore-to-SSH time
#   - what Cloudbase-Init did with meda's cidata ISO (user, key, static IP,
#     hostname), image size and memory use
# The answers land in $WORK/results.md (also printed at the end).
# docs/spikes/windows-guest.md lists every question it answers.
#
# Safety: no port is opened on the host. QEMU's user-mode network is
# restricted (restrict=on: the installing guest reaches nothing, not even
# the host), QMP is a unix socket, and there is no VNC or display. Each meda VM
# is reachable only through its own netns at the veth's netns-side IP. The
# trap on exit deletes every VM, netns, tap and iptables rule the run made,
# restores net.ipv4.ip_forward, and removes the host-wide MASQUERADE rule if
# this run added it. Downloads are kept for the next run unless
# --remove-downloads is given.
#
# Needs: x86_64 Linux with /dev/kvm, passwordless sudo (meda needs it for
# netns), ~60 GB free under $WORK, apt packages qemu-system-x86 qemu-utils
# ovmf genisoimage, plus curl, sha256sum, ssh, python3, cargo.
#
# The host must have no tap-* devices (other meda VMs on the host network):
# meda run deletes stopped ones it does not know, and this run uses its own
# VM dir. WORK must be a new dir or one an earlier run made.
#
# Environment overrides: WORK (default ~/.cache/meda-windows-test),
# MEM (4G), CPUS (2), INSTALL_TIMEOUT (7200 s), SSH_TIMEOUT (1800 s).

set -euo pipefail

REMOVE_DOWNLOADS=false
KEEP_IMAGE=false
for arg in "$@"; do
    case "$arg" in
        --remove-downloads) REMOVE_DOWNLOADS=true ;;
        --keep-image) KEEP_IMAGE=true ;;
        -h | --help) sed -n '2,37p' "$0"; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=${WORK:-$HOME/.cache/meda-windows-test}
MEM=${MEM:-4G}
CPUS=${CPUS:-2}
INSTALL_TIMEOUT=${INSTALL_TIMEOUT:-7200}
SSH_TIMEOUT=${SSH_TIMEOUT:-1800}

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

DL="$WORK/downloads"
BUILD="$WORK/build"
DISK="$BUILD/windows.raw"
export MEDA_ASSET_DIR="$WORK/meda/assets"
export MEDA_VM_DIR="$WORK/meda/vms"
MEDA="$REPO/target/release/meda"
KEY="$HOME/.meda/ssh/id_ed25519"
IMAGE=meda-windows-test:latest
IMG_ARGS=(--registry local.test --org example)
RESULTS="$WORK/results.md"
# Cleanup deletes subdirs of $WORK, so $WORK must be a dir this script
# made: new, or holding the marker from an earlier run.
MARKER="$WORK/.meda-windows-test"
if [[ -e "$WORK" && ! -f "$MARKER" ]]; then
    echo "WORK=$WORK exists and was not made by this script; pick a new dir" >&2
    exit 2
fi
mkdir -p "$WORK" && touch "$MARKER"
QEMU_PID=""
TAIL_PID=""

log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
result() { printf '%s\n' "$*" >>"$RESULTS"; log "RESULT: $*"; }
die() { log "ERROR: $*"; result "- ABORTED: $*"; exit 1; }

# --- Cleanup ----------------------------------------------------------------
IPFWD_BEFORE=""
SEEN_NETNS=()
SEEN_VETHS=()
FWD_BEFORE=""
NETNS_BEFORE=""
MASQ_EXISTED=true
LOCK_EXISTED=true
masq_rule=(-t nat POSTROUTING -s 10.99.0.0/16 ! -d 10.99.0.0/16 -j MASQUERADE)

# $TAIL_PID is the sed at the end of a `tail | sed` pipeline; its tail is
# the parent's other child, found by its pipe partner.
stop_tail() {
    if [[ -n "$TAIL_PID" ]]; then
        pkill -P $$ -x tail 2>/dev/null || true
        kill "$TAIL_PID" 2>/dev/null || true
        wait "$TAIL_PID" 2>/dev/null || true
    fi
    TAIL_PID=""
}

# Remember a VM's netns and veth names so cleanup can check they are gone.
remember_netns() { # vm name
    local f="$MEDA_VM_DIR/$1/netns.json"
    [[ -f "$f" ]] || return 0
    SEEN_NETNS+=("$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["netns"])' "$f")")
    SEEN_VETHS+=("$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["veth_host"])' "$f")")
}

cleanup() {
    local rc=$?
    trap '' INT TERM HUP # a second Ctrl-C must not cut cleanup short
    set +e
    log "cleanup: start"
    stop_tail
    if [[ -n "$QEMU_PID" ]] && kill -0 "$QEMU_PID" 2>/dev/null; then
        log "cleanup: stopping QEMU $QEMU_PID"
        kill "$QEMU_PID"; wait "$QEMU_PID" 2>/dev/null
    fi
    if [[ -d "$MEDA_VM_DIR" && -x "$MEDA" ]]; then
        for dir in "$MEDA_VM_DIR"/*/; do
            [[ -d "$dir" ]] || continue
            local name; name=$(basename "$dir")
            remember_netns "$name"
            log "cleanup: meda delete $name"
            "$MEDA" --json delete "$name" >/dev/null || log "cleanup: delete $name failed"
        done
    fi
    # Verify nothing meda made for this run is left behind: every netns and
    # veth any VM of this run had (taps live inside the netns), and the
    # host's FORWARD rules and netns list against their state before the run.
    local leaks=0 ns v
    for ns in "${SEEN_NETNS[@]}"; do
        if ip netns list | awk '{print $1}' | grep -qx "$ns"; then log "LEAK: netns $ns"; leaks=1; fi
    done
    for v in "${SEEN_VETHS[@]}"; do
        if ip link show "$v" >/dev/null 2>&1; then log "LEAK: veth $v"; leaks=1; fi
    done
    if [[ -n "$FWD_BEFORE" ]]; then
        local extra
        extra=$(comm -13 <(echo "$FWD_BEFORE") <(sudo iptables -S FORWARD | sort))
        [[ -z "$extra" ]] || { log "LEAK: FORWARD rules added by this run: $extra"; leaks=1; }
        extra=$(comm -13 <(echo "$NETNS_BEFORE") <(ip netns list | awk '{print $1}' | sort))
        [[ -z "$extra" ]] || { log "LEAK: netns added by this run: $extra"; leaks=1; }
    fi
    if pgrep -f -- "$MEDA_VM_DIR" >/dev/null; then
        log "LEAK: processes still using $MEDA_VM_DIR: $(pgrep -af -- "$MEDA_VM_DIR")"
        leaks=1
    fi
    # Host-wide state meda's netns bootstrap sets: undo it if this run set it.
    if [[ "$MASQ_EXISTED" == false ]] && sudo iptables -w -C "${masq_rule[@]}" 2>/dev/null; then
        if ! ip netns list | grep -q '^meda-'; then
            log "cleanup: removing host MASQUERADE rule this run added"
            sudo iptables -w -D "${masq_rule[@]}"
        else
            log "cleanup: other meda netns exist; keeping the shared MASQUERADE rule"
        fi
    fi
    if [[ -n "$IPFWD_BEFORE" ]]; then sudo sysctl -qw "net.ipv4.ip_forward=$IPFWD_BEFORE"; fi
    if [[ "$LOCK_EXISTED" == false ]]; then sudo rm -f /var/run/meda-bootstrap.lock; fi
    # meda's isolated state dir for this run (image store, VM dirs); never
    # while a process still uses it.
    if [[ -d "$WORK/meda" ]] && ! pgrep -f -- "$MEDA_VM_DIR" >/dev/null; then
        sudo rm -rf --one-file-system -- "$WORK/meda"
    fi
    if [[ "$KEEP_IMAGE" == false ]]; then rm -rf -- "$BUILD"; fi
    if [[ "$REMOVE_DOWNLOADS" == true ]]; then rm -rf -- "$DL"; fi
    if [[ -f "$RESULTS" ]]; then
        [[ $leaks -eq 0 ]] && result "- Cleanup: no netns, tap or iptables leaks" || result "- Cleanup: LEAKS found, see log above"
        echo; echo "===== $RESULTS ====="; cat "$RESULTS"
    fi
    log "cleanup: done (exit $rc)"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# --- Preflight --------------------------------------------------------------
preflight() {
    [[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die "/dev/kvm missing or not usable by $(id -un)"
    grep -qwE 'vmx|svm' /proc/cpuinfo || die "CPU exposes no vmx/svm flag"
    sudo -n true 2>/dev/null || die "passwordless sudo is required (meda uses it for netns)"
    local t
    for t in qemu-system-x86_64 qemu-img genisoimage curl sha256sum openssl iconv base64 ssh python3 cargo git ip iptables pgrep comm; do
        command -v "$t" >/dev/null || die "missing tool: $t (apt: qemu-system-x86 qemu-utils ovmf genisoimage)"
    done
    OVMF_CODE=""
    for f in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd; do [[ -f $f ]] && { OVMF_CODE=$f; break; }; done
    OVMF_VARS=""
    for f in /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd; do [[ -f $f ]] && { OVMF_VARS=$f; break; }; done
    [[ -n "$OVMF_CODE" && -n "$OVMF_VARS" ]] || die "OVMF firmware not found (apt install ovmf)"
    mkdir -p "$DL" "$BUILD" "$MEDA_VM_DIR" "$MEDA_ASSET_DIR"
    local free_gb; free_gb=$(df -BG --output=avail "$WORK" | tail -1 | tr -dc 0-9)
    ((free_gb >= 60)) || die "need 60 GB free under $WORK, have ${free_gb} GB"
    # Every `meda run` deletes host tap-* devices that are down and not
    # named in its VM dir. This run uses its own VM dir, so taps of the
    # operator's own stopped meda VMs would look orphaned and be deleted.
    if ip -o link show | awk -F': ' '{print $2}' | grep -q '^tap-'; then
        die "host has tap-* devices (other meda VMs); meda run would delete the stopped ones. Run on a host without them."
    fi
    FWD_BEFORE=$(sudo iptables -S FORWARD | sort)
    NETNS_BEFORE=$(ip netns list | awk '{print $1}' | sort)
    IPFWD_BEFORE=$(sysctl -n net.ipv4.ip_forward)
    sudo iptables -w -C "${masq_rule[@]}" 2>/dev/null || MASQ_EXISTED=false
    [[ -e /var/run/meda-bootstrap.lock ]] || LOCK_EXISTED=false
    : >"$RESULTS"
    {
        echo "# meda Windows guest test, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo
        echo "- Host: $(uname -r), $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs), $(nproc) CPUs"
        echo "- meda: $(git -C "$REPO" rev-parse --short HEAD), VM size: $CPUS vCPU, $MEM"
    } >>"$RESULTS"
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

# --- Build the Windows image ------------------------------------------------
build_image() {
    if [[ -f "$DISK.done" ]]; then log "reusing built image $DISK"; return; fi
    fetch "$WIN_ISO_URL" "$WIN_ISO_SHA256" "$DL/windows-server-2025-eval.iso"
    fetch "$VIRTIO_URL" "$VIRTIO_SHA256" "$DL/virtio-win.iso"
    fetch "$CBI_URL" "$CBI_SHA256" "$DL/CloudbaseInitSetup_x64.msi"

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
    cp "$OVMF_VARS" "$BUILD/OVMF_VARS.fd"
    local serial="$BUILD/install-serial.log" qmp="$BUILD/qmp.sock"
    : >"$serial"; rm -f "$qmp"
    mkdir -p "$BUILD/screens"

    log "QEMU install starting (serial log: $serial, screenshots: $BUILD/screens)"
    local t0=$SECONDS
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp "$CPUS" -m 4096 \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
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
        grep -q 'meda-setup: FAILED' "$serial" && die "meda-setup.ps1 failed: $(grep 'meda-setup: FAILED' "$serial")"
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
}

# --- Boot through meda ------------------------------------------------------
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

# meda run --json; the summary is the last stdout line.
meda_run() { # name extra-args...
    local name=$1; shift
    "$MEDA" --json run "$IMAGE" "${IMG_ARGS[@]}" --name "$name" --memory "$MEM" --cpus "$CPUS" "$@" | tail -n 1
}

json_field() { python3 -I -c 'import json,sys; print(json.loads(sys.argv[1])[sys.argv[2]])' "$1" "$2"; }

stream_serial() { # vm name
    local f="$MEDA_VM_DIR/$1/ch.log"
    tail --pid=$$ -n +1 -F "$f" 2>/dev/null | sed -u "s/^/[$1 serial] /" &
    TAIL_PID=$!
}

# Inspect a booted guest: user, admin rights, static IP, hostname,
# Cloudbase-Init log, exposed ports.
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
        "outbound=" + (Test-NetConnection -ComputerName 1.1.1.1 -Port 443 -WarningAction SilentlyContinue).TcpTestSucceeded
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
    echo "  - $label Cloudbase-Init plugin lines and errors: $WORK/$label-cloudbase-init.txt (copied below)" >>"$RESULTS"
    printf '%s\n' "$cbi" | sed 's/^/    > /' >>"$RESULTS"
    # From the host: only port 22 should answer on the guest's netns IP.
    local p open=""
    for p in 22 135 445 3389 5985 5986; do
        if timeout 3 bash -c "</dev/tcp/$host/$p" 2>/dev/null; then open+="$p "; fi
    done
    result "  - $label ports answering from the host on $host: ${open:-none}"
    local pid; pid=$(cat "$MEDA_VM_DIR/$name/pid" 2>/dev/null)
    if [[ -n "$pid" ]]; then
        result "  - $label cloud-hypervisor RSS on the host: $(( $(sudo ps -o rss= -p "$pid" 2>/dev/null || echo 0) / 1024 )) MiB"
    fi
}

cold_boot() { # label disk-format
    local label=$1 fmt=$2 name="w-$1"
    log "cold boot ($label, --disk-format $fmt)"
    local t0=$SECONDS out host ssh_s
    if ! out=$(meda_run "$name" --disk-format "$fmt"); then
        result "- Cold boot $label: FAIL, meda run errored (see output above; serial: $MEDA_VM_DIR/$name/ch.log)"
        return
    fi
    host=$(json_field "$out" host)
    remember_netns "$name"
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
    "$MEDA" --json delete "$name" >/dev/null || true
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
    local tpl
    for tpl in "$MEDA_VM_DIR"/__tpl_*; do [[ -d "$tpl" ]] && remember_netns "$(basename "$tpl")"; done
    remember_netns w-snap1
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
        remember_netns w-snap2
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

main() {
    preflight
    log "building meda (release)"
    (cd "$REPO" && CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} cargo build --release --quiet)
    build_image
    result "- Image disk: $(du -h --apparent-size "$DISK" | cut -f1) virtual, $(du -h "$DISK" | cut -f1) allocated"
    "$MEDA" --json create-image meda-windows-test --tag latest "${IMG_ARGS[@]}" --from-disk "$DISK" --os windows >/dev/null
    result "- Imported into meda as a windows image"
    {
        echo
        echo "## Results"
    } >>"$RESULTS"
    cold_boot qcow2 qcow2
    cold_boot raw raw
    snapshot_restore
}

main
