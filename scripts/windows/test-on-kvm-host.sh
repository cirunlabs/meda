#!/usr/bin/env bash
# Windows guest test for meda, safe to run on a host that also runs a live
# meda install. Run as root from a checkout of this repo:
#
#   sudo scripts/windows/test-on-kvm-host.sh [--remove-downloads]
#
# Resume and partial runs:
#   RESUME=1   continue the image build from its last checkpoint
#              (installed, configured, sealed) instead of starting over;
#              each later stage uses the current scripts in this checkout.
#   PHASES=... comma list of build,qcow2,raw,autologon,snapshot (default
#              all). Boot phases import the built image first unless that
#              exact disk is already imported. Example, boots only:
#              RESUME=1 PHASES=qcow2,snapshot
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
# Fail fast: the build fails as soon as neither the serial log nor the
# screen has changed for STALL_SECONDS (90); once meda-setup.ps1 runs (it
# logs every step, and every 10 s during long ones) the serial log alone
# must keep moving. A meda boot fails when CH dies, when there is no serial
# output within BOOT_FIRST_OUTPUT (120 s), when the serial log is quiet
# for BOOT_STALL (120 s), or when SSH does not answer 30 s after the guest
# reports ready. Each failure saves a screenshot (build) and prints the
# last serial lines. Evidence lands in $WORK/evidence/.
#
# Environment: WORK, MEM (4G), CPUS (2), STALL_SECONDS (90),
# BOOT_FIRST_OUTPUT (120), BOOT_STALL (120), INSTALL_BUDGET (3600 s until
# meda-setup.ps1 starts), SETUP_BUDGET (1800 s for meda-setup.ps1 and
# sysprep), SSH_TIMEOUT (900 s per boot).

set -euo pipefail

PHASE=outer
if [[ ${1:-} == --inner ]]; then PHASE=inner; shift; fi
REMOVE_DOWNLOADS=${REMOVE_DOWNLOADS:-false}

for arg in "$@"; do
    case "$arg" in
        --remove-downloads) REMOVE_DOWNLOADS=true ;;
        -h | --help) sed -n '2,64p' "$0"; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done
export REMOVE_DOWNLOADS

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
export WORK=${WORK:-/var/lib/meda-windows-test}
export MEM=${MEM:-4G}
export CPUS=${CPUS:-2}
export STALL_SECONDS=${STALL_SECONDS:-90}
export BOOT_FIRST_OUTPUT=${BOOT_FIRST_OUTPUT:-120}
export BOOT_STALL=${BOOT_STALL:-120}
export INSTALL_BUDGET=${INSTALL_BUDGET:-3600}
export SETUP_BUDGET=${SETUP_BUDGET:-1800}
export SSH_TIMEOUT=${SSH_TIMEOUT:-900}
export RESUME=${RESUME:-0}
export PHASES=${PHASES:-build,qcow2,raw,autologon,snapshot}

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
# PortableGit (Git for Windows); the sha256 matches GitHub's asset digest
# and the checksum table in the release notes.
GIT_URL='https://github.com/git-for-windows/git/releases/download/v2.56.1.windows.1/PortableGit-2.56.1-64-bit.7z.exe'
GIT_SHA256='9dd04a608ceb5f6ab32a73709e0ecb159d211da71b697c45ff81f6dd0c6b49c7'
# PowerShell 7 (release zip); matches GitHub's asset digest and the
# release's hashes.sha256 file.
PWSH_URL='https://github.com/PowerShell/PowerShell/releases/download/v7.7.0/PowerShell-7.7.0-win-x64.zip'
PWSH_SHA256='7c74e03b20a75b59715847439d046a6214b1863ee79b187872980f139bb4a05f'
# zstd; upstream publishes no checksum for the Windows zip (only for the
# source tarballs) and the release predates GitHub's asset digests, so the
# sha256 was computed from the file GitHub serves.
ZSTD_URL='https://github.com/facebook/zstd/releases/download/v1.5.7/zstd-v1.5.7-win64.zip'
ZSTD_SHA256='acb4e8111511749dc7a3ebedca9b04190e37a17afeb73f55d4425dbf0b90fad9'
# curl for Windows (curl.se build 8.23.0_10); matches the sha256 curl.se
# publishes next to the file.
CURL_URL='https://curl.se/windows/dl-8.23.0_10/curl-8.23.0_10-win64-mingw.zip'
CURL_SHA256='7157104332c15c80edba0359446584cb317c63f4c3cf5e569b76ecad5aa0e197'
# Go for the runner tool cache; sha256 from go.dev's download index.
GO_VERSION=1.26.11
GO_URL="https://go.dev/dl/go${GO_VERSION}.windows-amd64.zip"
GO_SHA256='71ae086f0137e665f855a811cc119152b6a783e0bbc1b906e709f46d80141eb0'
# GitHub Actions runner baked into C:\actions-runner; the version the
# provisioner uses. sha256 matches GitHub's asset digest and the SHA in
# the release notes.
RUNNER_VERSION=2.338.2
RUNNER_URL="https://github.com/actions/runner/releases/download/v${RUNNER_VERSION}/actions-runner-win-x64-${RUNNER_VERSION}.zip"
RUNNER_SHA256='a1f17aa987fc8158bc7521d284912267a0d01b7c2c4684b33c86783b5e8221cc'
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
        # VMs go; the build checkpoints, the imported image and meda's
        # binaries stay so the next run can resume (RESUME=1, PHASES=...).
        rm -rf --one-file-system -- "$MEDA_VM_DIR"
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
    # Only what the remaining build stages need (hashing a 6 GB ISO costs
    # seconds on every run).
    if has_phase build; then
        [[ "$RESUME" != 1 ]] || validate_checkpoints
        local fresh=true
        [[ "$RESUME" != 1 ]] || fresh=false
        if $fresh || ! checkpoint_reached installed; then
            fetch "$WIN_ISO_URL" "$WIN_ISO_SHA256" "$DL/windows-server-2025-eval.iso"
        fi
        if $fresh || ! checkpoint_reached configured; then
            fetch "$VIRTIO_URL" "$VIRTIO_SHA256" "$DL/virtio-win.iso"
        fi
        if $fresh || ! checkpoint_reached sealed; then
            fetch "$CBI_URL" "$CBI_SHA256" "$DL/CloudbaseInitSetup_x64.msi"
            fetch "$GIT_URL" "$GIT_SHA256" "$DL/PortableGit-64-bit.7z.exe"
            fetch "$PWSH_URL" "$PWSH_SHA256" "$DL/PowerShell-win-x64.zip"
            fetch "$ZSTD_URL" "$ZSTD_SHA256" "$DL/zstd-win64.zip"
            fetch "$CURL_URL" "$CURL_SHA256" "$DL/curl-win64.zip"
            fetch "$GO_URL" "$GO_SHA256" "$DL/go.zip"
            fetch "$RUNNER_URL" "$RUNNER_SHA256" "$DL/actions-runner.zip"
        fi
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

