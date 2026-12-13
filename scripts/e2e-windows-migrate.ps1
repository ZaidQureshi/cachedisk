<#
.SYNOPSIS
    cachedisk migrate end to end on Windows: a drive that nasdisk 0.2.0 set
    up, with nasdisk and its app installed in Program Files, moves to
    cachedisk, with `cachedisk ram-target` standing in for the NAS.

.DESCRIPTION
    nasdisk 0.2.0 installs itself and its app (app-install, from a download
    folder), then its setup makes a drive, as its app does. The script
    checks:

      plan     migrate without --yes says what it would do; nothing changes
      busy     with a file open on the drive, migrate --yes is refused, and
               nothing changes
      undo     a step that fails (CACHEDISK_MIGRATE_FAIL=start, once the new
               service is installed) puts everything back: nasdisk's service
               serves the drive at its letter again, with its file
      migrate  the drive runs as cachedisk-NAME at the same letter, with its
               file; Windows sees the same disk (serial NASDISK...) through
               the same iSCSI target; the service keeps its start type and
               the permission that lets this account mount the drive; the
               folders named nasdisk are renamed cachedisk and the settings'
               paths follow, with names = nasdisk; nasdisk's service,
               program, Start menu entry and Installed apps entry are gone,
               and the $disk app is installed in their place (migrate runs
               from a download folder that has cachedisk-app.exe)
      again    a second migrate finds nothing to do

    Needs administrator rights and the Microsoft iSCSI Initiator. It refuses
    to run where nasdisk or cachedisk is installed or has a drive, and
    removes what it made at the end. For CI runners and test machines, not a
    PC in use.

.PARAMETER Old
    nasdisk.exe as 0.2.0 built it.

.PARAMETER Exe
    cachedisk.exe to test.

.PARAMETER Out
    Folder for the logs and summary.md.
