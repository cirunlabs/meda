# meda's Windows image build, in three stages. Each one ends by shutting
# the machine down, so the host can checkpoint the disk and resume a later
# run from there. The host puts the stage name in stage.txt on the config
# CD, together with the latest copy of this script:
#   prepare    first autologon (autounattend.xml FirstLogonCommands):
#              register a startup task that runs this script from the
#              config CD at every boot.  Marker: "checkpoint: installed"
#   configure  drivers, sshd, lockdown, headless settings, Cloudbase-Init.
#              Marker: "checkpoint: configured"
#   seal       sysprep generalize with meda's answer file.
#              Marker: "sysprep: resealed"
#
# Every step logs to COM1, which QEMU writes to install-serial.log on the
# host, so test-on-kvm-host.sh shows progress live; long steps log every
# 10 s and have a time budget. On any error it logs "meda-setup: FAILED"
# and shuts down so the host stops waiting. The host fails the build if
# this log goes quiet for 90 s.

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
$drv = (Get-Content (Join-Path $cfg 'win-drv.txt') -Raw).Trim()
$stage = (Get-Content (Join-Path $cfg 'stage.txt') -Raw).Trim()
Log "start stage $stage (config CD $cfg, driver dir $drv)"
$medaDir = 'C:\ProgramData\meda'
New-Item -ItemType Directory -Force -Path $medaDir | Out-Null

# Native commands do not raise PowerShell errors; check their exit codes.
function Run([string]$exe, [string[]]$argv) {
    & $exe @argv | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$exe $argv exited $LASTEXITCODE" }
}

# Run a process with a time budget, logging that it is still running every
# 10 s so the host can tell slow from stuck. Throws on timeout or a
# non-zero exit code. $watch, if given, is called every 10 s and may throw
# (e.g. on an error log line) or return a progress string.
function Wait-Step([string]$name, [int]$budget, [System.Diagnostics.Process]$proc, [scriptblock]$watch) {
    $t0 = Get-Date
    # Without touching Handle first, ExitCode of a Start-Process -PassThru
    # process can read as empty after it exits.
    $null = $proc.Handle
    while (-not $proc.WaitForExit(10000)) {
        $secs = [int]((Get-Date) - $t0).TotalSeconds
        $extra = if ($watch) { & $watch } else { '' }
        Log "$name still running (${secs}s) $extra"
        if ($secs -gt $budget) {
            try { $proc.Kill() } catch {}
            throw "$name exceeded its ${budget}s budget"
        }
    }
    if ($proc.ExitCode -ne 0) { throw "$name exit code $($proc.ExitCode)" }
    Log "$name done in $([int]((Get-Date) - $t0).TotalSeconds)s"
}

# Best-effort registry write (see the headless settings below).
function Set-Reg([string]$path, [string]$name, $value, [string]$type = 'DWord') {
    try {
        if (-not (Test-Path $path)) { New-Item -Path $path -Force -ErrorAction Stop | Out-Null }
        New-ItemProperty -Path $path -Name $name -Value $value -PropertyType $type -Force -ErrorAction Stop | Out-Null
    } catch {
        Log "WARN: could not set $path\$name : $_"
    }
}

function Checkpoint([string]$name) {
    Log "checkpoint: $name"
    $port.Close()
    Stop-Computer -Force
    exit 0
}