# Stop the install now and leave the evidence: screenshot (PNG), the last
# serial lines, and the reason in results.md.
install_failed() { # reason
    local reason=$1 ev="$WORK/evidence"
    mkdir -p "$ev"
    if python3 -I "$HERE/qmp.py" "$BUILD/qmp.sock" screendump "$ev/install-failure.ppm" 2>/dev/null; then
        python3 -I "$HERE/qmp.py" - topng "$ev/install-failure.ppm" "$ev/install-failure.png" && rm -f "$ev/install-failure.ppm"
    fi
    cp "${STAGE_SERIAL:-/dev/null}" "$ev/install-serial.log" 2>/dev/null || true
    log "INSTALL FAILED: $reason"
    log "last serial lines:"
    tail -n 30 "${STAGE_SERIAL:-/dev/null}" 2>/dev/null | tr -d '\r' | sed 's/^/    /'
    result "- Image build: FAIL after $((SECONDS - ${INSTALL_T0:-$SECONDS}))s: $reason"
    [[ ! -f "$ev/install-failure.png" ]] || result "  - screenshot: $ev/install-failure.png"
    result "  - serial log: $ev/install-serial.log"
    result "  - resume from the last checkpoint ($(cat "$CHECKPOINT_FILE" 2>/dev/null || echo none)): RESUME=1"
    exit 1
}

# Wait for a meda VM to answer SSH, watching it the whole time. Returns 0
# when SSH as cirun runs PowerShell, and sets BOOT_TIMES to the milestones.
# Returns 1 as soon as the VM is dead, silent or stuck, after printing why.
BOOT_TIMES=""
BOOT_FAIL=""
watch_boot() { # name host budget [restored] [log offset: ignore ch.log before this byte]
    local name=$1 host=$2 budget=$3 restored=${4:-} off=${5:-0} t0=$SECONDS
    local log_f="$MEDA_VM_DIR/$name/ch.log" pid size=$off new_size last_change=$SECONDS
    newlog() { tail -c +$((off + 1)) "$log_f" 2>/dev/null; }
    local first="" cbi="" boot2="" ready="" now
    BOOT_TIMES="" BOOT_FAIL=""
    pid=$(cat "$MEDA_VM_DIR/$name/pid" 2>/dev/null || true)
    while :; do
        now=$((SECONDS - t0))
        if ssh_cmd "$host" powershell -NoProfile -Command "exit 0" 2>/dev/null; then
            BOOT_TIMES="first serial ${first:--}s, Cloudbase-Init first-boot pass ${cbi:--}s, meda-boot after reboot ${boot2:--}s, guest ready ${ready:--}s, SSH ${now}s"
            return 0
        fi
        if [[ -n "$pid" ]] && ! kill -0 "$pid" 2>/dev/null; then BOOT_FAIL="cloud-hypervisor exited"; break; fi
        new_size=$(stat -c %s "$log_f" 2>/dev/null || echo 0)
        if ((new_size != size)); then size=$new_size; last_change=$SECONDS; fi
        if [[ -z "$restored" ]]; then
            [[ -n "$first" || $size -le $off ]] || first=$now
            [[ -n "$cbi" ]] || ! newlog | grep -qai 'cloudbaseinit' || cbi=$now
            [[ -n "$boot2" ]] || ! newlog | grep -qa 'meda-boot: start' || boot2=$now
            [[ -n "$ready" ]] || ! newlog | grep -qa 'meda-boot: ready' || ready=$now
            if newlog | grep -qa 'meda-boot: FAILED'; then BOOT_FAIL="guest reported $(newlog | grep -a 'meda-boot: FAILED' | tail -1 | tr -d '\r')"; break; fi
            if [[ -z "$first" ]] && ((now > BOOT_FIRST_OUTPUT)); then BOOT_FAIL="no serial output within ${BOOT_FIRST_OUTPUT}s"; break; fi
            if [[ -n "$first" ]] && ((SECONDS - last_change > BOOT_STALL)); then BOOT_FAIL="serial quiet for ${BOOT_STALL}s"; break; fi
            if [[ -n "$ready" ]] && ((now - ready > 30)); then BOOT_FAIL="guest reports ready but SSH fails 30s later"; break; fi
        fi
        if ((now > budget)); then BOOT_FAIL="no SSH within ${budget}s"; break; fi
        sleep 2
    done
    log "BOOT FAILED ($name): $BOOT_FAIL; last serial lines:"
    tail -n 40 "$log_f" 2>/dev/null | tr -d '\r' | sed 's/^/    /'
    mkdir -p "$WORK/evidence" && cp "$log_f" "$WORK/evidence/$name-serial.log" 2>/dev/null || true
    return 1
}