#>
param(
    [Parameter(Mandatory)] [string] $Old,
    [Parameter(Mandatory)] [string] $Exe,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Old = (Resolve-Path $Old).Path
$Exe = (Resolve-Path $Exe).Path
$Summary = Join-Path $Out 'summary.md'
$script:Failed = 0
$script:Runs = 0

function Result([bool] $Ok, [string] $Check, [string] $Detail = '') {
    $r = if ($Ok) { 'PASS' } else { 'FAIL' }
    if (-not $Ok) { $script:Failed++ }
    $d = ($Detail -replace '\|', '/' -replace "`r?`n", ' ').Trim()
    if ($d.Length -gt 400) { $d = $d.Substring(0, 400) + '...' }
    "| $r | $Check | $d |" | Add-Content $Summary
    Write-Host "$r  $Check  $d"
}

# Runs a program with a request on standard input; keeps its output in $Out.
function Invoke-Program([string] $Name, [string] $Program, [string[]] $Arguments, [string] $InputText = '') {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($Program)
    foreach ($a in $Arguments) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $stderr = $p.StandardError.ReadToEndAsync()
    if ($InputText) { $p.StandardInput.Write($InputText) }
    $p.StandardInput.Close()
    $stdout = $p.StandardOutput.ReadToEnd()
    $p.WaitForExit()
    $script:Runs++
    $r = [pscustomobject]@{ Code = $p.ExitCode; Out = $stdout; Err = $stderr.Result }
    $log = Join-Path $Out ('{0:d2}-{1}.txt' -f $script:Runs, $Name)
    "> $(Split-Path $Program -Leaf) $($Arguments -join ' ') (exit $($r.Code))`n$($r.Out)`n--- stderr`n$($r.Err)" | Set-Content $log
    $r
}

# The line a run ended with: "done: ..." or "error: ...".
function Outcome($Run) {
    $m = [regex]::Matches($Run.Out, '(?m)^(done|error): .*$')
    if ($m.Count -gt 0) { $m[$m.Count - 1].Value.Trim() } else { "(no outcome; exit $($Run.Code)) $($Run.Err)".Trim() }
}

function Request([System.Collections.IDictionary] $Pairs) {
    (($Pairs.GetEnumerator() | ForEach-Object { "$($_.Key) = $($_.Value)" }) -join "`n") + "`nend`n"
}

function Wait-Until([scriptblock] $Test, [int] $Seconds) {
    $t = [Diagnostics.Stopwatch]::StartNew()
    while ($t.Elapsed.TotalSeconds -lt $Seconds) {
        if (& $Test) { return $true }
        Start-Sleep -Milliseconds 500
    }
    & $Test
}

$Name = 'e2emig'
$OldService = "nasdisk-$Name"
$NewService = "cachedisk-$Name"
$OldData = Join-Path $env:ProgramData 'nasdisk'
$NewData = Join-Path $env:ProgramData 'cachedisk'
$OldConf = Join-Path $OldData "$Name.conf"
$NewConf = Join-Path $NewData "$Name.conf"
$OldInstalled = Join-Path $env:ProgramFiles 'nasdisk'
$NewInstalled = Join-Path $env:ProgramFiles 'cachedisk'
$OldInstalledExe = Join-Path $OldInstalled 'nasdisk.exe'
$Programs = [Environment]::GetFolderPath('CommonPrograms')
$OldLink = Join-Path $Programs 'nasdisk.lnk'
$NewLink = Join-Path $Programs '$disk.lnk'
$OldKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nasdisk'
$NewKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\cachedisk'
$NasPort = 3271
$NasTarget = 'iqn.2026-12.test.e2e:migrate-nas'
$NasSerial = 'E2EMIG0001'
$NasUser = 'e2e-user'
$NasSecret = 'E2eMigSecret42'
$NasSecretFile = Join-Path $Out 'nas-secret.txt'
# The drive's own iSCSI target, by the name nasdisk gave it.
$LoopTarget = "iqn.2026-12.local.nasdisk:$Name"
# Downloads, as a person has them: nasdisk 0.2.0's and cachedisk's, each
# with a stand-in for its app.
$OldDownload = Join-Path $Out 'nasdisk-0.2.0'
$NewDownload = Join-Path $Out 'cachedisk'
$OldDl = Join-Path $OldDownload 'nasdisk.exe'
$New = Join-Path $NewDownload 'cachedisk.exe'
# This account, and the entry that lets it mount and unmount a drive in the
# service's permissions, as sc sdshow writes it (see e2e-windows-setup.ps1).
$Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$shown = [Security.AccessControl.RawSecurityDescriptor]::new("D:(A;;GA;;;$Sid)").GetSddlForm('Access')
$Written = if ($shown -match '^D:\(A;;GA;;;([^)]+)\)$') { $Matches[1] } else { $Sid }
$MountAce = "(A;;CCLCSWRPLOCRRC;;;$Written)"
$nas = $null
$file = $null
$hash = $null
$oldText = $null
$OldCache = $null

# Where the cache goes, as the app picks it: the suitable local disk with
# the most room. setup puts it in a nasdisk folder at that disk's root, or
# with the settings on the system drive.
$disks = ((Invoke-Program 'local-disks' $Exe @('local-disks', '--json')).Out | ConvertFrom-Json).disks
$cacheDisk = $disks | Where-Object { -not $_.unsuitable -and $_.free_bytes -gt 8GB } |
    Sort-Object free_bytes -Descending | Select-Object -First 1
if (-not $cacheDisk) { Write-Error 'no local disk can hold the cache' }
$onSystem = $cacheDisk.root.TrimEnd('\') -eq $env:SystemDrive
$OldCacheDir = if ($onSystem) { $OldData } else { Join-Path $cacheDisk.root 'nasdisk' }
$NewCacheDir = if ($onSystem) { $NewData } else { Join-Path $cacheDisk.root 'cachedisk' }

$there = @(@($OldData, $NewData, $OldCacheDir, $NewCacheDir, $OldInstalled, $NewInstalled, $OldLink, $NewLink, $OldKey, $NewKey) |
    Where-Object { Test-Path -LiteralPath $_ })
$there += @(Get-Service -Name 'nasdisk-*', 'cachedisk-*' -ErrorAction SilentlyContinue | ForEach-Object Name)
if ($there) {
    Write-Error "nasdisk or cachedisk is set up on this computer ($($there -join ', ')), and this test would change it"
}

"## cachedisk migrate (Windows)`n`nFrom $(& $Old --version) to $(& $Exe --version); the cache on $($cacheDisk.root)`n`n| result | check | detail |`n|---|---|---|" |
    Set-Content $Summary
New-Item -ItemType Directory -Force -Path $OldDownload, $NewDownload | Out-Null
Copy-Item $Old $OldDl
Copy-Item $Old (Join-Path $OldDownload 'nasdisk-app.exe')
Copy-Item $Exe $New
Copy-Item $Exe (Join-Path $NewDownload 'cachedisk-app.exe')

function Get-Setting([string] $Text, [string] $Key) {
    if ($Text -match "(?m)^$Key = (.*)$") { $Matches[1].Trim() } else { '' }
}

# What is not as nasdisk set it up: its service serves the drive at its
# letter with the file, its settings and cache are where they were, and
# nothing of cachedisk's drive is there. Empty when all is as it was.
function Test-AsBefore {
    $why = @()
    $svc = Get-Service $OldService -ErrorAction SilentlyContinue
    if (-not $svc -or $svc.Status -ne 'Running') { $why += "$OldService is $(if ($svc) { $svc.Status } else { 'gone' })" }
    if (-not (Wait-Until { Test-Path $file } 60)) { $why += "$file is not there" }
    elseif ((Get-FileHash $file).Hash -ne $hash) { $why += 'the file differs' }
    if ((Get-Content $OldConf -Raw -ErrorAction SilentlyContinue) -cne $oldText) { $why += "$OldConf changed" }
    if (-not (Test-Path $OldCache)) { $why += "$OldCache is not there" }
    foreach ($p in @($NewData, $NewCacheDir) | Select-Object -Unique) { if (Test-Path $p) { $why += "$p is there" } }
    if (Get-Service $NewService -ErrorAction SilentlyContinue) { $why += "$NewService is there" }
    if (-not ((Test-Path $OldInstalledExe) -and (Test-Path -LiteralPath $OldLink) -and (Test-Path $OldKey))) {
        $why += "nasdisk's install changed"
    }
    $why -join '; '
}

try {
    Write-Host (Get-CimInstance Win32_OperatingSystem).Caption
    $used = (Get-PSDrive -PSProvider FileSystem).Name
    $letter = [char[]]([int][char]'N'..[int][char]'Y') | Where-Object { $used -notcontains [string]$_ } | Select-Object -First 1
    $L1 = "$($letter):"

    # The NAS.
    $NasSecret | Set-Content -Path $NasSecretFile -NoNewline
    $nas = Start-Process -FilePath $Exe -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $Out 'ram-target.out') -RedirectStandardError (Join-Path $Out 'ram-target.log') `
        -ArgumentList @('ram-target', '--listen', "127.0.0.1:$NasPort", '--size', '4G', '--block-size', '4096',
            '--vendor', 'TESTNAS', '--serial', $NasSerial, '--iqn', $NasTarget,
            '--chap-user', $NasUser, '--chap-secret-file', "`"$NasSecretFile`"")
    $up = Wait-Until { (Get-Content (Join-Path $Out 'ram-target.log') -Raw -ErrorAction SilentlyContinue) -match 'serving a' } 15
    Result $up 'the stand-in NAS serves'
    if (-not $up) { throw 'ram-target did not start' }

    # nasdisk 0.2.0, installed as its app installs it, sets the drive up as
    # its app does. at_startup = no: the drive's new service must keep that.
    $r = Invoke-Program 'nasdisk-app-install' $OldDl @('app-install')
    Result ($r.Code -eq 0 -and (Test-Path $OldInstalledExe) -and (Test-Path -LiteralPath $OldLink) -and (Test-Path $OldKey)) 'nasdisk 0.2.0 installs itself and its app' (Outcome $r)
    $req = [ordered]@{
        name            = $Name
        nas_portal      = "127.0.0.1:$NasPort"
        nas_target      = $NasTarget
        nas_serial      = $NasSerial
        nas_chap_user   = $NasUser
        nas_chap_secret = $NasSecret
        cache_dir       = $cacheDisk.root
        cache_size      = '2G'
        log_size        = '256M'
        format          = 'yes'
        mount_at        = $L1
        label           = 'E2E Migrate'
        at_startup      = 'no'
    }
    $r = Invoke-Program 'nasdisk-setup' $OldInstalledExe @('setup') (Request $req)
    $svc = Get-Service $OldService -ErrorAction SilentlyContinue
    $ok = $r.Code -eq 0 -and $svc -and $svc.Status -eq 'Running' -and (Wait-Until { Test-Path "$L1\" } 30)
    Result $ok "nasdisk 0.2.0 sets the drive up at $L1" (Outcome $r)
    if (-not $ok) { throw 'nasdisk 0.2.0 did not set the drive up' }
    $data = [byte[]]::new(48MB)
    [System.Random]::new(11).NextBytes($data)
    $file = "$L1\e2e.bin"
    [IO.File]::WriteAllBytes($file, $data)
    $hash = (Get-FileHash $file).Hash
    $oldText = Get-Content $OldConf -Raw
    $OldCache = Get-Setting $oldText 'cache_path'
    $serial = (Get-Partition -DriveLetter $L1[0] | Get-Disk).SerialNumber
    $sd = (& sc.exe sdshow $OldService) -join ''
    Result ($serial -like 'NASDISK*' -and $sd.Contains($MountAce) -and $OldCache.StartsWith($OldCacheDir)) "the drive's disk is nasdisk's, and this account may mount it" "serial $serial; cache $OldCache; $sd"

    # plan: says what it would do; nothing changes.
    $r = Invoke-Program 'migrate-plan' $New @('migrate')
    $why = Test-AsBefore
    $said = @("moves $OldData to $NewData", "installs $NewService", "deletes the old program in $OldInstalled",
        "removes nasdisk's Start menu entry", 'installs the $disk app in their place')
    if (-not $onSystem) { $said += "moves $OldCacheDir to $NewCacheDir" }
    $missing = @($said | Where-Object { -not $r.Out.Contains($_) })
    Result ($r.Code -eq 0 -and -not $missing -and -not $why) 'plan: migrate says what it would do, and nothing changes' "$(Outcome $r) $(if ($missing) { "missing: $($missing -join ' / ')" }) $why"

    # busy: a file open on the drive; refused, nothing changes.
    $open = [IO.File]::Open($file, 'Open', 'Read', 'ReadWrite')
    try {
        $r = Invoke-Program 'migrate-busy' $New @('migrate', '--yes')
    } finally {
        $open.Dispose()
    }
    $why = Test-AsBefore
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'refused to stop' -and -not $why) 'busy: with a file open on the drive, migrate is refused and nothing changes' "$(Outcome $r) $why"

    # undo: a step fails once the new service is installed; everything goes
    # back.
    $env:CACHEDISK_MIGRATE_FAIL = 'start'
    try {
        $r = Invoke-Program 'migrate-fail' $New @('migrate', '--yes')
    } finally {
        Remove-Item Env:CACHEDISK_MIGRATE_FAIL
    }
    $why = Test-AsBefore
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'everything is as it was before' -and $r.Out -notmatch 'Could not undo' -and -not $why) 'undo: a step that fails puts everything back' "$(Outcome $r) $why"

    # migrate.
    $r = Invoke-Program 'migrate' $New @('migrate', '--yes')
    $svc = Get-Service $NewService -ErrorAction SilentlyContinue
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and $svc -and $svc.Status -eq 'Running' -and $back) "migrate: the drive runs as $NewService, at $L1" (Outcome $r)
    Result ($back -and (Get-FileHash $file).Hash -eq $hash) 'the file reads back intact'
    $disk = if ($back) { Get-Partition -DriveLetter $L1[0] | Get-Disk } else { $null }
    $session = Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $LoopTarget }
    Result ($disk -and $disk.SerialNumber -eq $serial -and $session) 'Windows sees the same disk, through the same iSCSI target' "serial $(if ($disk) { $disk.SerialNumber }); $LoopTarget $(if ($session) { 'logged in' } else { 'not logged in' })"
    $sd = (& sc.exe sdshow $NewService) -join ''
    Result ($svc -and $svc.StartType -eq 'Manual' -and $sd.Contains($MountAce)) 'its service keeps its start type and the permission that lets this account mount it' "$(if ($svc) { $svc.StartType }); $sd"
    $text = Get-Content $NewConf -Raw -ErrorAction SilentlyContinue
    $NewCache = Join-Path $NewCacheDir "$Name-cache.bin"
    $ok = $text -and $text -match '(?m)^names = nasdisk' -and (Get-Setting $text 'cache_path') -eq $NewCache -and
        (Get-Setting $text 'chap_secret_file') -eq (Join-Path $NewData "$Name-chap.txt") -and
        (Get-Setting $text 'nas_chap_secret_file') -eq (Join-Path $NewData "$Name-nas-chap.txt") -and
        (Test-Path $NewCache) -and (Test-Path (Join-Path $NewData "$Name-nas-chap.txt"))
    Result $ok "its settings are in $NewConf, with the new paths and names = nasdisk" (($text -split "`r?`n" | Where-Object { $_ -notmatch '^#' -and $_ }) -join ' / ')
    $left = @(@($OldData, $OldCacheDir, (Join-Path $OldInstalled 'nasdisk.exe'), (Join-Path $OldInstalled 'nasdisk-app.exe'), $OldLink, $OldKey) |
        Select-Object -Unique | Where-Object { Test-Path -LiteralPath $_ })
    if (Get-Service $OldService -ErrorAction SilentlyContinue) { $left += $OldService }
    Result (-not $left) "nasdisk's service, folders, program, Start menu entry and Installed apps entry are gone" "left: $($left -join ', ')"
    $target = if (Test-Path -LiteralPath $NewLink) { (New-Object -ComObject WScript.Shell).CreateShortcut($NewLink).TargetPath } else { '(no entry)' }
    $entry = Get-ItemProperty $NewKey -ErrorAction SilentlyContinue
    Result ($target -eq (Join-Path $NewInstalled 'cachedisk-app.exe') -and $entry -and $entry.DisplayName -eq '$disk') 'the $disk app is installed in their place' "Start menu: $target; Installed apps: $(if ($entry) { $entry.DisplayName })"
    $r = Invoke-Program 'drives' $New @('drives', '--json')
    $j = if ($r.Code -eq 0) { $r.Out | ConvertFrom-Json } else { $null }
    $d = if ($j) { $j.drives | Where-Object { $_.name -eq $Name } } else { $null }
    Result ($d -and $d.service -eq $NewService -and @($j.nasdisk_drives).Count -eq 0) "drives lists $NewService, and no drive of nasdisk's" "$(if ($d) { "$($d.service) $($d.service_state)" }) nasdisk_drives: $(if ($j) { @($j.nasdisk_drives) -join ', ' })"

    # again: nothing to do.
    $r = Invoke-Program 'migrate-again' $New @('migrate', '--yes')
    Result ($r.Code -eq 0 -and (Outcome $r) -match 'nothing that nasdisk set up is left') 'again: a second migrate finds nothing to do' (Outcome $r)
} catch {
    Result $false 'the script ran to the end' "$($_.Exception.Message) at line $($_.InvocationInfo.ScriptLineNumber)"
} finally {
    # The drive, removed by whichever program has it; then the programs.
    if (Get-Service $NewService -ErrorAction SilentlyContinue) {
        Copy-Item (Join-Path $NewData "$Name.log") $Out -ErrorAction SilentlyContinue
        Write-Host "cleanup: $(Outcome (Invoke-Program 'cleanup-remove' $Exe @('remove') "name = $Name`nend`n"))"
    }
    if (Get-Service $OldService -ErrorAction SilentlyContinue) {
        Copy-Item (Join-Path $OldData "$Name.log") $Out -ErrorAction SilentlyContinue
        $p = if (Test-Path $OldInstalledExe) { $OldInstalledExe } else { $OldDl }
        Write-Host "cleanup: $(Outcome (Invoke-Program 'cleanup-remove-nasdisk' $p @('remove') "name = $Name`nend`n"))"
    }
    Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -in @($NasTarget, $LoopTarget) } |
        ForEach-Object { Disconnect-IscsiTarget -SessionIdentifier $_.SessionIdentifier -Confirm:$false -ErrorAction SilentlyContinue }
    if ($nas) { Stop-Process -Id $nas.Id -Force -ErrorAction SilentlyContinue }
    if ((Test-Path $NewKey) -and (Test-Path $New)) { Write-Host "cleanup: $(Outcome (Invoke-Program 'cleanup-app-uninstall' $New @('app-uninstall')))" }
    if ((Test-Path $OldKey) -and (Test-Path $OldDl)) { Write-Host "cleanup: $(Outcome (Invoke-Program 'cleanup-nasdisk-app-uninstall' $OldDl @('app-uninstall')))" }
    # This test made them all: it refuses to run where any was there.
    foreach ($p in @($OldData, $NewData, $OldCacheDir, $NewCacheDir, $OldInstalled, $NewInstalled, $OldLink, $NewLink) | Select-Object -Unique) {
        Remove-Item -LiteralPath $p -Recurse -Force -ErrorAction SilentlyContinue
    }
    foreach ($k in $OldKey, $NewKey) { Remove-Item $k -Recurse -Force -ErrorAction SilentlyContinue }
}

"`n$script:Failed failed." | Add-Content $Summary
if ($script:Failed -gt 0) { exit 1 }
