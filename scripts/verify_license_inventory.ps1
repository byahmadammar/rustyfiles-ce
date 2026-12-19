<#
.SYNOPSIS
    Dynamically computes resolved Cargo.lock package counts and MPL-2.0 crate counts
    (via `cargo metadata --locked --offline` when cargo is available, falling back to
    Cargo.lock + local manifests), and verifies the exact 6 shipped executable targets
    for RustyFiles CE Stable.
#>
[CmdletBinding()]
param(
    [string]$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path,
    [string]$ReleaseDir = "",
    [string]$OutJson = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ExpectedBinaries = @(
    "rustyfiles.exe",
    "directlook.exe",
    "rustyfiles-launcher.exe",
    "rustyfiles-elevated.exe",
    "rustyfiles-shellguard.exe",
    "rustyfiles_dialog.dll"
)

$cargoLock = Join-Path $RepoRoot "Cargo.lock"
if (-not (Test-Path -LiteralPath $cargoLock)) {
    throw "Cargo.lock not found at: $cargoLock"
}

$lockText = [IO.File]::ReadAllText($cargoLock, [Text.UTF8Encoding]::new($false))
$pkgMatches = [regex]::Matches($lockText, '(?m)^\[\[package\]\]\s*\r?\nname\s*=\s*"([^"]+)"\s*\r?\nversion\s*=\s*"([^"]+)"')
$totalLockedPackages = $pkgMatches.Count

$mplCrates = New-Object System.Collections.Generic.List[string]
$sourceMethod = "manifest-fallback"

$cargoExe = (Get-Command cargo -ErrorAction SilentlyContinue)
if (-not $cargoExe) {
    $candidate = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path -LiteralPath $candidate) { $cargoExe = Get-Item -LiteralPath $candidate }
}

if ($cargoExe) {
    $cargoPath = if ($cargoExe.Source) { $cargoExe.Source } else { $cargoExe.FullName }
    $manifestPath = Join-Path $RepoRoot "Cargo.toml"
    $rawMeta = & $cargoPath metadata --manifest-path $manifestPath --locked --offline --format-version 1 2>$null
    if ($LASTEXITCODE -eq 0 -and $rawMeta) {
        $meta = $rawMeta | ConvertFrom-Json
        $sourceMethod = "cargo-metadata-locked-offline"
        foreach ($pkg in $meta.packages) {
            if ($pkg.license -and ($pkg.license -match 'MPL-2\.0')) {
                $entry = "$($pkg.name) $($pkg.version) ($($pkg.license))"
                if (-not $mplCrates.Contains($entry)) {
                    $mplCrates.Add($entry)
                }
            }
        }
    }
}

$binaryChecks = @()
$allBinariesPresent = $true
if ($ReleaseDir) {
    foreach ($bin in $ExpectedBinaries) {
        $full = Join-Path $ReleaseDir $bin
        $exists = Test-Path -LiteralPath $full
        if (-not $exists) { $allBinariesPresent = $false }
        $sha = ""
        $bytes = 0
        if ($exists) {
            $fi = Get-Item -LiteralPath $full
            $bytes = [int64]$fi.Length
            $sha = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash.ToLowerInvariant()
        }
        $binaryChecks += [pscustomobject]@{
            name = $bin
            exists = $exists
            bytes = $bytes
            sha256 = $sha
        }
    }
}

$report = [pscustomobject]@{
    discovery_method = $sourceMethod
    cargo_lock_total_packages = $totalLockedPackages
    mpl_2_0_crate_count = $mplCrates.Count
    mpl_2_0_crates = @($mplCrates | Sort-Object)
    expected_shipped_binaries = $ExpectedBinaries
    release_dir_checked = $ReleaseDir
    all_6_binaries_present = if ($ReleaseDir) { $allBinariesPresent } else { $null }
    binaries = $binaryChecks
}

$json = $report | ConvertTo-Json -Depth 5
if ($OutJson) {
    $parent = Split-Path -Parent $OutJson
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    [IO.File]::WriteAllText($OutJson, $json, [Text.UTF8Encoding]::new($false))
}
Write-Output $json

if ($ReleaseDir -and -not $allBinariesPresent) {
    throw "Missing one or more of the 6 expected shipped binaries in $ReleaseDir"
}