# --- Image build, in checkpointed stages -----------------------------------
# Each stage boots QEMU with a fresh config CD (stage.txt + the current
# meda-setup.ps1) and ends with the guest shutting down after a serial
# marker. The disk of a finished stage is never written again: the next
# stage runs on a qcow2 overlay on top of it, so RESUME=1 restarts the
# first unfinished stage from the last good checkpoint in seconds.
#   installed   stage-installed.raw     Windows Setup + first logon
#   configured  stage-configured.qcow2  drivers, sshd, settings, Cloudbase-Init
#   sealed      stage-sealed.qcow2      sysprep generalize
#   done        windows.raw             flattened, what meda imports
CHECKPOINT_FILE="$BUILD/checkpoint"
STAGES=(installed configured sealed done)

# What a checkpoint was built from. A checkpoint whose inputs changed since
# (a fixed script, a new pin) is not reused: RESUME rewinds to the last
# checkpoint whose inputs still match.
stage_inputs() { # installed|configured|sealed
    local ps="$HERE/meda-setup.ps1"
    # Script sections, split at the stage markers (the stage blocks hold
    # here-strings with column-0 braces, so brace matching would not do).
    local p="if (\$stage -eq 'prepare')" c="if (\$stage -eq 'configure')" z="if (\$stage -ne 'seal')"
    section() { awk -v a="$1" -v b="$2" 'index($0, a) == 1 {on = 1} b != "" && index($0, b) == 1 {on = 0} on' "$ps"; }
    {
        cat "$HERE/autounattend.xml"
        echo "$WIN_ISO_SHA256 $VIRTIO_SHA256 $WIN_DRV"
        awk -v a="$p" 'index($0, a) == 1 {exit} {print}' "$ps" # helpers every stage uses
        section "$p" "$c"
        if [[ $1 != installed ]]; then
            section "$c" "$z"
            cat "$HERE/cloudbase-init.conf"
            echo "$CBI_SHA256 $GIT_SHA256 $PWSH_SHA256 $ZSTD_SHA256 $CURL_SHA256 $GO_VERSION $GO_SHA256 $RUNNER_VERSION $RUNNER_SHA256"
        fi
        if [[ $1 == sealed ]]; then
            section "$z" ""
        fi
    } | sha256sum | cut -c1-64
}

record_checkpoint() { # installed|configured|sealed|done
    echo "$1" >"$CHECKPOINT_FILE"
    [[ $1 == done ]] || stage_inputs "$1" >"$BUILD/inputs-$1"
}

# Rewind the checkpoint to the newest stage whose inputs are unchanged.
validate_checkpoints() {
    local st have
    have=$(cat "$CHECKPOINT_FILE" 2>/dev/null || echo none)
    [[ $have != none ]] || return 0
    for st in installed configured sealed; do
        checkpoint_reached "$st" || break
        # Checkpoints from before input tracking have no inputs file. The
        # prepare stage has not changed since then, so an "installed" one
        # is adopted; later ones are rebuilt.
        if [[ $st == installed && ! -f "$BUILD/inputs-$st" ]]; then
            log "adopting checkpoint 'installed' made before input tracking"
            stage_inputs installed >"$BUILD/inputs-installed"
            continue
        fi
        if [[ "$(cat "$BUILD/inputs-$st" 2>/dev/null)" != "$(stage_inputs "$st")" ]]; then
            local prev=none
            [[ $st == configured ]] && prev=installed
            [[ $st == sealed ]] && prev=configured
            log "inputs of checkpoint '$st' changed since it was made: redoing from '$prev'"
            echo "$prev" >"$CHECKPOINT_FILE"
            [[ $prev != none ]] || rm -f "$CHECKPOINT_FILE"
            return 0
        fi
    done
}

