# Runs once at the first autologon of the image build (see
# autounattend.xml). Prepares the image for meda, then generalizes it with
# sysprep and shuts down, which ends the QEMU install.
#
# Every step logs to COM1, which QEMU writes to install-serial.log on the
# host, so test-on-kvm-host.sh shows progress live. On any error it logs
# "meda-setup: FAILED" and shuts down so the host stops waiting.

$ErrorActionPreference = 'Stop'
$port = [System.IO.Ports.SerialPort]::new('COM1', 115200)
$port.Open()
function Log([string]$msg) {
    $line = "meda-setup: $msg"
    $port.WriteLine($line)
    Add-Content -Path C:\meda-setup.log -Value $line
}
trap {
    Log "FAILED: $_"
    $port.Close()
    Stop-Computer -Force
    exit 1
}

$cfg = Split-Path -Parent $MyInvocation.MyCommand.Path
$drv = Get-Content (Join-Path $cfg 'win-drv.txt') -Raw
$drv = $drv.Trim()
Log "start (config CD $cfg, driver dir $drv)"

# virtio-win drivers: network (NetKvm), entropy (viorng), serial
# (vioserial), balloon. viostor was loaded by Setup already.
$virtio = Get-PSDrive -PSProvider FileSystem |
    Where-Object { Test-Path (Join-Path $_.Root 'NetKvm') } |
    Select-Object -First 1
if (-not $virtio) { throw 'virtio-win CD not found' }
foreach ($d in 'NetKvm', 'viorng', 'vioserial', 'Balloon', 'viostor') {
    $path = Join-Path $virtio.Root "$d\$drv\amd64"
    Log "pnputil $path"
    pnputil.exe /add-driver "$path\*.inf" /install | Out-Null
}

# OpenSSH Server. Windows Server 2025 ships it installed but disabled.
# Older releases need the optional capability from Windows Update, which
# the build's restricted network (restrict=on) blocks; the fallback is
# kept for a build run with network access.
if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) {
    Log 'installing OpenSSH.Server capability'
    Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0 | Out-Null
}
Set-Service -Name sshd -StartupType Automatic
# First start creates C:\ProgramData\ssh, where Cloudbase-Init later
# writes administrators_authorized_keys.
Start-Service sshd
Stop-Service sshd
# Host keys made now would be shared by every VM from this image;
# sshd makes fresh ones on each VM's first start.
Remove-Item C:\ProgramData\ssh\ssh_host_* -Force
if (-not (Get-NetFirewallRule -Name OpenSSH-Server-In-TCP -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name OpenSSH-Server-In-TCP -DisplayName 'OpenSSH Server (sshd)' `
        -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 | Out-Null
}
# The rule may ship disabled.
Enable-NetFirewallRule -Name OpenSSH-Server-In-TCP
Log 'sshd enabled'

# Nothing but sshd is reachable: RDP off, WinRM off, file sharing closed.
# Display group names are the en-US ones; the build installs en-US.
Set-ItemProperty 'HKLM:\System\CurrentControlSet\Control\Terminal Server' -Name fDenyTSConnections -Value 1
Get-NetFirewallRule -DisplayGroup 'Remote Desktop' -ErrorAction SilentlyContinue | Disable-NetFirewallRule
Stop-Service WinRM -ErrorAction SilentlyContinue
Set-Service WinRM -StartupType Disabled
Get-NetFirewallRule -DisplayGroup 'Windows Remote Management' -ErrorAction SilentlyContinue | Disable-NetFirewallRule
Get-NetFirewallRule -DisplayGroup 'File and Printer Sharing' -ErrorAction SilentlyContinue | Disable-NetFirewallRule
Log 'RDP, WinRM and file sharing disabled'

# SAC on the serial console (Cloud Hypervisor docs/windows.md).
# Native commands do not raise PowerShell errors; check their exit codes.
function Run([string]$exe, [string[]]$argv) {
    & $exe @argv | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$exe $argv exited $LASTEXITCODE" }
}
Run bcdedit.exe @('/emssettings', 'EMSPORT:1', 'EMSBAUDRATE:115200')
Run bcdedit.exe @('/ems', 'on')
Run bcdedit.exe @('/bootems', 'on')
Log 'EMS/SAC enabled on COM1'

# Cloudbase-Init, then meda's config for both of its runs (sysprep
# specialize pass and the service at boot).
$msi = Join-Path $cfg 'CloudbaseInitSetup_x64.msi'
Log "installing $msi"
$p = Start-Process msiexec.exe -Wait -PassThru -ArgumentList @(
    '/i', "`"$msi`"", '/qn', '/l*v', 'C:\cloudbase-init-install.log',
    'LOGGINGSERIALPORTNAME=COM1', 'RUN_SERVICE_AS_LOCAL_SYSTEM=1')
if ($p.ExitCode -ne 0) { throw "msiexec exit code $($p.ExitCode)" }
$confDir = 'C:\Program Files\Cloudbase Solutions\Cloudbase-Init\conf'
$conf = Get-Content (Join-Path $cfg 'cloudbase-init.conf') -Raw
Set-Content -Path (Join-Path $confDir 'cloudbase-init.conf') -Value $conf
# The specialize-pass run must not reboot or stop the service itself.
$unattend = $conf -replace 'allow_reboot=true', "allow_reboot=false`r`nstop_service_on_exit=false"
Set-Content -Path (Join-Path $confDir 'cloudbase-init-unattend.conf') -Value $unattend
Log 'Cloudbase-Init installed and configured'

# The host takes this line as success once QEMU exits. sysprep shuts the
# machine down when it succeeds; if it returns instead, it failed.
Log 'sysprep: generalize and shut down'
$p = Start-Process C:\Windows\System32\Sysprep\sysprep.exe -Wait -PassThru -ArgumentList @(
    '/generalize', '/oobe', '/shutdown', "/unattend:$confDir\Unattend.xml")
throw "sysprep returned (exit code $($p.ExitCode)); see C:\Windows\System32\Sysprep\Panther\setuperr.log"
