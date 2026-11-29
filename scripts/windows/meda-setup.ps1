# Runs once at the first autologon of the image build (see
# autounattend.xml). Prepares the image for meda, then generalizes it with
# sysprep and shuts down, which ends the QEMU install.
#
# Every step logs to COM1, which QEMU writes to install-serial.log on the
# host, so test-on-kvm-host.sh shows progress live. On any error it logs
# "meda-setup: FAILED" and shuts down so the host stops waiting.

$ErrorActionPreference = 'Stop'
# Progress bars make Invoke-WebRequest and Add-WindowsCapability very
# slow when nobody is watching.
$ProgressPreference = 'SilentlyContinue'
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

# Headless CI runner settings: no first-run, OOBE or interactive prompts,
# no updates or restarts mid-job, no sleep. Most come from GitHub's
# actions/runner-images Windows build (images/windows/scripts/build/
# Configure-BaseImage.ps1, Configure-System.ps1, Configure-Diagnostics.ps1
# at commit 1ede08b87c78b9a8871f4761a20f9b5fd94796c4). Each one is
# best-effort: some keys (e.g. WaaSMedicSvc) are protected on newer
# Windows, and one refusal must not abort the image build.
function Set-Reg([string]$path, [string]$name, $value, [string]$type = 'DWord') {
    try {
        if (-not (Test-Path $path)) { New-Item -Path $path -Force -ErrorAction Stop | Out-Null }
        New-ItemProperty -Path $path -Name $name -Value $value -PropertyType $type -Force -ErrorAction Stop | Out-Null
    } catch {
        Log "WARN: could not set $path\$name : $_"
    }
}
$pol = 'HKLM:\SOFTWARE\Policies\Microsoft'
$cv = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion'

# OOBE, privacy and first logon. The CurrentVersion\OOBE values skip the
# machine and user OOBE pages and the privacy consent interstitial that
# Windows otherwise shows before the first logon.
Set-Reg "$pol\Windows\OOBE" DisablePrivacyExperience 1
Set-Reg "$cv\OOBE" PrivacyConsentStatus 1
Set-Reg "$cv\OOBE" SkipMachineOOBE 1
Set-Reg "$cv\OOBE" SkipUserOOBE 1
Set-Reg "$cv\OOBE" ProtectYourPC 3
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon' EnableFirstLogonAnimation 0
Set-Reg "$cv\Policies\System" EnableFirstLogonAnimation 0
# "Allow your PC to be discoverable" network prompt: the key's existence
# is the setting.
try { New-Item -Path 'HKLM:\System\CurrentControlSet\Control\Network\NewNetworkWindowOff' -Force -ErrorAction Stop | Out-Null }
catch { Log "WARN: NewNetworkWindowOff: $_" }

# Server Manager and Windows Admin Center prompt at logon.
Set-Reg 'HKLM:\SOFTWARE\Microsoft\ServerManager' DoNotOpenServerManagerAtLogon 1
Set-Reg 'HKLM:\SOFTWARE\Microsoft\ServerManager' DoNotPopWACConsoleAtSMLaunch 1
Set-Reg "$pol\Windows\Server\ServerManager" DoNotOpenAtLogon 1
Get-ScheduledTask -TaskName ServerManager -ErrorAction SilentlyContinue | Disable-ScheduledTask -ErrorAction SilentlyContinue | Out-Null

