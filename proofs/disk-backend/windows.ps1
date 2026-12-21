# Phase 0 proofs for the disk backend on Windows (throwaway, never merged).
# Virtual disks (VHDX) with a GPT partition table: an NTFS neighbour with a
# drive letter, and partitions of $disk's type made by New-Partition
# -GptType and by diskpart. Checks that Windows gives ours no letter and no
# volume (also after the disk goes offline and online, and after it is
# detached and attached again), that a standard user can read the layout,
# raw I/O through \\.\PhysicalDriveN inside ours while the neighbour is
# mounted, trim, naming the partition, and the fallback (a basic data
# partition with the hidden and no-drive-letter attributes). Needs admin.
param([Parameter(Mandatory)] [string]$Exe)
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$type = '{1cbecc3d-430e-450e-b7cc-65076847dd58}'
$tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
$work = Join-Path $tmp 'disk-proofs'
New-Item -ItemType Directory -Force $work | Out-Null
$script:failed = $false
$script:vhds = @()

function Say($s) { Write-Host $s }
function Ok($s) { Write-Host "ok: $s" }
function Note($s) { Write-Host "note: $s" }
function Fail($s) { Write-Host "FAIL: $s"; $script:failed = $true }
function Proof {
    & $Exe @args | Out-Host
    if ($LASTEXITCODE -ne 0) { $script:failed = $true }
}
# Not named DiskPart: PowerShell names ignore case, so a function of that name
# would hide diskpart.exe and call itself.
function Invoke-Script([string[]]$Lines, [string]$Name) {
    $f = Join-Path $work "$Name.txt"
    $Lines | Set-Content -Encoding ascii $f
    diskpart.exe /s $f | Out-Host
    return ($LASTEXITCODE -eq 0)
}
function New-TestDisk([string]$Name, [int]$Mb) {
    $vhd = Join-Path $work "$Name.vhdx"
    if (-not (Invoke-Script @("create vdisk file=`"$vhd`" maximum=$Mb type=expandable", "select vdisk file=`"$vhd`"", "attach vdisk") "$Name-create")) {
        throw "diskpart could not make and attach $vhd"
    }
    $script:vhds += $vhd
    Start-Sleep 2
    $n = (Get-DiskImage -ImagePath $vhd).Number
    if ($null -eq $n) { throw "no disk number for $vhd" }
    return @{ Vhd = $vhd; Number = [int]$n }
}
function Show-Partitions([int]$N) {
    Get-Partition -DiskNumber $N | Format-Table PartitionNumber, Type, GptType, DriveLetter, Offset, Size, IsHidden, NoDefaultDriveLetter, @{ n = 'AccessPaths'; e = { $_.AccessPaths -join ' ' } } -AutoSize | Out-Host
}
function Get-Ours([int]$N) {
    Get-Partition -DiskNumber $N | Where-Object { $_.GptType -eq $type } | Select-Object -First 1
}
function Has-Letter($P) { return ($P.DriveLetter -and [int][char]$P.DriveLetter -ne 0) }
function Check-Ours([int]$N, [string]$When) {
    $p = Get-Ours $N
    if (-not $p) { Fail "no partition of our type on disk $N $When"; return $null }
    if (Has-Letter $p) { Fail "our partition got letter $($p.DriveLetter) $When" } else { Ok "our partition has no letter $When" }
    $vol = $null
    try { $vol = Get-Volume -Partition $p -ErrorAction Stop } catch {}
    if ($vol) { Fail "our partition has a volume $When`: $($vol | Out-String)" } else { Ok "Get-Volume finds no volume on our partition $When" }
    Proof check-free $N $p.Offset $p.Size
    return $p
}

try {
    Say '== system'
    (Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version, BuildNumber | Format-List | Out-String).Trim() | Out-Host
    Say "automount: $((mountvol /? | Select-String -Pattern 'automount' -SimpleMatch | Select-Object -First 1))"

    Say '== disk A: Storage cmdlets, an NTFS neighbour with a letter, and New-Partition -GptType'
    $diskA = New-TestDisk 'a' 1024
    $na = $diskA.Number
    Initialize-Disk -Number $na -PartitionStyle GPT
    $ntfs = New-Partition -DiskNumber $na -Size 256MB -AssignDriveLetter
    Format-Volume -Partition $ntfs -FileSystem NTFS -NewFileSystemLabel Neighbour -Confirm:$false | Out-Null
    $ntfs = Get-Partition -DiskNumber $na -PartitionNumber $ntfs.PartitionNumber
    $letter = $ntfs.DriveLetter
    Set-Content "${letter}:\hello.txt" 'neighbour'
    Ok "an NTFS neighbour at ${letter}:"
    try {
        $p = New-Partition -DiskNumber $na -Size 512MB -GptType $type
        Ok "New-Partition -GptType $type made partition $($p.PartitionNumber)"
    } catch { Fail "New-Partition -GptType: $_" }
    Show-Partitions $na
    $ours = Check-Ours $na 'after New-Partition'
    if ($ours) {
        Proof layout $na
        Proof layout-restricted $na
        Proof volumes $na
        Proof rw $na $ours.Offset $ours.Size
        Proof deny $na ($ntfs.Offset + 1MB)
        Proof trim $na ($ours.Offset + 64MB) (4MB)
        Proof name $na $ours.PartitionNumber 'cachedisk proof'
        Proof layout $na
        if ((Get-Content "${letter}:\hello.txt") -eq 'neighbour') { Ok 'the neighbour is still mounted with its file after the layout change' } else { Fail 'the neighbour lost its file' }

        Say '== disk A offline, then online again'
        Set-Disk -Number $na -IsOffline $true
        Start-Sleep 2
        Set-Disk -Number $na -IsOffline $false
        Start-Sleep 4
        Show-Partitions $na
        $null = Check-Ours $na 'after offline and online'

        Say '== disk A detached and attached again, as a disk that arrives'
        Dismount-DiskImage -ImagePath $diskA.Vhd | Out-Null
        Start-Sleep 2
        Mount-DiskImage -ImagePath $diskA.Vhd | Out-Null
        Start-Sleep 5
        $na = [int](Get-DiskImage -ImagePath $diskA.Vhd).Number
        Show-Partitions $na
        $ours = Check-Ours $na 'after attaching again'
        if ($ours) {
            Proof verify $na $ours.Offset $ours.Size
            Proof layout $na
        }
        $n2 = Get-Partition -DiskNumber $na -PartitionNumber $ntfs.PartitionNumber
        if (-not (Has-Letter $n2)) {
            Note 'the neighbour came back without a letter; giving it one to check it'
            Add-PartitionAccessPath -DiskNumber $na -PartitionNumber $ntfs.PartitionNumber -AssignDriveLetter
            $n2 = Get-Partition -DiskNumber $na -PartitionNumber $ntfs.PartitionNumber
        }
        $l = $n2.DriveLetter
        if ((Get-Content "${l}:\hello.txt") -eq 'neighbour') { Ok "the neighbour is back at ${l}: with its file" } else { Fail 'the neighbour lost its file' }
        $scan = Repair-Volume -DriveLetter $l -Scan
        if ("$scan" -eq 'NoErrorsFound') { Ok 'chkdsk scan of the neighbour: no errors' } else { Fail "chkdsk scan of the neighbour: $scan" }
    }

    Say '== disk B: diskpart, create partition with id= and set id='
    $diskB = New-TestDisk 'b' 1024
    $nb = $diskB.Number
    if (Invoke-Script @("select disk $nb", 'convert gpt', 'create partition primary size=256', 'format fs=ntfs quick label=NeighbourB', 'assign', 'create partition primary size=256 id=1cbecc3d-430e-450e-b7cc-65076847dd58') 'b-create') {
        Ok 'diskpart create partition primary id=<our type>'
    } else { Fail 'diskpart create partition primary id=<our type>' }
    if (Invoke-Script @("select disk $nb", 'create partition primary size=128', 'set id=1cbecc3d-430e-450e-b7cc-65076847dd58 override') 'b-setid') {
        Ok 'diskpart set id=<our type>'
    } else { Note 'diskpart set id=<our type> failed' }
    Show-Partitions $nb
    $count = @(Get-Partition -DiskNumber $nb | Where-Object { $_.GptType -eq $type }).Count
    Say "note: $count partitions of our type on disk B"
    $null = Check-Ours $nb 'made by diskpart'

    Say '== disk C: the fallback, a basic data partition with the no-drive-letter and hidden attributes'
    $diskC = New-TestDisk 'c' 512
    $nc = $diskC.Number
    Initialize-Disk -Number $nc -PartitionStyle GPT
    $bd = New-Partition -DiskNumber $nc -Size 128MB
    try { Set-Partition -DiskNumber $nc -PartitionNumber $bd.PartitionNumber -NoDefaultDriveLetter $true; Ok 'Set-Partition -NoDefaultDriveLetter' } catch { Fail "Set-Partition -NoDefaultDriveLetter: $_" }
    try { Set-Partition -DiskNumber $nc -PartitionNumber $bd.PartitionNumber -IsHidden $true; Ok 'Set-Partition -IsHidden' } catch { Note "Set-Partition -IsHidden: $_" }
    Show-Partitions $nc
    Proof layout $nc
    Set-Disk -Number $nc -IsOffline $true
    Start-Sleep 2
    Set-Disk -Number $nc -IsOffline $false
    Start-Sleep 4
    Show-Partitions $nc
    $bd = Get-Partition -DiskNumber $nc -PartitionNumber $bd.PartitionNumber
    if (Has-Letter $bd) { Fail "the fallback partition got letter $($bd.DriveLetter)" } else { Ok 'the fallback partition has no letter after offline and online' }
    $vol = $null
    try { $vol = Get-Volume -Partition $bd -ErrorAction Stop } catch {}
    if ($vol) { Note "the fallback partition has a volume (as expected for basic data): $($vol.Path) $($vol.FileSystemType)" } else { Note 'the fallback partition has no volume' }

    Say '== Set-Partition -GptType on another basic data partition'
    $bd2 = New-Partition -DiskNumber $nc -Size 128MB
    try {
        Set-Partition -DiskNumber $nc -PartitionNumber $bd2.PartitionNumber -GptType $type
        Ok 'Set-Partition -GptType changes a partition to our type'
    } catch { Note "Set-Partition -GptType: $_" }
    Show-Partitions $nc
} catch {
    Fail "the script stopped: $_ at $($_.InvocationInfo.PositionMessage)"
} finally {
    foreach ($v in $script:vhds) { try { Dismount-DiskImage -ImagePath $v | Out-Null } catch {} }
}

if ($script:failed) { Say 'SOME PROOFS FAILED'; exit 1 }
Say 'ALL PROOFS HELD'
