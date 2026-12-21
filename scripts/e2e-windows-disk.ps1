<#
.SYNOPSIS
    A drive on a disk partition (the disk backend), end to end on Windows:
    set up on a virtual disk, used, crashed, its disk pulled and returned,
    removed, and set up again on the same partition.

.DESCRIPTION
    A virtual disk (a 1600 MiB VHDX that diskpart makes and attaches)
    stands in for a second disk of the computer: GPT, a 256 MiB NTFS
    partition with a letter, then free space. The script checks:

      volumes   volumes disk offers the free space on the virtual disk, and
                nothing on the disk Windows runs from
      setup     setup with backend = disk on the free space: a partition of
                cachedisk's type, with no letter and no volume, named after
                the drive; the NTFS partition beside it keeps its letter and
                its file; the drive is mounted at the letter asked for
      write     files copied to the drive verify after it is unmounted and
                mounted again
      crash     the service's process is killed during a copy: Windows
                starts the service again, the copy finishes, every file
                verifies
      pull      the virtual disk is detached during a copy and attached
                again: the drive keeps working from its cache, writes
                everything back once the partition is there again, and
                every file verifies
      remove    everything is written back, the drive's files and service
                are gone, the partition stays and volumes disk offers it to
                keep, released
      keep      setup again on that partition keeps every file
      check     backend-check passes on the partition, writing through the
                whole disk only inside it: the NTFS partition beside it
                keeps its file

    Needs administrator rights and the Microsoft iSCSI Initiator. It
    installs and removes the service cachedisk-e2edisk, writes to
    ProgramData\cachedisk, and attaches a virtual disk. For CI runners and
    test machines, not a PC in use.

.PARAMETER Exe
    cachedisk.exe to test.

.PARAMETER Out
    Folder for the logs, the virtual disk and summary.md.