checkpoint_reached() { # name
    local have want i
    have=$(cat "$CHECKPOINT_FILE" 2>/dev/null || echo none)
    for i in "${!STAGES[@]}"; do
        [[ ${STAGES[$i]} == "$have" ]] && have=$i
        [[ ${STAGES[$i]} == "$1" ]] && want=$i
    done
    [[ "$have" =~ ^[0-9]+$ ]] && ((have >= want))
}

# Build the config CD for one stage: the latest guest scripts, stage.txt,
# and (for the first stage only) the Windows Setup answer file.
make_config_iso() { # stage
    local stage=$1 cfg="$BUILD/config"
    rm -rf "$cfg"; mkdir -p "$cfg"
    cp "$HERE/meda-setup.ps1" "$HERE/cloudbase-init.conf" "$DL/CloudbaseInitSetup_x64.msi" \
        "$DL/PortableGit-64-bit.7z.exe" "$DL/PowerShell-win-x64.zip" "$DL/zstd-win64.zip" \
        "$DL/curl-win64.zip" "$DL/go.zip" "$DL/actions-runner.zip" "$cfg/"
    echo "$GO_VERSION" >"$cfg/go-version.txt"
    echo "$RUNNER_VERSION" >"$cfg/runner-version.txt"
    echo "$WIN_DRV" >"$cfg/win-drv.txt"
    echo "$stage" >"$cfg/stage.txt"
    if [[ $stage == prepare ]]; then
        local pw; pw="Aa1!$(openssl rand -hex 16)"
        sed -e "s/@ADMIN_PASSWORD@/$pw/g" -e "s/@WIN_DRV@/$WIN_DRV/g" "$HERE/autounattend.xml" >"$cfg/autounattend.xml"
    fi
    genisoimage -quiet -output "$BUILD/config.iso" -volid MEDACFG -joliet -rock "$cfg"
    rm -rf "$cfg" # the answer file holds the one-time build password
}

# Run one build stage under QEMU and watch it. Returns when the guest
# printed $marker and powered off; any failure exits via install_failed.
run_build_stage() { # stage disk disk-format vars marker start-budget stage-budget [extra qemu args]
    local stage=$1 disk=$2 fmt=$3 vars=$4 marker=$5 start_budget=$6 stage_budget=$7
    shift 7
    local serial="$BUILD/serial-$stage.log" qmp="$BUILD/qmp.sock"
    : >"$serial"; rm -f "$qmp"
    mkdir -p "$BUILD/screens"
    make_config_iso "$stage"
    log "build stage $stage starting (serial log: $serial)"
    STAGE_SERIAL=$serial
    local t0=$SECONDS
    INSTALL_T0=$SECONDS
    # Devices match cloud-hypervisor's: modern-only virtio-blk and
    # virtio-net (PCI IDs 1042/1041), so the drivers Windows binds here
    # are the ones it needs under cloud-hypervisor. -nodefaults drops the
    # default VGA/NIC; there is no network at all (restrict=on).
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp "$CPUS" -m 4096 -nodefaults \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
        -drive if=pflash,format=raw,file="$vars" \
        -drive file="$disk",if=none,id=root,format="$fmt",cache=unsafe \
        -device virtio-blk-pci,drive=root,disable-legacy=on \
        "$@" \
        -drive file="$BUILD/config.iso",media=cdrom,readonly=on \
        -netdev user,id=n0,restrict=on -device virtio-net-pci,netdev=n0,disable-legacy=on \
        -vga std -serial file:"$serial" -display none \
        -qmp unix:"$qmp",server=on,wait=off &
    QEMU_PID=$!
    tail --pid="$QEMU_PID" -n +1 -F "$serial" 2>/dev/null | sed -u "s/^/[$stage serial] /" &
    TAIL_PID=$!
    for _ in $(seq 50); do [[ -S "$qmp" ]] && break; sleep 0.2; done
    # Get past OVMF's "Press any key to boot from CD or DVD".
    [[ $stage != prepare ]] || python3 -I "$HERE/qmp.py" "$qmp" press-enter 30 || true
    # Watchdog. Before meda-setup.ps1 starts there is no serial output, so
    # the screen (setup progress, spinners) counts as progress too; after
    # that the serial log alone must move (it logs at least every 10 s).
    local last_change=$SECONDS last_report=$SECONDS size=0 new_size hash="" new_hash
    local setup_start="" shot="$BUILD/screens/now.ppm"
    while kill -0 "$QEMU_PID" 2>/dev/null; do
        if grep -qa 'meda-setup: FAILED' "$serial"; then
            install_failed "stage $stage: $(grep -a 'meda-setup: FAILED' "$serial" | tail -1 | tr -d '\r')"
        fi
        new_size=$(stat -c %s "$serial")
        if ((new_size != size)); then size=$new_size; last_change=$SECONDS; fi
        if [[ -z "$setup_start" ]] && grep -qa 'meda-setup: start' "$serial"; then
            setup_start=$SECONDS
            result "  - stage $stage: guest script started after $((SECONDS - t0))s"
        fi
        if [[ -z "$setup_start" ]]; then
            if python3 -I "$HERE/qmp.py" "$qmp" screendump "$shot" 2>/dev/null; then
                new_hash=$(sha256sum "$shot" | cut -c1-64)
                if [[ "$new_hash" != "$hash" ]]; then hash=$new_hash; last_change=$SECONDS; fi
            fi
            ((SECONDS - t0 < start_budget)) || install_failed "stage $stage: guest script did not start within ${start_budget}s"
        else
            ((SECONDS - setup_start < stage_budget)) || install_failed "stage $stage: not finished within ${stage_budget}s"
        fi
        if ((SECONDS - last_change > STALL_SECONDS)); then
            if [[ -z "$setup_start" ]]; then
                install_failed "stage $stage: no serial output and no screen change for ${STALL_SECONDS}s (a dialog waiting for input?)"
            else
                install_failed "stage $stage: meda-setup.ps1 went quiet for ${STALL_SECONDS}s (it logs at least every 10 s)"
            fi
        fi
        if ((SECONDS - last_report >= 30)); then
            log "stage $stage: $((SECONDS - t0))s, last change $((SECONDS - last_change))s ago"
            last_report=$SECONDS
        fi
        sleep 5
    done
    wait "$QEMU_PID" || true
    QEMU_PID=""
    stop_tail
    if grep -qa 'meda-setup: FAILED' "$serial"; then
        install_failed "stage $stage: $(grep -a 'meda-setup: FAILED' "$serial" | tail -1 | tr -d '\r')"
    fi
    grep -qa "meda-setup: $marker" "$serial" || install_failed "stage $stage: QEMU exited without the '$marker' marker"
    if grep -qa 'meda-setup: WARN' "$serial"; then
        result "  - stage $stage warnings (settings that did not apply):"
        grep -a 'meda-setup: WARN' "$serial" | tr -d '\r' | sed 's/^/    > /' >>"$RESULTS"
    fi
    result "- Build stage $stage: OK in $((SECONDS - t0))s"
}

