# Spike: Windows guests on meda

Status: the code is written and unit-tested, but no Windows guest has been
booted yet. The machine where it was written has no KVM: a libkrun microVM
with no `/dev/kvm` and no `vmx`/`svm` CPU flag. Every answer below needs one
run of `scripts/windows/test-on-kvm-host.sh` on a Linux KVM host.

## How to get the answers

As root, from a checkout, on an x86_64 KVM host with ~60 GB free under
`/var/lib`, 2x `MEM` + 6 GB free RAM, internet, cargo in root's PATH, and
the apt packages `qemu-system-x86 qemu-utils ovmf genisoimage sudo`:

```bash
sudo scripts/windows/test-on-kvm-host.sh
```

It is safe next to a live meda install. It uses its own meda build, HOME,
SSH key and state under `/var/lib/meda-windows-test`, and runs everything
after the downloads inside a private network namespace with no uplink. So
meda's taps, veths, iptables rules and sysctls never touch the host. Per-VM
netns names are global, so meda runs with `MEDA_NETNS_MUST_BE_NEW=1` and
refuses to reuse one. The script deletes only netns it watched appear
during its own runs. Outside its work dir it touches only those netns
entries and meda's shared `flock` file `/var/run/meda-bootstrap.lock`.

It writes `/var/lib/meda-windows-test/results.md` and prints it at the end.
Expect about an hour: roughly 7 GB of downloads, a 20 to 40 minute
unattended install, then three boots.

Untested: nested `ip netns add` / `ip netns exec` from inside the private
namespace. If meda's netns setup fails there, the first `meda run` reports
it and the script cleans up.

## What the script answers

Each line of `results.md` maps to one question:

| # | Question | How the script answers it | Result line |
|---|---|---|---|
| 1 | Does Windows Server 2025 boot under the cloud-hypervisor meda pins (v51.2) with CLOUDHV.fd and `kvm_hyperv=on`? | `meda run` on the imported image and wait for SSH | `Cold boot qcow2: OK/FAIL` |
| 2a | Does it boot from a qcow2 overlay with a raw backing file, using meda's exact `--disk path=rootfs.qcow2,image_type=qcow2,backing_files=on`? | Cold boot with `--disk-format qcow2`; the disk flag is copied from start.sh | `Cold boot qcow2`, `qcow2 root disk flag` |
| 2b | Does it boot from a raw disk (`image_type=raw`)? | Cold boot with `--disk-format raw` | `Cold boot raw` |
| 3 | Does `ch-remote snapshot` + `cloud-hypervisor --restore` work for a running Windows guest, and is the restored guest usable? | With `MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1`, `meda run` builds the hidden template (cold boot, SSH wait, snapshot), clones it and restores the clone; then SSH and the same guest checks | `Template build + first restore`, `Restored clone w-snap1`, `restored guest facts` |
| 3b | Restore time vs cold boot time | A second `meda run` with the template ready: time to SSH-ready | `Restore from ready template (w-snap2)` vs `Cold boot qcow2` |
| 4 | Does the guest work behind a tap in a per-VM netns, the way meda sets it up? Which static IP method works? | Every boot goes through meda's own netns code. The guest reports its IPv4 address, PrefixOrigin (Manual = static), gateway, DNS and outbound TCP to 1.1.1.1:443 | `guest facts: ipv4=, prefixorigin=, gateway=, outbound=` |
| 5 | Does Cloudbase-Init read meda's NoCloud `cidata` ISO? Which parts work? | Over SSH: `whoami`, Administrator check, hostname, IP; plus the plugin and error lines of the Cloudbase-Init log | `whoami=`, `admin=`, `hostname=`, `Cloudbase-Init plugin lines` |
| 6 | SSH in as `cirun` with a key and run PowerShell | Every SSH check is `ssh -i ~/.meda/ssh/id_ed25519 cirun@<netns ip> powershell -NoProfile -Command ...` | `SSH as cirun + PowerShell after Ns` |
| 7 | Cold boot time to SSH-ready, disk image size, memory needed | Timed from `meda run` to the first successful PowerShell command; `du` of the image; memory used inside the guest | `Cold boot ...`, `Image disk:`, `usedmem_mb=` |
| S | Is sshd the only exposed service? | From the host, TCP connects to the guest's netns IP on 22, 135, 445, 3389, 5985 and 5986 | `ports answering from the host` (expect `22`) |
| C | Does cleanup leave anything behind? | After `meda delete`, checks for this run's netns, veths and FORWARD rules; removes the host MASQUERADE rule and restores `ip_forward` if this run changed them | `Cleanup: no netns, tap or iptables leaks` |