if ($stage -eq 'prepare') {
    # Every later stage runs at boot as SYSTEM from whatever config CD the
    # host attached, so a fixed script takes effect on resume. CD drives
    # can mount a little after the task starts, hence the retries.
    Set-Content -Path "$medaDir\stage-runner.ps1" -Value @'
for ($i = 0; $i -lt 60; $i++) {
    foreach ($d in 'D', 'E', 'F', 'G', 'H', 'I') {
        if (Test-Path "${d}:\meda-setup.ps1") { & "${d}:\meda-setup.ps1"; exit $LASTEXITCODE }
    }
    Start-Sleep 2
}
'@
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File $medaDir\stage-runner.ps1"
    Register-ScheduledTask -TaskName 'meda-stage' -Action $action -Trigger (New-ScheduledTaskTrigger -AtStartup) `
        -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
    Checkpoint 'installed'
}

if ($stage -eq 'configure') {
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
# The rule may ship disabled or limited to Domain/Private networks; a
# meda VM's network is an unidentified (Public) one.
Enable-NetFirewallRule -Name OpenSSH-Server-In-TCP
Set-NetFirewallRule -Name OpenSSH-Server-In-TCP -Profile Any
# The same by display name, as applied on a real host (Server 2025 ships
# the rule for the Private profile only).
netsh.exe advfirewall firewall set rule name="OpenSSH SSH Server (sshd)" new profile=any | Out-Null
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

# COM1 carries boot progress (Cloudbase-Init's first-boot log and the
# meda-boot status task below), so EMS/SAC stays off: EMS would hold the
# port. No boot menu wait.
Run bcdedit.exe @('/timeout', '0')
Log 'boot menu timeout 0'


# Headless CI runner settings: no first-run, OOBE or interactive prompts,
# no updates or restarts mid-job, no sleep. Most come from GitHub's
# actions/runner-images Windows build (images/windows/scripts/build/
# Configure-BaseImage.ps1, Configure-System.ps1, Configure-Diagnostics.ps1
# at commit 1ede08b87c78b9a8871f4761a20f9b5fd94796c4). Each one is
# best-effort: some keys (e.g. WaaSMedicSvc) are protected on newer
# Windows, and one refusal must not abort the image build.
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
    Log "disabling service $svc"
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
$p = Start-Process msiexec.exe -PassThru -ArgumentList @(
    '/i', "`"$msi`"", '/qn', '/l*v', 'C:\cloudbase-init-install.log',
    'RUN_SERVICE_AS_LOCAL_SYSTEM=1')
Wait-Step 'Cloudbase-Init install' 300 $p
$confDir = 'C:\Program Files\Cloudbase Solutions\Cloudbase-Init\conf'
$conf = Get-Content (Join-Path $cfg 'cloudbase-init.conf') -Raw
# First boot has two Cloudbase-Init runs, the specialize pass and the
# service, and on a real host they overlapped. They get disjoint work so
# neither reboots under the other: specialize only extends the system
# volume; the service applies network config and user-data. No run sets
# the hostname: renaming the machine while the service created the user
# broke user creation ("Failed to get user info", seen on a real host).
$service = $conf -replace '(?m)^plugins=.*$', 'plugins=cloudbaseinit.plugins.common.networkconfig.NetworkConfigPlugin,cloudbaseinit.plugins.common.userdata.UserDataPlugin'
Set-Content -Path (Join-Path $confDir 'cloudbase-init.conf') -Value $service
# The specialize run must not reboot or stop the service itself. It logs
# to COM1 so the host sees first-boot progress; the service run leaves
# COM1 to the meda-boot status task.
$unattend = ($conf -replace '(?m)^plugins=.*$', 'plugins=cloudbaseinit.plugins.windows.extendvolumes.ExtendVolumesPlugin') `
    -replace 'allow_reboot=true', "allow_reboot=false`r`nstop_service_on_exit=false`r`nlogging_serial_port_settings=COM1,115200,N,8"
Set-Content -Path (Join-Path $confDir 'cloudbase-init-unattend.conf') -Value $unattend
foreach ($f in 'cloudbase-init.conf', 'cloudbase-init-unattend.conf') {
    $plugins = (Select-String -Path (Join-Path $confDir $f) -Pattern '^plugins=').Line
    if (-not $plugins) { throw "$f has no plugins= line" }
    Log "$f $plugins"
}
Log 'Cloudbase-Init installed and configured'

# meda-boot: at every boot, report on COM1 what the VM is doing until it is
# ready for SSH, so the host can tell a slow boot from a stuck one. One
# line per change of state, plus "alive" every 20 s; ends with
# "meda-boot: ready" or "meda-boot: FAILED".
$bootDir = 'C:\ProgramData\meda'
New-Item -ItemType Directory -Force -Path $bootDir | Out-Null
Set-Content -Path "$bootDir\boot-status.ps1" -Value @'
$ErrorActionPreference = 'Continue'
$port = $null
for ($i = 0; $i -lt 30 -and -not $port; $i++) {
    try { $port = [System.IO.Ports.SerialPort]::new('COM1', 115200); $port.Open() }
    catch { $port = $null; Start-Sleep 2 }
}
function Say([string]$m) { if ($port) { $port.WriteLine("meda-boot: $m") } }
$cbiLog = 'C:\Program Files\Cloudbase Solutions\Cloudbase-Init\log\cloudbase-init.log'
$last = ''
$lastAlive = Get-Date
$t0 = Get-Date
Say "start, uptime $([int]((Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime).TotalSeconds)s"
while (((Get-Date) - $t0).TotalSeconds -lt 1200) {
    $cbi = (Get-Service cloudbase-init -ErrorAction SilentlyContinue).Status
    $sshd = (Get-Service sshd -ErrorAction SilentlyContinue).Status
    $key = Test-Path 'C:\ProgramData\ssh\administrators_authorized_keys'
    $ip = (Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -ne '127.0.0.1' -and $_.PrefixOrigin -ne 'WellKnown' }).IPAddress -join ','
    $tail = ''
    if (Test-Path $cbiLog) { $tail = (Get-Content $cbiLog -Tail 1 -ErrorAction SilentlyContinue) -replace '\s+', ' ' }
    if ($tail.Length -gt 160) { $tail = $tail.Substring(0, 160) }
    $state = "cloudbase-init=$cbi sshd=$sshd key=$key ip=$ip | $tail"
    if ($state -ne $last) { Say $state; $last = $state; $lastAlive = Get-Date }
    elseif (((Get-Date) - $lastAlive).TotalSeconds -ge 20) { Say 'alive'; $lastAlive = Get-Date }
    if ($sshd -eq 'Running' -and $key -and $cbi -ne 'Running' -and $cbi -ne 'StartPending') {
        Say "ready after $([int]((Get-Date) - $t0).TotalSeconds)s"
        break
    }
    Start-Sleep 2
}
if ($port) { $port.Close() }
'@
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File $bootDir\boot-status.ps1"
Register-ScheduledTask -TaskName 'meda-boot-status' -Action $action -Trigger (New-ScheduledTaskTrigger -AtStartup) `
    -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