#>
param(
    [Parameter(Mandatory)] [string] $Exe,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Out = (Resolve-Path $Out).Path
$Exe = (Resolve-Path $Exe).Path
$Summary = Join-Path $Out 'summary.md'
"## A drive on a disk partition (Windows)`n`n| result | check | detail |`n|---|---|---|" | Set-Content $Summary
$script:Failed = 0
$script:Runs = 0

function Result([bool] $Ok, [string] $Check, [string] $Detail = '') {
    $r = if ($Ok) { 'PASS' } else { 'FAIL' }
    if (-not $Ok) { $script:Failed++ }
    $d = ($Detail -replace '\|', '/' -replace "`r?`n", ' ').Trim()
    if ($d.Length -gt 300) { $d = $d.Substring(0, 300) + '...' }
    "| $r | $Check | $d |" | Add-Content $Summary
    Write-Host "$r  $Check  $d"
}

# Runs cachedisk with a request on standard input; keeps its output in $Out.
function Invoke-Cachedisk([string] $Name, [string[]] $Arguments, [string] $InputText = '') {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($Exe)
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
    "> cachedisk $($Arguments -join ' ') (exit $($r.Code))`n$($r.Out)`n--- stderr`n$($r.Err)" | Set-Content $log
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
    [bool](& $Test)
}

function Invoke-Diskpart([string] $Name, [string] $Script) {
    $f = Join-Path $Out "diskpart-$Name.txt"
    $Script | Set-Content -Path $f -Encoding ascii
    $o = & diskpart.exe /s $f 2>&1
    "> diskpart ($Name, exit $LASTEXITCODE)`n$($o -join "`n")" | Add-Content (Join-Path $Out 'diskpart.log')
    if ($LASTEXITCODE -ne 0) { throw "diskpart ($Name): $($o -join ' ')" }
}

$Name = 'e2edisk'
$Service = "cachedisk-$Name"
$ProgramData = Join-Path $env:ProgramData 'cachedisk'
$Conf = Join-Path $ProgramData "$Name.conf"
$Status = Join-Path $ProgramData "$Name.status"
$Vhd = Join-Path $Out 'disk.vhdx'
$OurType = '{1cbecc3d-430e-450e-b7cc-65076847dd58}'
$Src = Join-Path $Out 'src'
$attached = $false

# The virtual disk's number, once Windows shows it.
function Get-TestDisk {
    $i = Get-DiskImage -ImagePath $Vhd -ErrorAction SilentlyContinue
    if ($i -and $i.Attached -and $null -ne $i.Number) { Get-Disk -Number $i.Number -ErrorAction SilentlyContinue }
}

# What hello.txt on the NTFS partition beside the drive's says, found by
# its label on the test disk: once the disk is attached again without
# letters, it has none.
function Read-Neighbour {
    $d = Get-TestDisk
    if (-not $d) { return $null }
    $v = Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | Get-Volume -ErrorAction SilentlyContinue |
        Where-Object { $_.FileSystemLabel -eq 'e2edata' } | Select-Object -First 1
    if (-not $v) { return $null }
    try { [IO.File]::ReadAllText("$($v.Path)hello.txt").Trim() } catch { $null }
}

# A value of the drive's status file.
function Get-Status([string] $Key) {
    $line = Get-Content $Status -ErrorAction SilentlyContinue | Where-Object { $_ -like "$Key = *" } | Select-Object -First 1
    if ($line) { $line.Substring($Key.Length + 3) } else { '' }
}

function Get-Picks {
    $r = Invoke-Cachedisk 'volumes' @('volumes', 'disk', '--json')
    if ($r.Code -ne 0) { throw "volumes disk: $($r.Err)" }
    @(($r.Out | ConvertFrom-Json).volumes)
}

# The data: a 40 MiB file and a hundred small ones, with their hashes.
function New-Data {
    New-Item -ItemType Directory -Force -Path (Join-Path $Src 'small') | Out-Null
    $rng = [System.Random]::new(11)
    $big = [byte[]]::new(40MB)
    $rng.NextBytes($big)
    [IO.File]::WriteAllBytes((Join-Path $Src 'big.bin'), $big)
    foreach ($i in 1..100) {
        $b = [byte[]]::new($rng.Next(1, 300000))
        $rng.NextBytes($b)
        [IO.File]::WriteAllBytes((Join-Path $Src "small\f-$i.bin"), $b)
    }
    $script:Hashes = @{}
    foreach ($f in Get-ChildItem $Src -Recurse -File) {
        $script:Hashes[$f.FullName.Substring($Src.Length)] = (Get-FileHash $f.FullName).Hash
    }
}

# Whether every file of the data is in $Dir with its hash; the ones that
# are not.
function Test-Data([string] $Dir) {
    $bad = @()
    foreach ($k in $script:Hashes.Keys) {
        $p = $Dir + $k
        if (-not (Test-Path $p) -or (Get-FileHash $p).Hash -ne $script:Hashes[$k]) { $bad += $k }
    }
    $bad
}

# Unmounts the drive and mounts it again (what the app's buttons do), so
# that reads reach it.
function Restart-Drive {
    $r = Invoke-Cachedisk 'stop' @('stop', '-c', $Conf)
    if ($r.Code -ne 0) { return "stop: $(Outcome $r) $($r.Err)" }
    $r = Invoke-Cachedisk 'start' @('service', 'start', '-c', $Conf)
    if ($r.Code -ne 0) { return "service start: $(Outcome $r) $($r.Err)" }
    if (-not (Wait-Until { Test-Path "$L1\" } 90)) { return "$L1 did not come back" }
    ''
}

# Copies the data to $L1\$Name in a job while $Action runs; the copy's
# error, if any.
function Copy-During([string] $Dir, [scriptblock] $Action) {
    $job = Start-Job -ScriptBlock {
        param($From, $To)
        $ErrorActionPreference = 'Stop'
        Copy-Item -Path $From -Destination $To -Recurse
        # Everything on the drive, not in Windows' cache: as sync does.
        Write-VolumeCache -DriveLetter $To[0]
    } -ArgumentList $Src, "$L1\$Dir"
    Start-Sleep -Seconds 1
    & $Action
    $null = Wait-Job $job -Timeout 600
    $err = if ($job.State -eq 'Completed') { '' } else { "the copy is $($job.State): $((Receive-Job $job -ErrorAction SilentlyContinue 2>&1) -join ' ')" }
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    $err
}

try {
    & $Exe --version
    Write-Host (Get-CimInstance Win32_OperatingSystem).Caption
    if (Get-Service $Service -ErrorAction SilentlyContinue) { throw "the service $Service exists already" }

    # Where the cache goes, and a free letter for the drive.
    $disks = ((Invoke-Cachedisk 'local-disks' @('local-disks', '--json')).Out | ConvertFrom-Json).disks
    $cacheDisk = $disks | Where-Object { -not $_.unsuitable -and $_.free_bytes -gt 8GB } |
        Sort-Object free_bytes -Descending | Select-Object -First 1
    if (-not $cacheDisk) { throw 'no local disk can hold the cache' }
    $used = (Get-PSDrive -PSProvider FileSystem).Name
    $L1 = "$([char[]]([int][char]'N'..[int][char]'Y') | Where-Object { $used -notcontains [string]$_ } | Select-Object -First 1):"
    New-Data

    # The test disk: GPT, an NTFS partition with a letter, free space.
    Invoke-Diskpart 'attach' "create vdisk file=`"$Vhd`" maximum=1600 type=expandable`nselect vdisk file=`"$Vhd`"`nattach vdisk"
    $attached = $true
    $null = Wait-Until { Get-TestDisk } 30
    $disk = Get-TestDisk
    if (-not $disk) { throw 'Windows does not show the virtual disk' }
    $n = $disk.Number
    if ($disk.IsOffline) { Set-Disk -Number $n -IsOffline $false }
    if ($disk.IsReadOnly) { Set-Disk -Number $n -IsReadOnly $false }
    Initialize-Disk -Number $n -PartitionStyle GPT
    $p = New-Partition -DiskNumber $n -Size 256MB -AssignDriveLetter
    Format-Volume -Partition $p -FileSystem NTFS -NewFileSystemLabel 'e2edata' -Confirm:$false | Out-Null
    $p = Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber
    $DataAt = "$($p.DriveLetter):"
    'neighbour' | Set-Content "$DataAt\hello.txt"
    $layout = Get-Partition -DiskNumber $n | ForEach-Object { "$($_.PartitionNumber) $($_.Type) $($_.Size)" }
    Result ($p.DriveLetter -and (Test-Path "$DataAt\hello.txt")) 'a virtual disk with an NTFS partition and free space' "disk $n; $($layout -join ', '); NTFS at $DataAt"

    # volumes: the free space is offered; the disk Windows runs from is not.
    $picks = Get-Picks
    $free = $picks | Where-Object { $_.pick.disk_pick -like "free:$($n):*" -and -not $_.blocked } | Select-Object -First 1
    Result ([bool]$free) 'volumes disk offers the free space' $(if ($free) { "$($free.pick.disk_pick): $($free.title)" } else { ($picks | ForEach-Object { $_.pick.disk_pick }) -join ', ' })
    if (-not $free) { throw 'no free space offered' }
    $sys = (Get-Partition -DriveLetter $env:SystemDrive[0]).DiskNumber
    $open = @($picks | Where-Object { $_.pick.disk_pick -match "^(whole|free|part):$($sys):" -and -not $_.blocked })
    $why = ($picks | Where-Object { $_.pick.disk_pick -match "^(whole|free|part):$($sys):" } | Select-Object -First 1).blocked
    Result ($open.Count -eq 0) 'nothing on the disk Windows runs from can be picked' $(if ($open.Count) { ($open | ForEach-Object { $_.pick.disk_pick }) -join ', ' } else { "disk $($sys): $why" })

    # setup on the free space.
    $req = [ordered]@{
        name       = $Name
        backend    = 'disk'
        disk_pick  = $free.pick.disk_pick
        cache_dir  = $cacheDisk.root
        cache_size = '1G'
        log_size   = '256M'
        format     = 'yes'
        mount_at   = $L1
    }
    $t = [Diagnostics.Stopwatch]::StartNew()
    # Named on the command line as the app names it (volumes' named).
    $r = Invoke-Cachedisk 'setup' @('setup', $Name, $free.named) (Request $req)
    $ok = $r.Code -eq 0 -and (Outcome $r) -eq "done: the drive $Name is set up and mounted at $L1"
    Result $ok 'setup makes a drive on the free space' ("{0} ({1:n0} s)" -f (Outcome $r), $t.Elapsed.TotalSeconds)
    if (-not $ok) { throw 'setup failed' }
    $guid = ((Get-Content $Conf | Where-Object { $_ -like 'disk_partition = *' }) -replace '^disk_partition = ', '').Trim()
    $ours = Get-Partition -DiskNumber $n | Where-Object { $_.Guid -and $_.Guid.Trim('{}') -eq $guid }
    $vol = if ($ours) { Get-Volume -Partition $ours -ErrorAction SilentlyContinue } else { $null }
    $keep = Get-Picks | Where-Object { $_.pick.disk_pick -like "keep:$($n):*:$guid" }
    Result ($ours -and $ours.GptType -eq $OurType -and -not $ours.DriveLetter -and -not $vol -and $keep -and $keep.detail -match "`"cachedisk $Name`"" -and $keep.in_use_by -eq $Name) "a partition of cachedisk's type, named after the drive, with no letter or volume" $(if ($ours) { "partition $($ours.PartitionNumber), $($ours.GptType), letter '$($ours.DriveLetter)', volume: $([bool]$vol); $($keep.detail); in use by $($keep.in_use_by)" } else { "no partition $guid" })
    Result ((Get-Content "$DataAt\hello.txt" -ErrorAction SilentlyContinue) -eq 'neighbour') 'the NTFS partition beside it keeps its letter and file' $DataAt
    $v = Get-Volume -DriveLetter $L1[0] -ErrorAction SilentlyContinue
    Result ($v -and $v.FileSystem -eq 'NTFS') "an NTFS volume is at $L1" $(if ($v) { "$($v.FileSystem) $($v.Size)" } else { 'no volume' })

    # write: a copy verifies after the drive is unmounted and mounted again.
    Copy-Item -Path $Src -Destination "$L1\w" -Recurse
    $err = Restart-Drive
    $bad = if ($err) { @() } else { @(Test-Data "$L1\w") }
    Result (-not $err -and $bad.Count -eq 0) 'a copy verifies after an unmount and a mount' "$err$(if ($bad.Count) { "differ: $($bad -join ', ')" })"

    # crash: the service's process is killed during a copy.
    $crash = {
        $svcPid = (Get-CimInstance Win32_Service -Filter "Name='$Service'").ProcessId
        Stop-Process -Id $svcPid -Force
        $script:CrashBack = Wait-Until {
            $s = Get-CimInstance Win32_Service -Filter "Name='$Service'"
            $s.State -eq 'Running' -and $s.ProcessId -ne $svcPid -and (Get-Status 'state') -eq 'serving'
        } 60
        $script:CrashPid = $svcPid
    }
    $err = Copy-During 'c' $crash
    Result ($script:CrashBack) 'Windows starts the killed service again, and it serves' "pid $script:CrashPid -> $((Get-CimInstance Win32_Service -Filter "Name='$Service'").ProcessId)"
    Result (-not $err) 'the copy during the crash finishes' $err
    $err = Restart-Drive
    $bad = if ($err) { @() } else { @(Test-Data "$L1\c") }
    Result (-not $err -and $bad.Count -eq 0) 'every file of that copy verifies' "$err$(if ($bad.Count) { "differ: $($bad -join ', ')" })"

    # pull: the virtual disk is detached during a copy and attached again.
    $pull = {
        $t0 = [Diagnostics.Stopwatch]::StartNew()
        Dismount-DiskImage -ImagePath $Vhd | Out-Null
        $script:PullDown = if (Wait-Until { (Get-Status 'nas') -like 'down*' } 60) { Get-Status 'nas' } else { '' }
        Start-Sleep -Seconds 5
        Mount-DiskImage -ImagePath $Vhd -NoDriveLetter | Out-Null
        $null = Wait-Until { Get-TestDisk } 30
        $d = Get-TestDisk
        if ($d -and $d.IsOffline) { Set-Disk -Number $d.Number -IsOffline $false }
        $script:PullDisk = if ($d) { $d.Number } else { '?' }
        $script:PullUp = Wait-Until { (Get-Status 'nas') -eq 'up' } 120
        $script:PullSecs = [int]$t0.Elapsed.TotalSeconds
    }
    $err = Copy-During 'p' $pull
    Result ($script:PullDown -and $script:PullUp) 'the drive waits while its disk is away, and carries on when it is back' "away: '$script:PullDown'; back as disk $script:PullDisk; up again: $script:PullUp after $script:PullSecs s"
    # What the drive said meanwhile names the disk, not a NAS.
    $said = Get-Content -LiteralPath (Join-Path $ProgramData "$Name.log") -Raw -ErrorAction SilentlyContinue
    Result ($script:PullDown -notmatch 'NAS' -and $said -match ' disk link down: ') 'the status and the drive''s log name the disk, not a NAS' "away: '$script:PullDown'"
    Result (-not $err) 'the copy while the disk was away finishes' $err
    $empty = Wait-Until { (Get-Status 'log_used_bytes') -eq '0' } 120
    Result $empty 'everything is written back to the partition' "write log: $(Get-Status 'log')"
    $err = Restart-Drive
    $bad = if ($err) { @() } else { @(Test-Data "$L1\p") }
    Result (-not $err -and $bad.Count -eq 0) 'every file of that copy verifies' "$err$(if ($bad.Count) { "differ: $($bad -join ', ')" })"

    # remove: everything is written back; the partition stays.
    Copy-Item (Join-Path $ProgramData "$Name.log") (Join-Path $Out 'service-1.log') -ErrorAction SilentlyContinue
    $r = Invoke-Cachedisk 'remove' @('remove') "name = $Name`nend`n"
    $left = @($Conf, $Status) | Where-Object { Test-Path $_ }
    $svc = Get-Service $Service -ErrorAction SilentlyContinue
    Result ($r.Code -eq 0 -and (Outcome $r) -eq "done: the drive $Name is removed; its volume on the disk keeps everything it holds" -and -not $left -and -not $svc) 'remove writes everything back and takes the drive away' "$(Outcome $r); left: $($left -join ', ')"
    $keep = Get-Picks | Where-Object { $_.pick.disk_pick -like "keep:*:*:$guid" -and -not $_.blocked } | Select-Object -First 1
    Result ($keep -and $keep.contents.kind -eq 'cachedisk' -and $keep.contents.label -eq $Name -and -not $keep.contents.dirty) 'the partition stays, released, and is offered to keep' $(if ($keep) { "$($keep.pick.disk_pick): $($keep.contents.kind) '$($keep.contents.label)' dirty=$($keep.contents.dirty)" } else { 'not offered' })

    # keep: setup again on the partition keeps every file.
    if ($keep) {
        $again = [ordered]@{}
        foreach ($k in $req.Keys) { $again[$k] = $req[$k] }
        $again.disk_pick = $keep.pick.disk_pick
        $again.format = 'no'
        $r = Invoke-Cachedisk 'setup-keep' @('setup', $Name, $keep.named) (Request $again)
        Result ($r.Code -eq 0 -and $r.Out -match 'keeping what it holds' -and (Outcome $r) -match '^done: ') 'setup again keeps what the partition holds' (Outcome $r)
        $null = Wait-Until { Test-Path "$L1\w" } 60
        $bad = @()
        foreach ($d in @('w', 'c', 'p')) { $bad += @(Test-Data "$L1\$d" | ForEach-Object { "$d$_" }) }
        Result ($bad.Count -eq 0) 'every file reads back from the partition, through a new cache' $(if ($bad.Count) { "differ: $($bad -join ', ')" } else { 'w, c and p' })
        $r = Invoke-Cachedisk 'remove-again' @('remove') "name = $Name`nend`n"
        Result ($r.Code -eq 0 -and -not (Get-Service $Service -ErrorAction SilentlyContinue)) 'remove again' (Outcome $r)
    }

    # check: backend-check on the partition, by a settings file of its own.
    # It holds the drive, so it is refused unless its data may go.
    $CheckConf = Join-Path $Out 'check.conf'
    "backend = disk`ndisk_partition = $guid`ncache_path = $(Join-Path $Out 'check-cache.bin')`nname = e2echeck`n" |
        Set-Content $CheckConf
    $r = Invoke-Cachedisk 'backend-check-refused' @('backend-check', '-c', $CheckConf)
    Result ($r.Code -ne 0 -and $r.Err -match 'holds cachedisk volume') 'backend-check refuses a partition that holds a drive' $r.Err.Trim()
    $r = Invoke-Cachedisk 'backend-check' @('backend-check', '-c', $CheckConf, '--yes-destroy-data')
    # Not $failed: PowerShell's names ignore case, and that one is the
    # count of failed checks.
    $checkFails = @([regex]::Matches($r.Out, '(?m)^FAILED .*$') | ForEach-Object { $_.Value })
    Result ($r.Code -eq 0 -and $r.Out -match '(?m)^backend-check passed') 'backend-check passes on the partition' $(if ($checkFails.Count) { $checkFails -join '; ' } else { (($r.Out -split "`n") | Where-Object { $_ -match '^(ok|warning) ' }) -join '; ' })
    $hello = Read-Neighbour
    Result ($hello -eq 'neighbour') 'the NTFS partition beside it still has its file' "hello.txt: '$hello'"
    $blank = Get-Picks | Where-Object { $_.pick.disk_pick -like "keep:*:*:$guid" } | Select-Object -First 1
    Result ($blank -and $blank.contents.kind -eq 'blank') 'the partition reads as blank afterwards' $(if ($blank) { $blank.contents.kind } else { 'not listed' })
} catch {
    Result $false 'the test ran to its end' "$($_.Exception.Message) at line $($_.InvocationInfo.ScriptLineNumber)"
} finally {
    Copy-Item (Join-Path $ProgramData "$Name.log") (Join-Path $Out 'service-2.log') -ErrorAction SilentlyContinue
    if (Get-Service $Service -ErrorAction SilentlyContinue) {
        Invoke-Cachedisk 'uninstall' @('service', 'uninstall', '-c', $Conf) | Out-Null
    }
    foreach ($f in @($Conf, $Status, (Join-Path $ProgramData "$Name.log"), (Join-Path $ProgramData "$Name-chap.txt"))) {
        Remove-Item $f -Force -ErrorAction SilentlyContinue
    }
    if ($attached) {
        Dismount-DiskImage -ImagePath $Vhd -ErrorAction SilentlyContinue | Out-Null
        Remove-Item $Vhd -Force -ErrorAction SilentlyContinue
    }
    "`n$(if ($script:Failed) { "$script:Failed check(s) failed." } else { 'Every check passed.' })" | Add-Content $Summary
}
if ($script:Failed) { exit 1 }