Not answered by the script: whether a plain (non-overlay) qcow2 boots,
since meda never makes one. Also boot with less than `MEM` (default 4G);
rerun with `MEM=2G` to check that.

## Predicted failures, step by step

Each step below was walked against cloud-hypervisor v51.2's
`docs/windows.md`, Cloudbase-Init 1.1.9's source, its installer's
`Unattend.xml` and Windows Server sysprep behaviour. Every step has a
serial marker and a time budget. A stuck step fails within about 90 s,
with a screenshot (build) and the last serial lines in
`$WORK/evidence/`. `RESUME=1` then restarts from the last checkpoint.

| Step | What can break | Handling |
|---|---|---|
| Windows Setup (stage prepare) | A setup or OOBE dialog waits for input | Screen and serial watched: no change for 90 s fails with a screenshot. Budget `INSTALL_BUDGET` until the guest script starts |
| Drivers (configure) | QEMU's devices differ from cloud-hypervisor's, so Windows lacks the right driver on the CH device | QEMU now uses modern-only virtio-blk and virtio-net (PCI 1042/1041), the same IDs cloud-hypervisor exposes; viostor, NetKVM, viorng, vioserial and Balloon from `2k25\amd64` |
| sshd firewall | The OpenSSH rule may cover only Domain/Private; a meda VM's network is Public | Rule set to `-Profile Any` |
| Long guest steps | Hang without output | `Wait-Step`: progress every 10 s, budget, non-zero exit fails |
| sysprep (seal) | Usage dialog (unquoted path), exit 0 without shutdown, errors only in `setuperr.log` | Quoted path, `/quiet /quit`, `setuperr.log` watched, `ImageState` polled to `IMAGE_STATE_GENERALIZE_RESEAL_TO_OOBE`, then `Stop-Computer`. Marker `sysprep: resealed` |
| First boot OOBE | Server asks for an Administrator password, or shows region and privacy pages; there is no screen under cloud-hypervisor | meda's own sysprep answer file: every OOBE skip, plus a random Administrator password that is never stored. The `CurrentVersion\OOBE` and privacy registry values are set too |
| Specialize pass | Cloudbase-Init must run before the first logon | The same RunSynchronous command as Cloudbase-Init's installer (`&& exit 1` asks Windows for a reboot); its log goes to COM1 |
| Boot under cloud-hypervisor | Address space above 39 bits | meda passes `max_phys_bits=39` for Windows (guide: "tested to support at least 39-bit") |
| Boot under cloud-hypervisor | Firmware, boot entry | `--firmware CLOUDHV.fd`, pinned. CH keeps no UEFI variables, so boot relies on the fallback `\EFI\Boot\bootx64.efi` that Windows Setup writes (unverified) |
| Seed ISO | Attached as a virtio-blk disk, not a CD-ROM | Cloudbase-Init's raw-disk scan reads ISO9660 from any disk (`osconfigdrive/windows.py`). An offline disk (Server SAN policy) is still read raw (unverified). The watchdog's timeline shows whether Cloudbase-Init ran |
| Static IP | NetworkConfigPlugin needs the adapter by MAC; DHCP never answers | netplan v2 with `match.macaddress`; if the plugin fails in specialize it is not marked done, so the service retries at boot. `meda-boot` reports the IP on serial |
| Keys | sshd ignores `administrators_authorized_keys` with a loose ACL | `icacls /inheritance:r`, SYSTEM and Administrators only, by SID |
| SSH ready | sshd up but the key or IP missing | `meda-boot: ready` only when sshd runs, the key exists and Cloudbase-Init finished; SSH must answer 30 s later |
| Clock | Restored clones keep the template's time; there is no NTP in the test netns | Measured: `guest clock: Ns off the host`. Timezone and RTC are both UTC. Not fixed |
| Snapshot/restore | Hyper-V enlightenment state across restore is not covered by cloud-hypervisor's docs | Template watched while meda builds it; the restored clone must answer SSH within 60 s |
| NIC under cloud-hypervisor | NetKVM Code 43 ("miniport has detected an internal error") with offloads on (seen on a real host) | meda starts Windows VMs with `offload_tso=off,offload_ufo=off,offload_csum=off` |
| Two first-boot Cloudbase-Init runs | The specialize run and the service overlapped and raced (seen on a real host) | Disjoint plugins: specialize sets only the hostname; the service applies network config and user-data. `--windows-autologon` therefore reboots once, 30 s after user-data ran |
| sysprep arguments | Windows PowerShell 5.1 mangles quotes inside an `-ArgumentList` array (seen on a real host) | One plain argument string, answer file at a path without spaces (checked) |
| CI tools | Git missing or off PATH; tar.exe or PowerShell 5.1 absent | PortableGit 2.56.1 pinned by sha256 and extracted to `C:\Program Files\Git`, then `git --version` and GNU tar checked; the configure stage fails if tar.exe or PowerShell 5.1 is missing. Each boot reports all three versions |
| setup-go speed | Each job downloads Go and unzips it with Windows PowerShell 5.1 while Defender scans every file (minutes, seen on a real host) | Go pre-seeded in the runner tool cache (`C:\hostedtoolcache\windows`), PowerShell 7 on PATH, Defender real-time off plus CI path exclusions. The qcow2 boot times both unzip methods |
| AutoLogonCount | The build's one-time autologon leaves AutoLogonCount=0, and Winlogon then ignores AutoAdminLogon (seen on a real host) | Removed before sysprep (checked), and deleted again by user-data |
| Hostname | Renaming the machine while Cloudbase-Init's service created the user broke user creation (seen on a real host) | No run sets the hostname; specialize only extends the volume |
| Console auto-logon | Winlogon drops AutoAdminLogon (expired or changed password), a banner, Ctrl+Alt+Del or sconfig holds the console | Passwords never expire, no banner, DisableCAD, no idle lock, sconfig off. The test sets the Winlogon values at run time, reboots, and requires `cirun` active on the console (`quser`) |
| Checkpoint reuse | A checkpoint built from older scripts or pins | Each checkpoint records a hash of its inputs (its section of meda-setup.ps1, the answer file, configs, pins). On `RESUME=1` a mismatch rewinds to the last matching checkpoint |
| Import | Hashing a 40 GB sparse disk takes time | Done once per built disk; later runs skip it (size + mtime stamp) |

