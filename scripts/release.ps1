# Local dry run of a release. It publishes nothing: .github\workflows\release.yml builds and publishes the release
# when the tag is pushed, so the files users get are always built on GitHub from the tagged commit.
# This script checks that pushing the tag will work and shows what the release will contain:
#   1. the working tree is clean, the Cargo.toml version is plain semver, the tag v<version> is new here and on origin;
#   2. cargo test, then scripts\package.ps1: dist\Muhatap-<version>-windows-x64.zip;
#   3. dist\Muhatap-<version>-windows-x64.zip.sha256 ("<hex>  <file name>", sha256sum format), as the workflow
#      writes it;
#   4. prints the git commands that start the real release.
#
# The tag is always v<version in Cargo.toml>. The app compares its own version with the tag, so a tag that differs
# from the version built into the exe would be offered again after every update. For a beta, set the version to
# something like 0.2.0-beta.1 first: versions with a "-" part are published as pre-releases, which only installs
# that have "Include beta versions" on see. The workflow only releases commits that are already on main.
#
# Usage (PowerShell, from the repository):  .\scripts\release.ps1 [-NoBuild]
# Needs git and cargo; no GitHub CLI. Works in Windows PowerShell 5.1 and PowerShell 7.
param([switch]$NoBuild)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Runs a native command without Windows PowerShell turning its stderr into errors; shows its output and returns
# only the exit code.
function Invoke-Native([string]$exe, [string[]]$arguments) {
    $ErrorActionPreference = "Continue"
    & $exe @arguments | Out-Host
    return $LASTEXITCODE
}

$line = Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
$version = $line.Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') {
    throw "Cargo.toml version '$version' is not a plain semver version"
}
$tag = "v$version"
$prerelease = $version.Contains("-")

# The release is built from the tagged commit, so uncommitted changes would not be in it.
$dirty = & git status --porcelain
if ($dirty) { throw "the working tree has uncommitted changes; commit or remove them first" }

# The tag must be new: an existing release with the same version would never be offered to anyone.
if (& git tag --list $tag) { throw "tag $tag already exists here; raise the version in Cargo.toml first" }
$remote = Invoke-Native "git" @("ls-remote", "--exit-code", "--tags", "origin", "refs/tags/$tag")
if ($remote -eq 0) { throw "tag $tag already exists on origin; raise the version in Cargo.toml first" }
if ($remote -ne 2) { Write-Warning "could not ask origin about $tag (git exit code $remote); check it before pushing" }

$commit = (& git rev-parse HEAD).Trim()
# The workflow releases only commits on main, so a tag on any other commit would fail there and use up the version.
$fetched = Invoke-Native "git" @("fetch", "--quiet", "origin", "main")
if ($fetched -ne 0) { throw "could not fetch origin main (git exit code $fetched)" }
$onMain = (Invoke-Native "git" @("merge-base", "--is-ancestor", "HEAD", "origin/main")) -eq 0
if (-not $onMain) {
    throw "HEAD ($commit) is not on origin/main. Merge this branch into main with a merge commit or a fast-forward " +
        "(a squash or rebase merge puts other commits on main), push main, check out main and run this script again."
}

$code = Invoke-Native "cargo" @("test", "--locked")
if ($code -ne 0) { throw "cargo test failed ($code)" }

$package = Join-Path $PSScriptRoot "package.ps1"
if ($NoBuild) { & $package -NoBuild } else { & $package }

$name = "Muhatap-$version-windows-x64.zip"
$zip = Join-Path (Join-Path $root "dist") $name
if (-not (Test-Path -LiteralPath $zip)) { throw "missing $zip" }
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
$sumFile = "$zip.sha256"
# UTF-8 without a byte order mark, LF line end.
[System.IO.File]::WriteAllText($sumFile, "$hash  $name`n")

""
"Dry run passed for $tag" + $(if ($prerelease) { " (pre-release)" } else { "" }) + " at $commit."
"Local files (for checking only; the workflow builds the published ones):"
"  $zip"
"  $sumFile  ($hash)"
""
"To publish, run:"
"  git tag $tag"
"  git push origin $tag"
"Then watch the Release workflow on GitHub; it creates the release with both files."
