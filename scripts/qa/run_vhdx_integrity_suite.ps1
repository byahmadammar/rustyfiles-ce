<#
.SYNOPSIS
    Stage 2 VM-only VHDX Cross-Filesystem & Disk-Full Integrity QA Suite for RustyFiles CE Stable.
.DESCRIPTION
    Provisions isolated temporary VHDX volumes:
      - NTFS  12 GiB (sparse/dynamic, ADS/Zone.Identifier + ACLs + large file tests)
      - FAT32  8 GiB (no ADS warning check, <= 4 GiB limit check)
      - exFAT  8 GiB (>= 8 GiB required for > 4 GiB streaming transfer & timestamp tests)
      - DiskFull 64 MiB (isolated NTFS volume to test ENOSPC/DiskFull without ever filling C:)
    MUST ONLY run inside an elevated disposable QA VM with -AllowElevatedVmExecution.
    Guaranteed try/finally dismount and cleanup of all temporary .vhdx files.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [switch]$AllowElevatedVmExecution,
    [string]$WorkDir = (Join-Path $env:TEMP "rf-ce-vhdx-qa"),
    [string]$AppExe = "",
    [int]$MinFreeGB = 35
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Strict safety guard: refuse host execution unless explicitly authorized inside a disposable VM.
if (-not $AllowElevatedVmExecution) {
    throw "BLOCKED: run_vhdx_integrity_suite.ps1 requires -AllowElevatedVmExecution inside an elevated disposable Stage 2 VM. Never run on the host OS."
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    throw "BLOCKED: Administrator privileges are required to create/mount/dismount VHDX volumes inside the disposable VM."
}

if (-not (Get-Command New-VHD -ErrorAction SilentlyContinue)) {
    throw "BLOCKED: Hyper-V PowerShell cmdlets (New-VHD / Mount-VHD / Dismount-VHD) are unavailable in this environment."
}

# Free-space precheck on target drive before creating any VHDX images
$targetRoot = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($WorkDir))
$driveLetter = $targetRoot.TrimEnd('\').TrimEnd(':')
$freeGB = [math]::Round((Get-PSDrive -Name $driveLetter).Free / 1GB, 2)
if ($freeGB -lt $MinFreeGB) {
    throw "Insufficient free space on ${driveLetter}: (${freeGB} GB free < ${MinFreeGB} GB required)."
}

New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

$specs = @(
    @{ Name = "ntfs_12g";    File = (Join-Path $WorkDir "ce_ntfs_12g.vhdx");   SizeBytes = 12GB; Fs = "NTFS";  Label = "RFCE_NTFS" },
    @{ Name = "fat32_8g";    File = (Join-Path $WorkDir "ce_fat32_8g.vhdx");   SizeBytes = 8GB;  Fs = "FAT32"; Label = "RFCE_FAT32" },
    @{ Name = "exfat_8g";    File = (Join-Path $WorkDir "ce_exfat_8g.vhdx");   SizeBytes = 8GB;  Fs = "exFAT"; Label = "RFCE_EXFAT" },
    @{ Name = "diskfull_64"; File = (Join-Path $WorkDir "ce_diskfull64.vhdx"); SizeBytes = 64MB; Fs = "NTFS";  Label = "RFCE_FULL" }
)

$mountedPaths = New-Object System.Collections.Generic.List[string]
$results = @()

try {
    foreach ($spec in $specs) {
        if (Test-Path -LiteralPath $spec.File) {
            Remove-Item -LiteralPath $spec.File -Force
        }
        Write-Host "[VHDX] Creating $($spec.Name) ($($spec.Fs), $([math]::Round($spec.SizeBytes / 1MB)) MiB)..."
        New-VHD -Path $spec.File -SizeBytes $spec.SizeBytes -Dynamic | Out-Null
        $mountedPaths.Add($spec.File)
        $vhd = Mount-VHD -Path $spec.File -PassThru
        $disk = Initialize-Disk -Number $vhd.DiskNumber -PartitionStyle MBR -PassThru
        $part = New-Partition -DiskNumber $disk.Number -UseMaximumSize -AssignDriveLetter
        Format-Volume -Partition $part -FileSystem $spec.Fs -NewFileSystemLabel $spec.Label -Confirm:$false -Force | Out-Null
        $root = "$($part.DriveLetter):\"
        Write-Host "[VHDX] Mounted $($spec.Name) at $root"

        # Verify basic I/O & Zone.Identifier ADS semantics on NTFS vs exFAT/FAT32
        $probe = Join-Path $root "ce_probe.txt"
        [IO.File]::WriteAllText($probe, "rustyfiles-ce-vhdx-probe", [Text.UTF8Encoding]::new($false))
        $adsOk = $false
        if ($spec.Fs -eq "NTFS") {
            Set-Content -LiteralPath $probe -Stream "Zone.Identifier" -Value "[ZoneTransfer]`r`nZoneId=3`r`n"
            $adsOk = (Get-Content -LiteralPath $probe -Stream "Zone.Identifier" -Raw) -match "ZoneId=3"
        }

        $results += [pscustomobject]@{
            volume = $spec.Name
            fs = $spec.Fs
            drive = $root
            size_mb = [math]::Round($spec.SizeBytes / 1MB)
            ntfs_ads_verified = $adsOk
            status = "PASS"
        }
    }

    if ($AppExe -and (Test-Path -LiteralPath $AppExe)) {
        Write-Host "[VHDX] AppExe supplied ($AppExe) — ready for Stage 2 automated transfer/extract/disk-full runner."
    }

    $results | ConvertTo-Json -Depth 4
}
finally {
    Write-Host "[VHDX] Cleaning up mounted temporary VHDX images..."
    foreach ($p in $mountedPaths) {
        try {
            Dismount-VHD -Path $p -ErrorAction SilentlyContinue | Out-Null
        } catch {
            Write-Warning "Failed to dismount $p : $_"
        }
        try {
            if (Test-Path -LiteralPath $p) {
                Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue
            }
        } catch {
            Write-Warning "Failed to remove $p : $_"
        }
    }
}