## What the image gives a provisioner

For a provisioner that configures GitHub Actions runners over SSH:

| Item | Where | Notes |
|---|---|---|
| Actions runner 2.338.2 | `C:\actions-runner` (the release zip extracted; `config.cmd`, `run.cmd`, `bin\Runner.Listener.exe`) | `C:\actions-runner\.meda-runner-version` holds `2.338.2`. A provisioner whose runner version matches can skip the download and run `config.cmd` there. All users may write the directory |
| Tool cache | `C:\hostedtoolcache\windows`, `RUNNER_TOOL_CACHE` and `AGENT_TOOLSDIRECTORY` set machine-wide (as on GitHub's images) | Go 1.26.11 seeded (`go\1.26.11\x64` plus `x64.complete`) |
| Shells and tools | Windows PowerShell 5.1, PowerShell 7.7.0, PortableGit 2.56.1 (GNU tar in `usr\bin`), zstd 1.5.7, curl 8.23.0 (first on PATH), tar.exe | Machine PATH: `curl\bin` first, then the system entries, then `Git\cmd`, `PowerShell\7`, `zstd` |
| User | `cirun`, Administrators, meda's key in `administrators_authorized_keys` | Password random and unknown; set one at provision time for auto-logon |
| Auto-logon | Set `AutoAdminLogon`, `DefaultUserName`, `DefaultPassword`, reboot | AutoLogonCount is removed in the image and again by user-data |
| Clock | NTP every 60 s with unlimited correction | A restored clone keeps the template's time until the first poll |

## Pinned inputs

| Input | Version | sha256 | Note |
|---|---|---|---|
| cloud-hypervisor | v51.2 static | `74db277a...36fd` | already pinned in `src/config.rs` |
| CLOUDHV.fd | edk2 `ch-a54f262b09` | `0624c06c5d07cb8efe38806890ce7076c41c0902f2fcd5b2376f107033e3222b` | the build cloud-hypervisor v51.2's CI uses (`scripts/test-util.sh` at v51.2). No upstream checksum; computed from the release asset. Pinned in `src/config.rs` |
| Windows Server 2025 Evaluation, en-US x64 | 26100.1742 (`go.microsoft.com/fwlink/?linkid=2293312`) | `d0ef4502e350e3c6c53c15b1b3020d38a5ded011bf04998e950720ac8579b23d` | Microsoft publishes no sha256 that I could reach (the evaluation center returned 403). Computed from the file the fwlink serves (6,014,152,704 bytes) |
| virtio-win | 0.1.302-1 | `303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d` | no sha256 published (only md5 for RPMs). Computed from the fedorapeople file (877,373,440 bytes). Has `2k25\amd64` dirs for viostor, NetKVM, viorng, vioserial, Balloon |
| Cloudbase-Init | 1.1.9 x64 MSI (GitHub release) | `ffbf80515a7311ed00800276a6af7aab23b41d7acf13e79ce3d2d56844f638f7` | matches GitHub's asset digest. `cloudbase.it` "stable" still redirects to 1.1.8 |
| QEMU, OVMF | distro apt packages | apt-verified | QEMU is used only to install Windows |

Server 2025 was picked over 2022 because Cloud Hypervisor's guide lists it
as tested and it ships OpenSSH Server installed (the setup script still
falls back to `Add-WindowsCapability`). The build installs Server Core
(image index 1), which is smaller and faster than Desktop Experience.

## What meda assumed that breaks for Windows, and what changed

| Assumption | Where it was | Change (branch `windows-guest`) |
|---|---|---|
| Every guest boots `--kernel hypervisor-fw` | start scripts in `src/vm.rs` and `src/image.rs` | `GuestOs::boot_flags` (`src/guest.rs`) builds firmware and `--cpus` flags in one place. Windows gets `--firmware CLOUDHV.fd` and `kvm_hyperv=on` |
| Every image is Ubuntu | `src/image.rs` writes `os: ubuntu` | `os` metadata key and VM dir `os` file. Missing or non-`windows` means Linux. `create-image --from-disk --os windows` imports a disk |
| Root disk is always a qcow2 overlay | `util::disk_flags` | `DiskFormat` (qcow2 default, `--disk-format raw`) |
| cloud-init user-data (hashed `passwd`, `sudo`, `/bin/bash`) and netplan with `ens4`, `accept-ra`, `link-local` | `src/vm.rs`, `src/image.rs`, `src/network.rs` | `GuestOs::default_user_data` / `network_config`: Cloudbase-Init cloud-config and a netplan v2 subset |
| A key in the user's `authorized_keys` lets them in | default user-data | OpenSSH for Windows reads only `C:\ProgramData\ssh\administrators_authorized_keys` for administrators; user-data writes it and fixes its ACL |
| Snapshot/restore is safe for every guest without devices | `run_instant_core` | `fast_path_blocker`: Windows cold-boots unless `MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1`; `meda snapshot` refuses Windows VMs without it |
| The cold path can use a host-scoped tap with host iptables rules | `run_from_local` | Windows VMs cold-boot inside their own netns (`vm::netns_start_script`), the same path `meda create` uses |
| sshd is up within 120 s, at `<subnet>.2` | `wait_template_ssh` | per-OS timeout, 900 s for Windows (estimate); probes the routable IP (netns veth IP) |
| `meda run --ssh` lands in a POSIX shell | `src/main.rs` | `ssh::login_args` opens `powershell.exe` on Windows. It also fixes the key path, which was hardcoded to `/home/ubuntu` |

meda runs no other commands inside guests over SSH. The template wait is
a TCP banner probe, and the fast-template user-data's `runcmd` is
Linux-only, so Windows gets its own user-data.

## Open issues (not fixed on this branch)

- `meda pull` loses the `os` key. Push writes metadata as
  `meda.metadata.*` annotations, but pull builds a new manifest with only
  `pulled_from`/`pulled_at` (`src/image.rs`, `convert_oras_artifacts_to_meda`),
  so a pulled Windows image boots as Linux. Pull must read the annotations.
- `meda stop` sends SIGTERM/SIGKILL to cloud-hypervisor, a hard
  power-off. For Windows (and `create-image --from-vm`) a graceful
  `ch-remote power-button` with a timeout would avoid dirty NTFS volumes.
- meda's netns DNATs every port of the netns IP to the guest
  (`src/netns.rs`, PREROUTING `-d $NS_IP -j DNAT`). The image therefore
  has to keep RDP, WinRM and SMB closed; limiting the DNAT to tcp/22
  would also protect Linux guests.
- The seed ISO is attached as a virtio-blk disk, not a CD-ROM.
  Cloudbase-Init finds it by scanning raw disks for an ISO9660 signature
  (`osconfigdrive/windows.py`), which checks neither the label nor
  `meta-data`. That works only if no other ISO is attached as a disk.
- The REST API's run endpoint always uses qcow2.
- `meda run` deletes every `tap-*` device that is down and not named in
  its own VM dir (`cleanup_orphaned_tap_devices`). Two meda installs with
  different `MEDA_VM_DIR`s in one network namespace delete each other's
  stopped taps. The script avoids this by running meda in a private
  namespace.
- meda saves `netns.json` before creating the netns, and `meda delete`
  falls back to recomputing the name from the VM name. A VM whose netns
  name collides with another install's would destroy that netns on
  delete. `MEDA_NETNS_MUST_BE_NEW=1` stops the reuse at create time; the
  delete-side risk remains.
- Not checked before booting: whether Cloudbase-Init's shipped sysprep
  `Unattend.xml` skips every Windows Server 2025 OOBE screen (it sets
  `SkipMachineOOBE` and no Administrator password). If a screen remains,
  sshd never starts and the cold boot fails as an SSH timeout. A headless
  guest shows nothing else.
- Server Core is assumed to be install image index 1 of the evaluation
  ISO. If it is not, Setup stops, and the screenshots in
  `$WORK/build/screens` show where.
- Cloudbase-Init's SetHostNamePlugin may reboot once to apply the
  hostname. This adds to cold boot time, and the script's timing
  includes it.

## Decisions taken without asking

- Raw disk import only (`--from-disk`); qcow2 input is refused with the
  convert command, because the image store holds raw base disks.
- `--disk-format` applies to any OS, defaults to qcow2, and always
  cold-boots.
- Firewall display-group names in the image build are the en-US ones,
  because the build installs en-US.
- Cloudbase-Init's own user-creating plugins are left out, so the only
  account meda creates is `cirun`.