build_image() {
    OVMF_CODE="" OVMF_VARS=""
    local f
    for f in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd; do [[ -f $f ]] && { OVMF_CODE=$f; break; }; done
    for f in /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd; do [[ -f $f ]] && { OVMF_VARS=$f; break; }; done
    if [[ "${RESUME:-0}" == 1 ]]; then
        validate_checkpoints
        log "RESUME=1: resuming after checkpoint '$(cat "$CHECKPOINT_FILE" 2>/dev/null || echo none)'"
    else
        log "fresh build (set RESUME=1 to continue from the last checkpoint)"
        rm -rf --one-file-system -- "$BUILD"
        mkdir -p "$BUILD"
    fi
    if checkpoint_reached done; then log "image $DISK is built"; return; fi

    if ! checkpoint_reached installed; then
        rm -f "$BUILD/stage-installed.raw"
        qemu-img create -f raw "$BUILD/stage-installed.raw" 40G >/dev/null
        cp "$OVMF_VARS" "$BUILD/vars-work.fd"
        run_build_stage prepare "$BUILD/stage-installed.raw" raw "$BUILD/vars-work.fd" \
            'checkpoint: installed' "$INSTALL_BUDGET" 300 \
            -drive file="$DL/windows-server-2025-eval.iso",media=cdrom,readonly=on \
            -drive file="$DL/virtio-win.iso",media=cdrom,readonly=on
        mv "$BUILD/vars-work.fd" "$BUILD/vars-installed.fd"
        record_checkpoint installed
    fi
    if ! checkpoint_reached configured; then
        rm -f "$BUILD/stage-configured.qcow2"
        qemu-img create -q -f qcow2 -b "$BUILD/stage-installed.raw" -F raw "$BUILD/stage-configured.qcow2"
        cp "$BUILD/vars-installed.fd" "$BUILD/vars-work.fd"
        run_build_stage configure "$BUILD/stage-configured.qcow2" qcow2 "$BUILD/vars-work.fd" \
            'checkpoint: configured' 300 "$SETUP_BUDGET" \
            -drive file="$DL/virtio-win.iso",media=cdrom,readonly=on
        mv "$BUILD/vars-work.fd" "$BUILD/vars-configured.fd"
        record_checkpoint configured
    fi
    if ! checkpoint_reached sealed; then
        rm -f "$BUILD/stage-sealed.qcow2"
        qemu-img create -q -f qcow2 -b "$BUILD/stage-configured.qcow2" -F qcow2 "$BUILD/stage-sealed.qcow2"
        cp "$BUILD/vars-configured.fd" "$BUILD/vars-work.fd"
        run_build_stage seal "$BUILD/stage-sealed.qcow2" qcow2 "$BUILD/vars-work.fd" \
            'sysprep: resealed' 300 1200
        rm -f "$BUILD/vars-work.fd"
        record_checkpoint sealed
    fi
    log "flattening the sealed image into $DISK"
    local t0=$SECONDS
    rm -f "$DISK"
    qemu-img convert -O raw "$BUILD/stage-sealed.qcow2" "$DISK"
    record_checkpoint done
    result "- Flattened to raw in $((SECONDS - t0))s"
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
    printf '%s\n' "$out"
}

