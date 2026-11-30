# Meda - Cloud-Hypervisor VM Manager

Meda is a command-line tool for managing Cloud-Hypervisor virtual machines. This document provides a comprehensive guide to all available commands and their output formats.

## Installation

### System Requirements

Meda requires the following system dependencies to be installed:

#### Operating System
- **Linux** with KVM support (x86_64 or arm64/aarch64 architecture)
- KVM must be enabled in your system's BIOS/UEFI settings

#### Required Packages

Meda will check for required dependencies and prompt you to install them if missing.

**For Debian/Ubuntu:**
```bash
sudo apt install qemu-utils genisoimage iptables
```

**For Fedora/RHEL:**
```bash
sudo dnf install qemu-img genisoimage iptables
```

**For Arch Linux:**
```bash
sudo pacman -S qemu-img cdrtools iptables
```

**Package Details:**
- `qemu-utils`/`qemu-img` - QEMU disk image utilities (includes qemu-img)
- `genisoimage`/`cdrtools` - Creates ISO 9660 filesystem images (used for cloud-init)
- `iptables` - Network packet filtering and NAT (for VM networking)

**Note:** Meda will NOT automatically install these packages. When a dependency is missing, you'll see an error message with installation instructions for your distribution.

#### Verifying KVM Support

To check if KVM is available on your system:

```bash
# Check if KVM module is loaded
lsmod | grep kvm

# Check if /dev/kvm exists
ls -l /dev/kvm
```

If KVM is not available, you may need to enable virtualization in your BIOS/UEFI settings.

## Global Options

The following options apply to all commands:

- `--json`: Output results in JSON format instead of human-readable text

## Commands

### Create a VM

Creates a new virtual machine with the specified name.

```bash
meda create <NAME> [USER_DATA] [--force]
```

**Arguments:**
- `<NAME>`: Name of the VM to create
- `[USER_DATA]`: Optional path to a user-data file for cloud-init
- `--force, -f`: Force creation by deleting any existing VM with the same name

**Output:**
- Standard output: Progress information and success/failure message
- JSON output:
  ```json
  {
    "success": true|false,
    "message": "Success/error message"
  }
  ```

### List VMs

Lists all available virtual machines.

```bash
meda list
```

**Output:**
- Standard output: Table with columns for NAME, STATE, IP, and PORTS
- JSON output:
  ```json
  [
    {
      "name": "vm-name",
      "state": "running|stopped",
      "ip": "192.168.x.y",
      "ports": "host:guest,host:guest,..."
    },
    ...
  ]
  ```

### Get VM Details

Retrieves detailed information about a specific VM.

```bash
meda get <NAME>
```

**Arguments:**
- `<NAME>`: Name of the VM to get details for

**Output:**
- Standard output: Detailed information about the VM
- JSON output:
  ```json
  {
    "name": "vm-name",
    "state": "running|stopped",
    "ip": "192.168.x.y",
    "details": { ... }
  }
  ```

### Start a VM

Starts a virtual machine.

```bash
meda start <NAME>
```

**Arguments:**
- `<NAME>`: Name of the VM to start

**Output:**
- Standard output: Progress information and success/failure message
- JSON output:
  ```json
  {
    "success": true|false,
    "message": "Success/error message"
  }
  ```

### Stop a VM

Stops a running virtual machine.

```bash
meda stop <NAME>
```

**Arguments:**
- `<NAME>`: Name of the VM to stop

**Output:**
- Standard output: Progress information and success/failure message
- JSON output:
  ```json
  {
    "success": true|false,
    "message": "Success/error message"
  }
  ```

### Delete a VM

Deletes a virtual machine.

```bash
meda delete <NAME>
```

**Arguments:**
- `<NAME>`: Name of the VM to delete

**Output:**
- Standard output: Progress information and success/failure message
- JSON output:
  ```json
  {
    "success": true|false,
    "message": "Success/error message"
  }
  ```

### Port Forwarding

Sets up port forwarding from a host port to a guest port.

```bash
meda port-forward <NAME> <HOST_PORT> <GUEST_PORT>
```

**Arguments:**
- `<NAME>`: Name of the VM to set up port forwarding for
- `<HOST_PORT>`: Port number on the host
- `<GUEST_PORT>`: Port number on the guest VM