# Off until the seal stage: during the build, COM1 belongs to this script.
Disable-ScheduledTask -TaskName 'meda-boot-status' | Out-Null
Log 'meda-boot status task registered (enabled at seal)'

# Defender: CI images do not scan every build file (actions/runner-images
# Configure-WindowsDefender.ps1); real-time scanning and first-boot scans
# are a large part of a cold boot.
foreach ($pref in @(
        @{DisableRealtimeMonitoring = $true}, @{DisableBehaviorMonitoring = $true},
        @{DisableIOAVProtection = $true}, @{DisableScriptScanning = $true},
        @{DisableArchiveScanning = $true}, @{DisableCatchupFullScan = $true},
        @{DisableCatchupQuickScan = $true}, @{DisableScanningNetworkFiles = $true},
        @{MAPSReporting = 0}, @{SubmitSamplesConsent = 2}, @{ScanScheduleDay = 8},
        @{SignatureDisableUpdateOnStartupWithoutEngine = $true},
        @{ExclusionPath = @('C:\')})) {
    try { Set-MpPreference @pref -ErrorAction Stop } catch { Log "WARN: Set-MpPreference $($pref.Keys): $_" }
}
# Explicit exclusions for the CI paths too, in case real-time scanning is
# switched back on (exclusions still apply then): the runner, its work and
# tool cache, temp dirs and Go's build and module caches.
foreach ($x in 'C:\actions-runner', 'C:\r', 'C:\hostedtoolcache', "$env:SystemRoot\Temp", 'C:\Users\cirun\AppData\Local\Temp',
               'C:\Users\cirun\AppData\Local\go-build', 'C:\Users\cirun\go',
               "$env:SystemRoot\ServiceProfiles\NetworkService\AppData\Local") {
    try { Add-MpPreference -ExclusionPath $x -ErrorAction Stop } catch { Log "WARN: Defender exclusion $x : $_" }
}
try {
    $mp = Get-MpComputerStatus -ErrorAction Stop
    Log "Defender: real-time protection enabled=$($mp.RealTimeProtectionEnabled)"
} catch { Log "WARN: Get-MpComputerStatus: $_" }
Log 'Defender scanning off'

# Git for Windows as PortableGit, extracted to C:\Program Files\Git (as on
# the image kept on a real host). Unlike MinGit it carries the full
# usr\bin tools, GNU tar among them. The self-extracting archive takes one
# plain argument string: Windows PowerShell 5.1 mangles quotes inside an
# -ArgumentList array.
$gitRoot = 'C:\Program Files\Git'
$gitSfx = Join-Path $cfg 'PortableGit-64-bit.7z.exe'
Log "extracting $gitSfx to $gitRoot"
$p = Start-Process $gitSfx -PassThru -ArgumentList "-o`"$gitRoot`" -y"
Wait-Step 'PortableGit extract' 600 $p
$git = Join-Path $gitRoot 'cmd\git.exe'
foreach ($f in $git, (Join-Path $gitRoot 'usr\bin\tar.exe')) {
    if (-not (Test-Path $f)) { throw "PortableGit extract is missing $f" }
}
Run $git @('config', '--system', '--add', 'safe.directory', '*')
Run $git @('config', '--system', 'core.longpaths', 'true')
[Environment]::SetEnvironmentVariable('GCM_INTERACTIVE', 'Never', 'Machine')
Log "git: $(& $git --version)"

# CI jobs also expect the in-box tar.exe and Windows PowerShell 5.1.
$tar = "$env:SystemRoot\System32\tar.exe"
if (-not (Test-Path $tar)) { throw "$tar is missing" }
Log "tar: $((& $tar --version | Select-Object -First 1))"
$psv = $PSVersionTable.PSVersion
if ($psv.Major -ne 5 -or $psv.Minor -ne 1) { throw "Windows PowerShell is $psv, expected 5.1" }
Log "Windows PowerShell $psv"

# Console auto-logon on Server Core, for runners that need an interactive
# session. Provisioning sets AutoAdminLogon, DefaultUserName and
# DefaultPassword and reboots; nothing else may stand in the way:
# - local passwords never expire (a changed or expired password makes
#   Winlogon drop AutoAdminLogon);
# - no logon banner, no Ctrl+Alt+Del screen, no idle lock;
# - sconfig does not take over the console session at logon.
Run net.exe @('accounts', '/maxpwage:unlimited')
Set-Reg "$cv\Policies\System" legalnoticecaption '' String
Set-Reg "$cv\Policies\System" legalnoticetext '' String
Set-Reg "$cv\Policies\System" DisableCAD 1
Set-Reg "$cv\Policies\System" InactivityTimeoutSecs 0
try { Set-SConfig -AutoLaunch $false -ErrorAction Stop } catch { Log "WARN: Set-SConfig: $_" }
Log 'console auto-logon prerequisites set'

# PowerShell 7 (the release zip) at C:\Program Files\PowerShell\7, on the
# machine PATH below: @actions/tool-cache unzips with pwsh
# (ZipFile.ExtractToDirectory) when it finds it, which is much faster than
# Windows PowerShell 5.1's Expand-Archive.
$pwshDir = 'C:\Program Files\PowerShell\7'
New-Item -ItemType Directory -Force -Path $pwshDir | Out-Null
Run "$env:SystemRoot\System32\tar.exe" @('-xf', (Join-Path $cfg 'PowerShell-win-x64.zip'), '-C', $pwshDir)
$pwsh = Join-Path $pwshDir 'pwsh.exe'
if (-not (Test-Path $pwsh)) { throw "PowerShell 7 extract is missing $pwsh" }
Log "pwsh: $(& $pwsh -NoProfile -Command '$PSVersionTable.PSVersion.ToString()')"

# zstd and a current curl. System32's curl 8.8.0 fails TLS 1.2 handshakes
# from these VMs (HTTP 000), so curl 8.23 goes first on the machine PATH.
# Each zip holds one top-level folder; its contents are moved into place.
function Expand-Flat([string]$zip, [string]$dest) {
    $tmp = "C:\meda-unpack-$([guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Force -Path $tmp, $dest | Out-Null
    Run "$env:SystemRoot\System32\tar.exe" @('-xf', $zip, '-C', $tmp)
    $top = @(Get-ChildItem $tmp)
    if ($top.Count -ne 1 -or -not $top[0].PSIsContainer) { throw "$zip does not hold exactly one folder" }
    Get-ChildItem $top[0].FullName | Move-Item -Destination $dest -Force
    Remove-Item -Recurse -Force $tmp
}
Expand-Flat (Join-Path $cfg 'zstd-win64.zip') 'C:\Program Files\zstd'
Expand-Flat (Join-Path $cfg 'curl-win64.zip') 'C:\Program Files\curl'
foreach ($f in 'C:\Program Files\zstd\zstd.exe', 'C:\Program Files\curl\bin\curl.exe') {
    if (-not (Test-Path $f)) { throw "missing $f" }
}
Log "zstd: $((& 'C:\Program Files\zstd\zstd.exe' -V) -join ' ')"
Log "curl: $((& 'C:\Program Files\curl\bin\curl.exe' --version | Select-Object -First 1))"

# Machine PATH as on the kept image: curl first (ahead of System32), then
# Git\cmd, PowerShell 7 and zstd at the end. Meda's user-data sets the same.
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
$parts = @('C:\Program Files\curl\bin') + ($machinePath -split ';' | Where-Object {
        $_ -and $_ -notin 'C:\Program Files\curl\bin', 'C:\Program Files\Git\cmd', 'C:\Program Files\PowerShell\7', 'C:\Program Files\zstd'
    }) + @('C:\Program Files\Git\cmd', 'C:\Program Files\PowerShell\7', 'C:\Program Files\zstd')
[Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'Machine')
Log "machine PATH: $($parts -join ';')"

# GitHub Actions runner, baked in so provisioning can skip its ~100 MB
# download. Version and layout are what the provisioner expects: the
# release zip extracted into C:\actions-runner (config.cmd at the top).
# .meda-runner-version tells the provisioner which version is there.
$runnerDir = 'C:\actions-runner'
$runnerVersion = (Get-Content (Join-Path $cfg 'runner-version.txt') -Raw).Trim()
New-Item -ItemType Directory -Force -Path $runnerDir | Out-Null
$t = Get-Date
Run "$env:SystemRoot\System32\tar.exe" @('-xf', (Join-Path $cfg 'actions-runner.zip'), '-C', $runnerDir)
foreach ($f in 'config.cmd', 'run.cmd', 'bin\Runner.Listener.exe') {
    if (-not (Test-Path (Join-Path $runnerDir $f))) { throw "runner extract is missing $f" }
}
Set-Content -Path (Join-Path $runnerDir '.meda-runner-version') -Value $runnerVersion -NoNewline
# Runners configure themselves in place (and may run as another account).
Run icacls.exe @($runnerDir, '/grant', '*S-1-5-32-545:(OI)(CI)M', '/T', '/Q')
Log "actions runner $runnerVersion at $runnerDir ($([int]((Get-Date) - $t).TotalSeconds)s)"

# Windows Time: a VM restored from a snapshot wakes up with the template's
# clock. Poll NTP every 60 s and allow any size of correction, so the clock
# is right within about a minute of a restore (given internet access).
$w32 = 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time'
Set-Reg "$w32\Parameters" Type 'NTP' String
Set-Reg "$w32\Parameters" NtpServer 'time.windows.com,0x9' String
Set-Reg "$w32\TimeProviders\NtpClient" SpecialPollInterval 60
Set-Reg "$w32\Config" MaxPosPhaseCorrection 0xFFFFFFFF
Set-Reg "$w32\Config" MaxNegPhaseCorrection 0xFFFFFFFF
try { Set-Service W32Time -StartupType Automatic -ErrorAction Stop } catch { Log "WARN: W32Time startup type: $_" }
Log 'Windows Time: NTP every 60 s, unlimited correction'

# Runner tool cache with Go pre-seeded, so actions/setup-go finds it
# instead of downloading and unzipping. Layout from @actions/tool-cache:
# <cache>\go\<version>\x64 plus an empty <cache>\go\<version>\x64.complete.
# The cache lives where GitHub's images keep it, C:\hostedtoolcache\windows.
# The runner takes it from RUNNER_TOOL_CACHE, then AGENT_TOOLSDIRECTORY
# (it falls back to _work\_tool under its own install dir); both are set,
# so the cache is found wherever the runner is installed.
$toolCache = 'C:\hostedtoolcache\windows'
$goVersion = (Get-Content (Join-Path $cfg 'go-version.txt') -Raw).Trim()
$goDir = Join-Path $toolCache "go\$goVersion\x64"
$unpack = 'C:\meda-go-unpack'
New-Item -ItemType Directory -Force -Path $unpack, (Split-Path $goDir) | Out-Null
$t = Get-Date
Run "$env:SystemRoot\System32\tar.exe" @('-xf', (Join-Path $cfg 'go.zip'), '-C', $unpack)
if (Test-Path $goDir) { Remove-Item -Recurse -Force $goDir }
Move-Item (Join-Path $unpack 'go') $goDir
Remove-Item -Recurse -Force $unpack
New-Item -ItemType File -Force -Path "$goDir.complete" | Out-Null
$goOut = & (Join-Path $goDir 'bin\go.exe') version
if ($goOut -notlike "go version go$goVersion windows/amd64*") { throw "seeded Go reports '$goOut'" }
Log "tool cache: $goOut at $goDir ($([int]((Get-Date) - $t).TotalSeconds)s)"
foreach ($v in 'RUNNER_TOOL_CACHE', 'AGENT_TOOLSDIRECTORY') {
    [Environment]::SetEnvironmentVariable($v, $toolCache, 'Machine')
}
# Runners may run as other accounts (a service as NETWORK SERVICE); all
# users may add tools to the cache.
Run icacls.exe @($toolCache, '/grant', '*S-1-5-32-545:(OI)(CI)M', '/T', '/Q')
Checkpoint 'configured'
}

if ($stage -ne 'seal') { throw "unknown stage '$stage'" }
$confDir = 'C:\Program Files\Cloudbase Solutions\Cloudbase-Init\conf'
$cbiExe = 'C:\Program Files\Cloudbase Solutions\Cloudbase-Init\Python\Scripts\cloudbase-init.exe'
foreach ($f in $cbiExe, "$confDir\cloudbase-init.conf", "$confDir\cloudbase-init-unattend.conf") {
    if (-not (Test-Path $f)) { throw "missing $f; rerun from the installed checkpoint" }
}
# Image VMs must not run the build stages; boot status reporting starts.
Unregister-ScheduledTask -TaskName 'meda-stage' -Confirm:$false
# The build's one-time autologon leaves AutoLogonCount=0, which makes
# Winlogon ignore AutoAdminLogon later (seen on a real host).
Remove-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon' -Name AutoLogonCount -ErrorAction SilentlyContinue
if ((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon').PSObject.Properties.Name -contains 'AutoLogonCount') {
    throw 'AutoLogonCount is still set'
}
Log 'AutoLogonCount removed'
Enable-ScheduledTask -TaskName 'meda-boot-status' | Out-Null
Remove-Item -Force -ErrorAction SilentlyContinue C:\meda-setup.log

# meda's sysprep answer file. Specialize runs Cloudbase-Init exactly as its
# installer's Unattend.xml does (CloudbaseInitSetup/Unattend.xml in
# cloudbase/cloudbase-init-installer at 514d5acc885665b694bc19126d037b591b3c66d7,
# including the "exit 1" reboot request). oobeSystem skips every OOBE
# page, and gives the built-in Administrator a random password that is
# never stored, so Windows Server has nothing to ask on first boot.
# Windows removes passwords from its cached copy of the answer file.
$adminPw = -join ((48..57) + (65..90) + (97..122) | Get-Random -Count 32 | ForEach-Object { [char]$_ }) + 'Aa1'
$answer = "$medaDir\sysprep-unattend.xml"
Set-Content -Encoding UTF8 -Path $answer -Value @"
<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="generalize">
    <component name="Microsoft-Windows-PnpSysprep" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <PersistAllDeviceInstalls>true</PersistAllDeviceInstalls>
    </component>
  </settings>
  <settings pass="specialize">
    <component name="Microsoft-Windows-Deployment" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add">
          <Order>1</Order>
          <Path>cmd.exe /c ""$cbiExe" --config-file "$confDir\cloudbase-init-unattend.conf" &amp;&amp; exit 1 || exit 2"</Path>
          <Description>Run Cloudbase-Init (meda user-data, network, hostname)</Description>
          <WillReboot>OnRequest</WillReboot>
        </RunSynchronousCommand>
      </RunSynchronous>
    </component>
  </settings>
  <settings pass="oobeSystem">
    <component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <OOBE>
        <HideEULAPage>true</HideEULAPage>
        <HideLocalAccountScreen>true</HideLocalAccountScreen>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>
        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
        <NetworkLocation>Work</NetworkLocation>
        <ProtectYourPC>3</ProtectYourPC>
        <SkipMachineOOBE>true</SkipMachineOOBE>
        <SkipUserOOBE>true</SkipUserOOBE>
      </OOBE>
      <UserAccounts>
        <AdministratorPassword><Value>$adminPw</Value><PlainText>true</PlainText></AdministratorPassword>
      </UserAccounts>
      <TimeZone>UTC</TimeZone>
    </component>
  </settings>
</unattend>
"@
$adminPw = $null
[xml](Get-Content -Raw $answer) | Out-Null  # fail here, not in sysprep, if it is not valid XML

# sysprep runs with /quit, exits 0 once the image is generalized, and this
# script checks the reseal state and powers off itself. The host takes the
# "sysprep" lines plus QEMU exiting as success.
Log 'sysprep: generalize'
$panther = 'C:\Windows\System32\Sysprep\Panther'
# On failure, put sysprep's own error lines on the serial log.
function Dump-SysprepLogs {
    foreach ($f in "$panther\setuperr.log", "$panther\setupact.log") {
        if (Test-Path $f) {
            Log "---- $f (errors) ----"
            Get-Content $f | Select-String -Pattern 'Error|Fail|SYSPRP' | Select-Object -Last 40 |
                ForEach-Object { Log ("  " + $_.Line) }
        } else { Log "---- $f missing ----" }
    }
}
# One plain argument string, and an answer file path without spaces:
# Windows PowerShell 5.1 mangles quotes inside an -ArgumentList array, and
# sysprep rejects the result (seen on a real host).
if ($answer -match ' ') { throw "sysprep answer file path has a space: $answer" }
$p = Start-Process C:\Windows\System32\Sysprep\sysprep.exe -PassThru `
    -ArgumentList "/generalize /oobe /quit /quiet /unattend:$answer"
# Progress: the last line of setupact.log. Any line in setuperr.log is a
# failure; sysprep would otherwise sit there until the budget runs out.
# Wait-Step throws on a non-zero exit code.
try {
    Wait-Step 'sysprep' 900 $p {
        $err = Get-Content "$panther\setuperr.log" -ErrorAction SilentlyContinue | Select-Object -First 3
        if ($err) { throw "sysprep errors: $($err -join ' / ')" }
        (Get-Content "$panther\setupact.log" -Tail 1 -ErrorAction SilentlyContinue) -replace '\s+', ' '
    }
} catch { Dump-SysprepLogs; throw }
# sysprep /quit returns when done; the image state says whether it resealed.
$stateKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State'
$deadline = (Get-Date).AddMinutes(2)
while (($state = (Get-ItemProperty $stateKey -ErrorAction SilentlyContinue).ImageState) -ne 'IMAGE_STATE_GENERALIZE_RESEAL_TO_OOBE') {
    if ((Get-Date) -gt $deadline) {
        Dump-SysprepLogs
        throw "sysprep did not reseal: ImageState=$state; see $panther\setuperr.log"
    }
    Start-Sleep -Seconds 1
}
Log 'sysprep: resealed, shutting down'
$port.Close()
Stop-Computer -Force
# Do not return: the script ending would let the stage runner exit.
Start-Sleep -Seconds 600
