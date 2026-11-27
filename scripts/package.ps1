# Builds the release executables and puts them in one folder with the files a user needs, plus a zip of it:
#   dist\Muhatap-<version>-windows-x64\  muhatap.exe, muhatap-cli.exe, LICENSE, and README.md,
#                                         THIRD-PARTY-NOTICES.md, CHANGELOG.md, config.example.toml when present
#   dist\Muhatap-<version>-windows-x64.zip
#
# Release invariants the in-app updater relies on (src/update/install.rs); keep them in every release:
# - both exes are in every zip, always under these two names (the updater refuses a zip without them, and an older
#   install only knows these names);
# - the exes are self-contained: the C runtime is linked in (.cargo/config.toml, crt-static), nothing to install;
# - the files sit at the top of the zip (a single folder level is tolerated);
# - the exes' embedded ProductVersion equals the Cargo.toml version, which equals the tag without its "v".
#   Otherwise every install would be offered the same release again after each update. Checked below.
# muhatap-cli.exe must sit next to muhatap.exe: the agent skill points at it (see src/skill.rs).
#
# Usage (PowerShell, from the repository):  .\scripts\package.ps1 [-NoBuild]
# CARGO_TARGET_DIR is honoured. Works in Windows PowerShell 5.1 and PowerShell 7.
param([switch]$NoBuild)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$line = Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
$version = $line.Matches[0].Groups[1].Value
if (-not $version) { throw "no version in Cargo.toml" }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
$release = Join-Path $target "release"

if (-not $NoBuild) {
    # cargo reports progress on stderr; Windows PowerShell would turn that into errors under "Stop".
    $ErrorActionPreference = "Continue"
    & cargo build --release --locked --bins
    $code = $LASTEXITCODE
    $ErrorActionPreference = "Stop"
    if ($code -ne 0) { throw "cargo build failed ($code)" }
}

# Check everything before touching dist\, so a failed run leaves the previous package as it was.
$exes = foreach ($exe in "muhatap.exe", "muhatap-cli.exe") {
    $src = Join-Path $release $exe
    if (-not (Test-Path -LiteralPath $src)) { throw "missing $src; build first or drop -NoBuild" }
    $built = (Get-Item -LiteralPath $src).VersionInfo.ProductVersion
    if ($built -ne $version) {
        throw "$src says version '$built' but Cargo.toml says '$version'; rebuild (drop -NoBuild)"
    }
    $src
}
if (-not (Test-Path -LiteralPath (Join-Path $root "LICENSE"))) { throw "missing LICENSE; a release always carries it" }
$extras = foreach ($file in "LICENSE", "README.md", "README.tr.md", "THIRD-PARTY-NOTICES.md", "CHANGELOG.md", "config.example.toml") {
    $src = Join-Path $root $file
    if (Test-Path -LiteralPath $src) { $src }
}

$name = "Muhatap-$version-windows-x64"
$dist = Join-Path $root "dist"
$out = Join-Path $dist $name
if (Test-Path -LiteralPath $out) { Remove-Item -Recurse -Force -LiteralPath $out }
New-Item -ItemType Directory -Force $out | Out-Null
foreach ($src in @($exes) + @($extras)) { Copy-Item -LiteralPath $src -Destination $out }

$zip = "$out.zip"
if (Test-Path -LiteralPath $zip) { Remove-Item -Force -LiteralPath $zip }
Compress-Archive -Path (Join-Path $out "*") -DestinationPath $zip

# A quick check that the console program runs and knows its verbs.
& (Join-Path $out "muhatap-cli.exe") help | Out-Null
if ($LASTEXITCODE -ne 0) { throw "muhatap-cli.exe help failed ($LASTEXITCODE)" }

Get-ChildItem -LiteralPath $out | Format-Table Name, Length -AutoSize
"Packaged: $zip"
