<#
.SYNOPSIS
    Builds cachedisk-setup.exe, the Windows installer, around a cachedisk.exe
    and a cachedisk-app.exe that are built (and, for a release, signed)
    already.

.DESCRIPTION
    Puts the two programs, the licences and the third-party notices (as the
    zip has them) in -Files, then builds setup/ with CACHEDISK_SETUP_FILES
    naming that folder, so that the installer holds them. Prints the path
    of the installer it built: setup\target\release\cachedisk-setup.exe.
    Sign that file after this; the programs inside it must be signed before.

.EXAMPLE
    scripts\build-windows-setup.ps1 -Program target\release\cachedisk.exe -App app\target\release\cachedisk-app.exe
#>
param(
    [Parameter(Mandatory)] [string] $Program,
    [Parameter(Mandatory)] [string] $App,
    [string] $Files = 'setup-files'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path -Parent $PSScriptRoot

if (Test-Path -LiteralPath $Files) { Remove-Item -Recurse -Force -LiteralPath $Files }
New-Item -ItemType Directory -Path $Files | Out-Null
$Files = (Resolve-Path -LiteralPath $Files).Path
Copy-Item -LiteralPath $Program (Join-Path $Files 'cachedisk.exe')
Copy-Item -LiteralPath $App (Join-Path $Files 'cachedisk-app.exe')
Copy-Item -LiteralPath (Join-Path $root 'LICENSE-MIT'), (Join-Path $root 'LICENSE-APACHE') $Files
# The licences of the crates and the font the app is built from.
python (Join-Path $root 'scripts\third-party-notices.py') (Join-Path $Files 'THIRD-PARTY-NOTICES.txt') `
    (Join-Path $root 'app\Cargo.toml') x86_64-pc-windows-msvc 'the Inter 4.0 font' OFL-1.1 `
    (Join-Path $root 'app\fonts\LICENSE-Inter.txt')
if ($LASTEXITCODE -ne 0) { throw 'third-party-notices.py failed' }

$env:CACHEDISK_SETUP_FILES = $Files
Push-Location (Join-Path $root 'setup')
try {
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo build of the installer failed' }
} finally {
    Pop-Location
    Remove-Item Env:CACHEDISK_SETUP_FILES
}
$setup = Join-Path $root 'setup\target\release\cachedisk-setup.exe'
$size = (Get-Item -LiteralPath $setup).Length
Write-Host ("Built {0} ({1:N1} MiB)" -f $setup, ($size / 1MB))
$setup