# Windows Update: off, never restarts, never pulls drivers.
Set-Reg "$pol\Windows\WindowsUpdate\AU" NoAutoUpdate 1
Set-Reg "$pol\Windows\WindowsUpdate\AU" AUOptions 1
Set-Reg "$pol\Windows\WindowsUpdate\AU" NoAutoRebootWithLoggedOnUsers 1
Set-Reg "$pol\Windows\WindowsUpdate" DoNotConnectToWindowsUpdateInternetLocations 1
Set-Reg "$pol\Windows\WindowsUpdate" DisableWindowsUpdateAccess 1
Set-Reg "$pol\Windows\WindowsUpdate" ExcludeWUDriversInQualityUpdate 1
Set-Reg "$cv\DriverSearching" SearchOrderConfig 0
Set-Reg "$cv\Device Metadata" PreventDeviceMetadataFromNetwork 1
Set-Reg "$pol\MRT" DontOfferThroughWUAU 1
Set-Reg 'HKLM:\System\CurrentControlSet\Services\WaaSMedicSvc' Start 4
foreach ($svc in 'wuauserv', 'UsoSvc', 'DiagTrack', 'dmwappushservice', 'SysMain') {
    try {
        Stop-Service $svc -Force -ErrorAction Stop
        Set-Service $svc -StartupType Disabled -ErrorAction Stop
    } catch { Log "WARN: could not disable service $svc : $_" }
}
foreach ($tp in '\Microsoft\Windows\UpdateOrchestrator\', '\Microsoft\Windows\WindowsUpdate\',
                 '\Microsoft\Windows\Server Manager\', '\Microsoft\Windows\Windows Error Reporting\',
                 '\Microsoft\Windows\Customer Experience Improvement Program\', '\Microsoft\Windows\Defrag\',
                 '\Microsoft\Windows\Maintenance\', '\Microsoft\Windows\Diagnosis\') {
    Get-ScheduledTask -TaskPath $tp -ErrorAction SilentlyContinue | Disable-ScheduledTask -ErrorAction SilentlyContinue | Out-Null
}
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\Maintenance' MaintenanceDisabled 1

# Telemetry and customer experience programs.
Set-Reg "$pol\Windows\DataCollection" AllowTelemetry 0
Set-Reg "$cv\Policies\DataCollection" AllowTelemetry 0
Set-Reg "$pol\SQMClient\Windows" CEIPEnable 0
Set-Reg "$pol\Windows\AppCompat" AITEnable 0
Set-Reg "$pol\Windows\AppCompat" DisableInventory 1

# Crash dialogs: Windows Error Reporting UI and just-in-time debuggers
# would block a job waiting for a click nobody can make.
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting' DontShowUI 1
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting' ForceQueue 1
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting\Consent' DefaultConsent 1
Set-Reg "$pol\Windows\Windows Error Reporting" DontShowUI 1
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\AeDebug' Debugger '-' String
Set-Reg 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion\AeDebug' Debugger '-' String
Set-Reg 'HKLM:\SOFTWARE\Microsoft\.NETFramework' DbgManagedDebugger '-' String
Set-Reg 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\.NETFramework' DbgManagedDebugger '-' String

# Browsers' first-run screens and IE Enhanced Security Configuration.
Set-Reg "$pol\Edge" HideFirstRunExperience 1
Set-Reg "$pol\Internet Explorer\Main" DisableFirstRunCustomize 1
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Active Setup\Installed Components\{A509B1A7-37EF-4b3f-8CFC-4F3A74704073}' IsInstalled 0
Set-Reg 'HKLM:\SOFTWARE\Microsoft\Active Setup\Installed Components\{A509B1A8-37EF-4b3f-8CFC-4F3A74704073}' IsInstalled 0

# UAC: administrators are not prompted, as on GitHub's runner images
# (ConsentPromptBehaviorAdmin=0; UAC itself stays enabled).
Set-Reg "$cv\Policies\System" ConsentPromptBehaviorAdmin 0

# Long paths and unrestricted local scripts, as on GitHub's runners.
Set-Reg 'HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem' LongPathsEnabled 1
try { Set-ExecutionPolicy Unrestricted -Scope LocalMachine -Force -ErrorAction Stop } catch { Log "WARN: execution policy: $_" }

# Power: high performance, never sleep, hibernate or blank the screen.
foreach ($a in @(@('/setactive', '8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c'), @('/hibernate', 'off'),
                 @('/change', 'standby-timeout-ac', '0'), @('/change', 'monitor-timeout-ac', '0'),
                 @('/change', 'hibernate-timeout-ac', '0'), @('/change', 'disk-timeout-ac', '0'))) {
    & powercfg.exe @a | Out-Null
    if ($LASTEXITCODE -ne 0) { Log "WARN: powercfg $a exited $LASTEXITCODE" }
}
Log 'headless runner settings applied'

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
    "/generalize", "/oobe", "/shutdown", "/quiet", "/unattend:`"$confDir\Unattend.xml`"")
throw "sysprep returned (exit code $($p.ExitCode)); see C:\Windows\System32\Sysprep\Panther\setuperr.log"
