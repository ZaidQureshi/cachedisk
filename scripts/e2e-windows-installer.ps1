<#
.SYNOPSIS
    The Windows installer end to end: cachedisk-setup.exe --quiet installs
    cachedisk, the app and their licences in Program Files with a Start menu
    entry and an entry under Installed apps, installs again over itself, and
    cachedisk app-uninstall takes it all away. Its window opens and draws.

.DESCRIPTION
    Run as administrator (CI runners are), on a PC where cachedisk is not
    installed: it installs and uninstalls for real.
#>
param(
    [Parameter(Mandatory)] [string] $Setup
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$failed = 0
function Check([string] $what, [bool] $ok) {
    if ($ok) { Write-Host "ok: $what" } else { Write-Host "FAILED: $what"; $script:failed++ }
}

$Setup = (Resolve-Path -LiteralPath $Setup).Path
$dir = Join-Path $env:ProgramFiles 'cachedisk'
$key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\cachedisk'
$link = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) '$disk.lnk'
if (Test-Path -LiteralPath $dir) { throw "$dir is there already: run this where cachedisk is not installed" }

# Runs as whoever starts it: Windows would otherwise take any program
# with "setup" in its name for an installer and ask for an administrator.
$bytes = [IO.File]::ReadAllBytes($Setup)
$text = [Text.Encoding]::ASCII.GetString($bytes)
Check 'the manifest asks for no administrator (asInvoker)' ($text -match "requestedExecutionLevel\s+level=.asInvoker.")
$v = (Get-Item -LiteralPath $Setup).VersionInfo
Check "version information ($($v.FileDescription) $($v.FileVersion))" ($v.FileDescription -eq '$disk setup' -and $v.OriginalFilename -eq 'cachedisk-setup.exe')

$temp = [IO.Path]::GetTempPath()
$before = @(Get-ChildItem -LiteralPath $temp -Directory -Filter 'cachedisk-setup-*' -ErrorAction SilentlyContinue).Count

function Install([string] $what) {
    $p = Start-Process -FilePath $Setup -ArgumentList '--quiet' -Wait -PassThru
    Check "$what`: exit code 0 (was $($p.ExitCode))" ($p.ExitCode -eq 0)
}

Install 'install'
foreach ($f in 'cachedisk.exe', 'cachedisk-app.exe', 'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-NOTICES.txt') {
    Check "$f installed" (Test-Path -LiteralPath (Join-Path $dir $f))
}
Check 'Start menu entry' (Test-Path -LiteralPath $link)
Check 'entry under Installed apps' (Test-Path -LiteralPath $key)
if (Test-Path -LiteralPath $key) {
    $entry = Get-ItemProperty -LiteralPath $key
    Write-Host "Installed apps: $($entry.DisplayName) $($entry.DisplayVersion), $($entry.EstimatedSize) KB"
    Check 'Installed apps names $disk' ($entry.DisplayName -eq '$disk')
}
$installed = (& (Join-Path $dir 'cachedisk.exe') --version | Out-String).Trim()
Write-Host "installed: $installed"
Check 'the installed cachedisk runs' ($LASTEXITCODE -eq 0 -and $installed -match '^cachedisk ')

Install 'install again over the same version'
Check 'still installed' (Test-Path -LiteralPath (Join-Path $dir 'cachedisk.exe'))

$after = @(Get-ChildItem -LiteralPath $temp -Directory -Filter 'cachedisk-setup-*' -ErrorAction SilentlyContinue).Count
Check "the unpacked folders are gone ($before before, $after after)" ($after -le $before)

# The window, as the installer opens it, draws and closes.
$app = Join-Path $dir 'cachedisk-app.exe'
$p = Start-Process -FilePath $app -ArgumentList '--setup', '--smoke-test' -Wait -PassThru
Check "the Install window opens and draws (exit $($p.ExitCode))" ($p.ExitCode -eq 0)

& (Join-Path $dir 'cachedisk.exe') app-uninstall
Check 'app-uninstall: exit code 0' ($LASTEXITCODE -eq 0)
Check 'the programs and licences are gone' (-not (Test-Path -LiteralPath (Join-Path $dir 'cachedisk-app.exe')) -and -not (Test-Path -LiteralPath (Join-Path $dir 'LICENSE-MIT')))
Check 'Start menu entry gone' (-not (Test-Path -LiteralPath $link))
Check 'Installed apps entry gone' (-not (Test-Path -LiteralPath $key))

if ($failed) { throw "$failed check(s) failed" }
Write-Host 'All installer checks passed.'