**Output:**
- Standard output: Success/failure message
- JSON output:
  ```json
  {
    "success": true|false,
    "message": "Success/error message"
  }
  ```

## Examples

### Creating and Starting a VM

```bash
# Create a new VM named "ubuntu-vm"
meda create ubuntu-vm

# Start the VM
meda start ubuntu-vm

# Check VM status
meda get ubuntu-vm
```

### Setting Up Port Forwarding

```bash
# Forward host port 8080 to guest port 80
meda port-forward ubuntu-vm 8080 80
```

### Cleaning Up

```bash
# Stop the VM
meda stop ubuntu-vm

# Delete the VM
meda delete ubuntu-vm
```

## Windows Guests (experimental)

meda can boot Windows guests from an image you build and import yourself.
None of this has been booted on real hardware yet; see
[What is untested](#what-is-untested) and `docs/spikes/windows-guest.md`.

### How Windows VMs differ

| | Linux image | Windows image |
|---|---|---|
| Firmware | `--kernel hypervisor-fw` | `--firmware CLOUDHV.fd` (EDK2 build for Cloud Hypervisor, downloaded and sha256-checked on first Windows VM) |
| vCPUs | `--cpus boot=N` | `--cpus boot=N,kvm_hyperv=on` |
| First boot config | cloud-init | Cloudbase-Init reading the same `cidata` ISO |
| `meda run` | template snapshot fast path | always cold boot (see below) |
| Network | host tap on the cold path | always the VM's own netns |

The OS comes from the image's `os` metadata. Images without it are Linux,
so existing images behave as before.

### Building an image

The image must be a UEFI (GPT) Windows install on a raw disk, made with
QEMU as Cloud Hypervisor's
[Windows guide](https://github.com/cloud-hypervisor/cloud-hypervisor/blob/main/docs/windows.md)
describes. `scripts/windows/test-on-kvm-host.sh` does every step below
unattended; its helper files in `scripts/windows/` are a working example.

1. **virtio-win drivers** from the
   [virtio-win ISO](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/).
   Load `viostor` during Setup so it sees the virtio-blk disk. Afterwards
   install `NetKvm` (network), `viorng`, `vioserial` and `Balloon`, for
   example `pnputil /add-driver E:\NetKvm\2k25\amd64\*.inf /install`.
2. **OpenSSH Server**: set `sshd` to start automatically, start it once
   so `C:\ProgramData\ssh` exists, then delete
   `C:\ProgramData\ssh\ssh_host_*` so every VM makes its own host keys.
   Keep a firewall rule for TCP 22.
3. **Turn everything else off**: RDP (`fDenyTSConnections=1`), WinRM, and
   the File and Printer Sharing firewall rules. meda forwards every port
   of the VM's netns IP to the guest, so sshd should be the only service
   listening.
4. **Boot progress on the serial console** (it lands in the VM dir's
   `ch.log`): Cloudbase-Init's first-boot pass logs to COM1, and a
   startup task reports each boot state until sshd is ready. EMS/SAC is
   left off because it would hold COM1.
5. **Cloudbase-Init** (1.1.9 or newer) with
   `metadata_services=cloudbaseinit.metadata.services.nocloudservice.NoCloudConfigDriveService`
   in both `cloudbase-init.conf` and `cloudbase-init-unattend.conf`, and
   the plugins `SetHostNamePlugin`, `NetworkConfigPlugin` and
   `UserDataPlugin`. Leave out `CreateUserPlugin` and
   `SetUserSSHPublicKeysPlugin`, since meda's user-data creates `cirun`.
   Example: `scripts/windows/cloudbase-init.conf`.
6. **CI tools**, each pinned by sha256 and copied in from the host (the
   guest downloads nothing):
   - PortableGit 2.56.1 at `C:\Program Files\Git` (full `usr\bin`,
     GNU tar included), `safe.directory *`, long paths;
   - PowerShell 7.7.0 at `C:\Program Files\PowerShell\7`, so
     `@actions/tool-cache` unzips with pwsh instead of `Expand-Archive`;
   - zstd 1.5.7 and curl 8.23.0. curl goes first on the machine PATH,
     ahead of System32's 8.8.0, whose TLS 1.2 handshakes fail;
   - the runner tool cache at `C:\hostedtoolcache\windows`
     (`RUNNER_TOOL_CACHE` and `AGENT_TOOLSDIRECTORY`), with Go 1.26.11
     seeded, so `actions/setup-go` for that version is a cache hit;
   - the Actions runner 2.338.2 at `C:\actions-runner`.

   The build fails if the in-box `tar.exe` or Windows PowerShell 5.1 is
   missing. Defender real-time scanning is off and the CI paths are
   excluded, as on GitHub's runner images; the image is ephemeral CI only.
7. **Console auto-logon prerequisites** (Server Core): local passwords
   never expire, no logon banner, no Ctrl+Alt+Del or idle lock, sconfig
   not launched at logon. A provisioner that sets `AutoAdminLogon`,
   `DefaultUserName` and `DefaultPassword` and reboots gets an active
   console session.
8. **Sysprep**: `sysprep /generalize /oobe /shutdown
   /unattend:"C:\Program Files\Cloudbase Solutions\Cloudbase-Init\conf\Unattend.xml"`.

Then import the raw disk:

```bash
meda create-image win2025 --from-disk windows.raw --os windows
```

A qcow2 file is refused; convert it first with
`qemu-img convert -O raw disk.qcow2 windows.raw`.

### Running

```bash
meda run win2025 --memory 4G --cpus 2          # qcow2 overlay root disk
meda run win2025 --memory 4G --disk-format raw # full raw copy instead
meda run win2025 --memory 4G --ssh             # then log in (PowerShell)
meda run win2025 --memory 4G --windows-autologon # interactive-mode runner
```

Windows runners come in two modes:
- **Service mode** (default): `cirun` has a random password nobody knows
  and logs in only over SSH with meda's key. Run the runner as a service.
- **Interactive mode** (`--windows-autologon`): meda makes a fresh
  32-character password for this VM and Cloudbase-Init sets up Winlogon
  auto-login and reboots the VM once, so `cirun` has a desktop session. The
  password is never in the image, logs or command lines, and the host
  files holding it (`user-data`, `ci.iso`) are mode 0600. Inside the
  guest it sits in plain text in Winlogon's `DefaultPassword`, as
  Windows' registry auto-logon requires. Auto-login VMs always
  cold-boot, because snapshot clones would share one password.

meda writes a `cidata` ISO that Cloudbase-Init reads:

- **user-data** (cloud-config) creates `cirun` in Administrators with a
  random password. It writes meda's public key to
  `C:\ProgramData\ssh\administrators_authorized_keys`, the only file
  OpenSSH for Windows reads for administrators, and limits that file's
  ACL to SYSTEM and Administrators.
- **network-config** (netplan v2) gives the NIC, matched by MAC, the
  static address `<subnet>.2/24` and gateway `<subnet>.1`. There is no
  DHCP.
- **meta-data** sets the hostname. Cloudbase-Init cuts it to 15
  characters and may reboot once to apply it.

`meda run` cold-boots every Windows VM and prints the reason. To try the
snapshot/template fast path, which also allows `meda snapshot` on a
Windows VM, set `MEDA_EXPERIMENTAL_WINDOWS_SNAPSHOT=1`. With it, the
template waits up to 900 s for sshd. `--disk-format raw` always
cold-boots, because template clones are qcow2 overlays.

### What is untested

All of it has only been unit-tested (no KVM where it was written):
- Booting Windows under Cloud Hypervisor v51.2 with the pinned CLOUDHV.fd.
- Booting from a qcow2 overlay (`image_type=qcow2,backing_files=on`), the
  default. Cloud Hypervisor only documents raw for Windows; use
  `--disk-format raw` if the overlay fails.
- Cloudbase-Init reading meda's ISO as written: the ISO is attached as a
  virtio-blk disk, not a CD-ROM, so it relies on Cloudbase-Init's raw-disk
  ISO scan.
- Snapshot/restore of a Windows guest.
- The 900 s template SSH wait.

Known gaps:
- `meda pull` drops the `os` key: pushed images carry it as an annotation
  that pull does not read. A pulled Windows image boots as Linux.
- `meda stop` kills the hypervisor process. For Windows that is a hard
  power-off, so `create-image --from-vm` captures a dirty NTFS volume.
- The REST API's run endpoint has no disk-format option.