# meda prints pretty (multi-line) JSON from inner steps before the run
# summary; take the last JSON object in the output.
json_field() { python3 -I -c '
import json, sys
text, key = sys.argv[1], sys.argv[2]
dec, obj, i = json.JSONDecoder(), None, 0
while True:
    j = text.find("{", i)
    if j < 0: break
    try:
        obj, end = dec.raw_decode(text, j); i = end
    except ValueError:
        i = j + 1
if obj is None: sys.exit("no JSON object in meda output")
print(obj[key])' "$1" "$2"; }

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
        "utc_epoch=" + [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        "powershell=" + $PSVersionTable.PSVersion
        "tar=" + ((tar.exe --version 2>&1 | Select-Object -First 1) -join "")
        "git=" + ((git --version 2>&1) -join "")
        "pwsh=" + ((pwsh -NoProfile -Command "`$PSVersionTable.PSVersion.ToString()" 2>&1) -join "")
        "tool_cache=" + [Environment]::GetEnvironmentVariable("RUNNER_TOOL_CACHE", "Machine")
        "go_cached=" + ((Get-ChildItem "C:\hostedtoolcache\windows\go" -Filter *.complete -Recurse -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName }) -join ",")
        "defender_realtime=" + (Get-MpComputerStatus -ErrorAction SilentlyContinue).RealTimeProtectionEnabled
        "runner=" + (Get-Content C:\actions-runner\.meda-runner-version -ErrorAction SilentlyContinue) + " config.cmd=" + (Test-Path C:\actions-runner\config.cmd)
        "w32time=" + (Get-Service W32Time).Status
        "curl=" + (Get-Command curl.exe).Source + " " + ((curl.exe --version 2>&1 | Select-Object -First 1) -join "")
        "zstd=" + ((zstd -V 2>&1) -join "")
        "gnu_tar=" + (Test-Path "C:\Program Files\Git\usr\bin\tar.exe")
        "agent_toolsdirectory=" + [Environment]::GetEnvironmentVariable("AGENT_TOOLSDIRECTORY", "Machine")
        "autologon_count=" + ((Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon").AutoLogonCount)
    ' 2>&1) || out="ssh command failed: $out"
    printf '%s\n' "$out" | sed "s/^/[$label guest] /"
    # Guest clock against the host's: a restored clone wakes up with the
    # template's time, and nothing in the guest corrects it (no NTP).
    local g_epoch
    g_epoch=$(printf '%s\n' "$out" | tr -d '\r' | sed -n 's/^utc_epoch=//p')
    if [[ "$g_epoch" =~ ^[0-9]+$ ]]; then
        result "  - $label guest clock: $((g_epoch - $(date +%s)))s off the host"
    fi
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

# Run a PowerShell script read from stdin, for scripts holding a secret:
# nothing of it appears on a command line on the host or in the guest.
ps_stdin() { # host  (script on stdin)
    ssh -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o ConnectTimeout=5 -o LogLevel=ERROR "cirun@$1" powershell -NoProfile -NonInteractive -Command -
}

# What a cache miss costs actions/setup-go: unzipping Go. Timed with Windows
# PowerShell 5.1's Expand-Archive (what @actions/tool-cache falls back to)
# and with pwsh's ZipFile (what it uses when pwsh is on PATH), under the
# image's Defender settings. A cache hit skips both.
unzip_bench() { # host
    local host=$1 out
    log "unzip benchmark: go${GO_VERSION} zip, Expand-Archive vs pwsh"
    if ! scp -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o LogLevel=ERROR "$DL/go.zip" "cirun@$host:C:/Windows/Temp/meda-bench-go.zip"; then
        result "  - unzip benchmark: FAIL, could not copy the Go zip into the guest"
        return
    fi
    out=$(ps_cmd "$host" '
        $zip = "C:\Windows\Temp\meda-bench-go.zip"
        Remove-Item -Recurse -Force C:\Windows\Temp\b5, C:\Windows\Temp\b7 -ErrorAction SilentlyContinue
        $t = Measure-Command { Expand-Archive -LiteralPath $zip -DestinationPath C:\Windows\Temp\b5 -Force }
        "expand_archive_s=" + [int]$t.TotalSeconds
        $t = Measure-Command { pwsh -NoProfile -Command { param($z, $d) [IO.Compression.ZipFile]::ExtractToDirectory($z, $d, $true) } -args $zip, "C:\Windows\Temp\b7" }
        "pwsh_zipfile_s=" + [int]$t.TotalSeconds
        Remove-Item -Recurse -Force C:\Windows\Temp\b5, C:\Windows\Temp\b7, $zip -ErrorAction SilentlyContinue
    ' 2>&1 | tr -d '\r') || out="benchmark failed: $out"
    result "  - unzip benchmark (go${GO_VERSION}): $(echo $out)"
}

# The provisioning flow for interactive runners: set a password and the
# Winlogon auto-logon values at run time, reboot, and expect cirun logged
# in on the console.
console_check() { # name host
    local name=$1 host=$2 t0 pw sessions
    log "console check: auto-logon set at run time, then reboot"
    pw="$(openssl rand -hex 12)Aa1"
    local off; off=$(stat -c %s "$MEDA_VM_DIR/$name/ch.log" 2>/dev/null || echo 0)
    # ssh exits non-zero when the reboot drops the session; that is fine.
    ps_stdin "$host" >/dev/null 2>&1 <<EOF || true
\$ErrorActionPreference = 'Stop'
Set-LocalUser -Name cirun -Password (ConvertTo-SecureString '$pw' -AsPlainText -Force)
\$w = 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon'
Set-ItemProperty \$w AutoAdminLogon '1'
Set-ItemProperty \$w DefaultUserName 'cirun'
Set-ItemProperty \$w DefaultDomainName '.'
Set-ItemProperty \$w DefaultPassword '$pw'
Restart-Computer -Force
EOF
    pw=""
    t0=$SECONDS
    # Wait for the reboot to take SSH down, then for the guest to come back.
    while ((SECONDS - t0 < 60)) && ssh_cmd "$host" powershell -NoProfile -Command "exit 0" 2>/dev/null; do sleep 2; done
    if ! watch_boot "$name" "$host" 300 "" "$off"; then
        result "  - console check: FAIL, guest did not come back after the reboot: $BOOT_FAIL"
        return
    fi
    local back=$((SECONDS - t0))
    # The session can appear a few seconds after sshd.
    for _ in $(seq 15); do
        sessions=$(ssh_cmd "$host" quser 2>&1 | tr -d '\r' | tr -s ' ' || true)
        grep -qi 'cirun.*console.*active' <<<"$sessions" && break
        sleep 2
    done
    if grep -qi 'cirun.*console.*active' <<<"$sessions"; then
        result "  - console check: OK, reboot to SSH ${back}s, cirun logged in on the console"
    else
        result "  - console check: FAIL, no active console session for cirun after reboot (quser: $(echo $sessions))"
    fi
}

# --windows-autologon reboots the guest once, 30 s after Cloudbase-Init
# applied it. Wait for that reboot and the guest's return.
autologon_reboot() { # name host
    local name=$1 host=$2 t0=$SECONDS off
    off=$(stat -c %s "$MEDA_VM_DIR/$name/ch.log" 2>/dev/null || echo 0)
    while ssh_cmd "$host" powershell -NoProfile -Command "exit 0" 2>/dev/null; do
        if ((SECONDS - t0 > 120)); then
            result "  - autologon: FAIL, the auto-logon reboot did not happen within 120s"
            return 1
        fi
        sleep 2
    done
    if ! watch_boot "$name" "$host" 300 "" "$off"; then
        result "  - autologon: FAIL, guest did not come back after the auto-logon reboot: $BOOT_FAIL"
        return 1
    fi
    result "  - autologon: rebooted and back on SSH $((SECONDS - t0))s after the first SSH"
}

cold_boot() { # label disk-format [extra meda run args]
    local label=$1 fmt=$2 name="w-$1"
    shift 2
    log "cold boot ($label, --disk-format $fmt $*)"
    local t0=$SECONDS out host
    if ! out=$(meda_run "$name" --disk-format "$fmt" "$@"); then
        result "- Cold boot $label: FAIL, meda run errored (see output above; serial: $MEDA_VM_DIR/$name/ch.log)"
        delete_vm "$name"
        return
    fi
    host=$(json_field "$out" host)
    local t_run=$((SECONDS - t0))
    stream_serial "$name"
    if watch_boot "$name" "$host" "$SSH_TIMEOUT"; then
        stop_tail
        result "- Cold boot $label: OK, SSH as cirun + PowerShell after $((SECONDS - t0))s (meda run returned in ${t_run}s)"
        result "  - $label boot timeline: $BOOT_TIMES"
        { grep -o -- '--disk path=[^ ]*' "$MEDA_VM_DIR/$name/start.sh" || true; } | sed "s/^/  - $label root disk flag: /" >>"$RESULTS"
        if [[ $label == autologon ]] && ! autologon_reboot "$name" "$host"; then
            delete_vm "$name"
            return
        fi
        inspect_guest "$name" "$host" "$label"
        [[ $label != qcow2 ]] || unzip_bench "$host"
        [[ $label != qcow2 ]] || console_check "$name" "$host"
    else
        stop_tail
        result "- Cold boot $label: FAIL after $((SECONDS - t0))s: $BOOT_FAIL; last serial lines:"
        tail -n 30 "$MEDA_VM_DIR/$name/ch.log" 2>/dev/null | sed 's/^/    > /' >>"$RESULTS"
    fi
    delete_vm "$name"
}

snapshot_restore() {
    log "snapshot/restore (MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1)"
    export MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1
    local t0=$SECONDS out host
    # First run: cold-boots the hidden template, waits for its sshd,
    # snapshots it, then clones and restores w-snap1. meda blocks for all of
    # that, so it runs in the background while the template is watched.
    local outf="$WORK/meda-run-w-snap1.out" mpid tpl="" tpl_pid="" size=0 new_size last_change=$SECONDS why=""
    meda_run w-snap1 >"$outf" &
    mpid=$!
    while kill -0 "$mpid" 2>/dev/null; do
        [[ -n "$tpl" ]] || tpl=$(ls -d "$MEDA_VM_DIR"/__tpl_* 2>/dev/null | head -1)
        if [[ -n "$tpl" ]]; then
            [[ -n "$tpl_pid" ]] || tpl_pid=$(cat "$tpl/pid" 2>/dev/null || true)
            new_size=$(stat -c %s "$tpl/ch.log" 2>/dev/null || echo 0)
            if ((new_size != size)); then size=$new_size; last_change=$SECONDS; fi
            # Once snapshotted, the template is stopped on purpose.
            if [[ ! -d "$tpl/snapshot" ]]; then
                if [[ -n "$tpl_pid" ]] && ! kill -0 "$tpl_pid" 2>/dev/null; then why="template cloud-hypervisor exited"; fi
                if ((size == 0 && SECONDS - t0 > BOOT_FIRST_OUTPUT)); then why="template: no serial output within ${BOOT_FIRST_OUTPUT}s"; fi
                if ((size > 0 && SECONDS - last_change > BOOT_STALL)); then why="template serial quiet for ${BOOT_STALL}s"; fi
            fi
        fi
        ((SECONDS - t0 < SSH_TIMEOUT + 300)) || why="template build + restore took over $((SSH_TIMEOUT + 300))s"
        if [[ -n "$why" ]]; then
            kill "$mpid" 2>/dev/null || true
            wait "$mpid" 2>/dev/null || true
            log "SNAPSHOT FAILED: $why; last template serial lines:"
            tail -n 40 "$tpl/ch.log" 2>/dev/null | tr -d '\r' | sed 's/^/    /'
            result "- Snapshot/restore: FAIL after $((SECONDS - t0))s: $why"
            unset MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT; return
        fi
        sleep 2
    done
    if ! wait "$mpid" || ! out=$(cat "$outf") || [[ -z "$out" ]]; then
        result "- Snapshot/restore: FAIL, template build or first restore errored (see output above)"
        unset MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT; return
    fi
    host=$(json_field "$out" host)
    result "- Template build + first restore: meda run returned in $((SECONDS - t0))s"
    local snapdir; snapdir=$(ls -d "$MEDA_VM_DIR"/__tpl_*/snapshot 2>/dev/null | head -1)
    [[ -z "$snapdir" ]] || result "  - snapshot size: $(du -sh --apparent-size "$snapdir" | cut -f1) apparent, $(du -sh "$snapdir" | cut -f1) on disk"
    local t1=$SECONDS
    if watch_boot w-snap1 "$host" 60 restored; then
        result "- Restored clone w-snap1: OK, SSH + PowerShell $((SECONDS - t1))s after meda run returned"
        inspect_guest w-snap1 "$host" restored
    else
        result "- Restored clone w-snap1: FAIL: $BOOT_FAIL; last serial lines:"
        tail -n 30 "$MEDA_VM_DIR/w-snap1/ch.log" 2>/dev/null | sed 's/^/    > /' >>"$RESULTS"
    fi
    # Second run: the template exists, so this is the pure restore path.
    t0=$SECONDS
    if out=$(meda_run w-snap2); then
        host=$(json_field "$out" host)
        local t_run=$((SECONDS - t0))
        if watch_boot w-snap2 "$host" 60 restored; then
            result "- Restore from ready template (w-snap2): OK, meda run ${t_run}s, SSH-ready $((SECONDS - t0))s total"
        else
            result "- Restore from ready template (w-snap2): FAIL: $BOOT_FAIL"
        fi
    else
        result "- Restore from ready template (w-snap2): FAIL, meda run errored"
    fi
    unset MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT
}

# Import the built image into this run's meda store, unless the same disk
# (size and mtime) was imported already.
import_image() {
    local stamp="$MEDA_ASSET_DIR/imported-windows.stamp" now
    now=$(stat -c '%s %Y' "$DISK")
    if [[ -f "$stamp" && "$(cat "$stamp")" == "$now" ]]; then
        log "image already imported"
        return
    fi
    local t0=$SECONDS
    "$MEDA" --json create-image meda-windows-test --tag latest "${IMG_ARGS[@]}" --from-disk "$DISK" --os windows >/dev/null
    echo "$now" >"$stamp"
    result "- Imported into meda as a windows image in $((SECONDS - t0))s"
}

has_phase() { [[ ",$PHASES," == *",$1,"* ]]; }

inner_main() {
    [[ -n "${TESTNS:-}" && "$(ip netns identify $$)" == "$TESTNS" ]] || die "inner phase must run inside its private netns"
    trap inner_cleanup EXIT
    trap 'exit 130' INT TERM HUP
    log "phases: $PHASES"
    if has_phase build; then build_image; fi
    checkpoint_reached done || die "no built image at $DISK (run the build phase, or RESUME=1 to finish it)"
    result "- Image disk: $(du -h --apparent-size "$DISK" | cut -f1) virtual, $(du -h "$DISK" | cut -f1) allocated"
    if has_phase qcow2 || has_phase raw || has_phase autologon || has_phase snapshot; then
        import_image
    fi
    printf '\n## Results\n' >>"$RESULTS"
    if has_phase qcow2; then cold_boot qcow2 qcow2; fi
    if has_phase raw; then cold_boot raw raw; fi
    # Interactive-mode runner: expect autologon=1, a password set, and a
    # console session for cirun in `sessions=`.
    if has_phase autologon; then cold_boot autologon qcow2 --windows-autologon; fi
    if has_phase snapshot; then snapshot_restore; fi
}

if [[ $PHASE == outer ]]; then outer_main "$@"; else inner_main; fi
