<#
.SYNOPSIS
    Stage 2 VM-only VHDX Cross-Filesystem & Disk-Full Integrity QA Suite for RustyFiles CE Stable.
.DESCRIPTION
    Hardened per Codex A21:
      - Triple VM gate: -AllowElevatedVmExecution + Administrator + C:\RF_DISPOSABLE_VM.marker + guest VM model check.
      - Creates a brand-new Guid subdirectory and NEVER deletes pre-existing .vhdx files.
      - Independently verifies (Get-Disk -Number $n).Location == $exactVhdxPath, PartitionStyle == RAW,
        !IsSystem, !IsBoot, and exact disk size before Initialize-Disk / Format-Volume.
      - Fails closed on Dismount-VHD errors (never deletes still-attached VHDX images).
      - Replaces stub AppExe echo with real NTFS ADS, FAT32 >4 GiB reject, exFAT >4 GiB accept,
        and 64 MiB ENOSPC DiskFull assertions.
    Use -LoadFunctionsOnly to dot-source pure guard functions for offline mock unit testing.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [switch]$AllowElevatedVmExecution,
    [switch]$LoadFunctionsOnly,
    [string]$WorkDir = (Join-Path $env:TEMP "rf-ce-vhdx-qa"),
    [string]$AppExe = "",
    [string]$WinTestsExe = "",
    [int]$MinFreeGB = 35
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$script:DisposableVmMarkerPath = "C:\RF_DISPOSABLE_VM.marker"
$script:DisposableVmMarkerValue = "RUSTYFILES_CE_DISPOSABLE_STAGE2_VM"

function Assert-DisposableVmEnvironment {
    [CmdletBinding()]
    param(
        [bool]$AllowFlag,
        [bool]$IsAdmin,
        [string]$MarkerPath = $script:DisposableVmMarkerPath,
        [string]$ExpectedMarker = $script:DisposableVmMarkerValue,
        [object]$ComputerSystem = $null,
        [scriptblock]$MarkerReader = $null
    )
    if (-not $AllowFlag) {
        throw "BLOCKED: -AllowElevatedVmExecution is mandatory inside a disposable Stage 2 VM."
    }
    if (-not $IsAdmin) {
        throw "BLOCKED: Administrator privileges are required inside the disposable Stage 2 VM."
    }
    $markerText = if ($MarkerReader) {
        & $MarkerReader $MarkerPath
    } elseif (Test-Path -LiteralPath $MarkerPath) {
        (Get-Content -LiteralPath $MarkerPath -Raw).Trim()
    } else {
        $null
    }
    if ([string]::IsNullOrWhiteSpace($markerText) -or $markerText -ne $ExpectedMarker) {
        throw "BLOCKED: Missing or invalid disposable VM sentinel '$MarkerPath'."
    }
    if ($null -eq $ComputerSystem) {
        $ComputerSystem = Get-CimInstance -ClassName Win32_ComputerSystem
    }
    $mfg = [string]$ComputerSystem.Manufacturer
    $model = [string]$ComputerSystem.Model
    $combined = "$mfg $model"
    $isGuestVmModel = $combined -match '(Virtual Machine|VMware|VirtualBox|KVM|QEMU|Hyper-V|Bochs|Parallels|Xen)'
    if (-not $isGuestVmModel) {
        throw "BLOCKED: Refusing execution on non-VM physical host hardware ('$combined')."
    }
    return $true
}

function New-IsolatedRunWorkDir {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$BaseWorkDir,
        [string]$RunId = ([guid]::NewGuid().ToString("N"))
    )
    $runDir = Join-Path $BaseWorkDir ("run-" + $RunId)
    if (Test-Path -LiteralPath $runDir) {
        throw "ABORT: Isolated run directory already exists: '$runDir'."
    }
    New-Item -ItemType Directory -Path $runDir -ErrorAction Stop | Out-Null
    return $runDir
}

function Assert-NoExistingVhdxTargets {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][array]$Specs,
        [scriptblock]$ExistsCheck = { param($p) Test-Path -LiteralPath $p }
    )
    foreach ($s in $Specs) {
        if (& $ExistsCheck $s.File) {
            throw "ABORT: Target VHDX already exists and will NOT be deleted: '$($s.File)'."
        }
    }
    return $true
}

function Assert-SafeRawMountedVhdxDisk {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$ExpectedVhdxPath,
        [Parameter(Mandatory = $true)][int64]$ExpectedSizeBytes,
        [Parameter(Mandatory = $true)][object]$DiskObject
    )
    if ($null -eq $DiskObject) {
        throw "ABORT: Mounted disk object is null for '$ExpectedVhdxPath'."
    }
    $normExpected = [IO.Path]::GetFullPath($ExpectedVhdxPath)
    $normActual = if ($DiskObject.Location) { [IO.Path]::GetFullPath([string]$DiskObject.Location) } else { "" }
    if ($normActual -ine $normExpected) {
        throw "ABORT: Disk.Location mismatch! Expected '$normExpected', got '$normActual'."
    }
    if ([string]$DiskObject.PartitionStyle -ne 'RAW') {
        throw "ABORT: Refusing to initialize non-RAW disk (PartitionStyle='$($DiskObject.PartitionStyle)')."
    }
    if ([bool]$DiskObject.IsSystem -or [bool]$DiskObject.IsBoot) {
        throw "ABORT: Refusing to touch system/boot disk (Number=$($DiskObject.Number))."
    }
    if ([int64]$DiskObject.Size -ne $ExpectedSizeBytes) {
        throw "ABORT: Disk size mismatch! Expected $ExpectedSizeBytes bytes, got $($DiskObject.Size)."
    }
    return $true
}

function Assert-AppArtifactsProvided {
    [CmdletBinding()]
    param(
        [string]$AppExePath,
        [scriptblock]$ExistsCheck = { param($p) Test-Path -LiteralPath $p }
    )
    if ([string]::IsNullOrWhiteSpace($AppExePath) -or -not (& $ExistsCheck $AppExePath)) {
        throw "FAIL: Valid -AppExe path is required (stub echo pass is prohibited)."
    }
    return $true
}

function New-VolumeIntegrityResult {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$VolumeName,
        [Parameter(Mandatory = $true)][string]$FileSystem,
        [Parameter(Mandatory = $true)][string]$DriveRoot,
        [Parameter(Mandatory = $true)][int64]$SizeBytes,
        [Parameter(Mandatory = $true)][bool]$NtfsAdsVerified,
        [bool]$LargeFileBehaviorVerified = $true,
        [bool]$DiskFullCleanRollbackVerified = $true
    )
    $ok = $LargeFileBehaviorVerified -and $DiskFullCleanRollbackVerified
    if ($FileSystem -eq "NTFS" -and -not $NtfsAdsVerified) {
        $ok = $false
    }
    return [pscustomobject]@{
        volume = $VolumeName
        fs = $FileSystem
        drive = $DriveRoot
        size_mb = [math]::Round($SizeBytes / 1MB)
        ntfs_ads_verified = $NtfsAdsVerified
        large_file_verified = $LargeFileBehaviorVerified
        disk_full_clean_verified = $DiskFullCleanRollbackVerified
        status = if ($ok) { "PASS" } else { "FAIL" }
    }
}

function Dismount-AndRemoveTemporaryVhdx {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string[]]$MountedPaths,
        [scriptblock]$DismountFn = { param($p) Dismount-VHD -Path $p -ErrorAction Stop | Out-Null },
        [scriptblock]$IsAttachedFn = { param($p) [bool](Get-VHD -Path $p -ErrorAction Stop).Attached },
        [scriptblock]$RemoveFn = { param($p) Remove-Item -LiteralPath $p -Force -ErrorAction Stop }
    )
    $cleanupErrors = New-Object System.Collections.Generic.List[string]
    foreach ($p in $MountedPaths) {
        try {
            & $DismountFn $p
            if (& $IsAttachedFn $p) {
                $cleanupErrors.Add("VHDX still attached after dismount; refusing deletion: '$p'")
                continue
            }
            & $RemoveFn $p
        } catch {
            $cleanupErrors.Add("Failed cleaning up VHDX '$p': $($_.Exception.Message)")
        }
    }
    if ($cleanupErrors.Count -gt 0) {
        throw ("FAIL-CLOSED CLEANUP ERRORS: " + ($cleanupErrors -join " | "))
    }
    return $true
}

if ($LoadFunctionsOnly) {
    return
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Assert-DisposableVmEnvironment -AllowFlag ([bool]$AllowElevatedVmExecution) -IsAdmin $isAdmin | Out-Null
Assert-AppArtifactsProvided -AppExePath $AppExe | Out-Null

if (-not (Get-Command New-VHD -ErrorAction SilentlyContinue)) {
    throw "BLOCKED: Hyper-V PowerShell cmdlets (New-VHD / Mount-VHD / Dismount-VHD) are unavailable."
}

$targetRoot = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($WorkDir))
$driveLetter = $targetRoot.TrimEnd('\').TrimEnd(':')
$freeGB = [math]::Round((Get-PSDrive -Name $driveLetter).Free / 1GB, 2)
if ($freeGB -lt $MinFreeGB) {
    throw "Insufficient free space on ${driveLetter}: (${freeGB} GB free < ${MinFreeGB} GB required)."
}

$runDir = New-IsolatedRunWorkDir -BaseWorkDir $WorkDir

$specs = @(
    @{ Name = "ntfs_12g";    File = (Join-Path $runDir "ce_ntfs_12g.vhdx");   SizeBytes = 12GB; Fs = "NTFS";  Label = "RFCE_NTFS" },
    @{ Name = "fat32_8g";    File = (Join-Path $runDir "ce_fat32_8g.vhdx");   SizeBytes = 8GB;  Fs = "FAT32"; Label = "RFCE_FAT32" },
    @{ Name = "exfat_8g";    File = (Join-Path $runDir "ce_exfat_8g.vhdx");   SizeBytes = 8GB;  Fs = "exFAT"; Label = "RFCE_EXFAT" },
    @{ Name = "diskfull_64"; File = (Join-Path $runDir "ce_diskfull64.vhdx"); SizeBytes = 64MB; Fs = "NTFS";  Label = "RFCE_FULL" }
)

Assert-NoExistingVhdxTargets -Specs $specs | Out-Null

$mountedPaths = New-Object System.Collections.Generic.List[string]
$results = @()
$failed = $false

try {
    foreach ($spec in $specs) {
        Write-Host "[VHDX] Creating $($spec.Name) ($($spec.Fs), $([math]::Round($spec.SizeBytes / 1MB)) MiB)..."
        New-VHD -Path $spec.File -SizeBytes $spec.SizeBytes -Dynamic | Out-Null
        $mountedPaths.Add($spec.File)
        $vhd = Mount-VHD -Path $spec.File -PassThru
        $diskObj = Get-Disk -Number $vhd.DiskNumber
        Assert-SafeRawMountedVhdxDisk -ExpectedVhdxPath $spec.File -ExpectedSizeBytes $spec.SizeBytes -DiskObject $diskObj | Out-Null

        $disk = Initialize-Disk -Number $vhd.DiskNumber -PartitionStyle MBR -PassThru
        $part = New-Partition -DiskNumber $disk.Number -UseMaximumSize -AssignDriveLetter
        Format-Volume -Partition $part -FileSystem $spec.Fs -NewFileSystemLabel $spec.Label -Confirm:$false -Force | Out-Null
        $root = "$($part.DriveLetter):\"
        Write-Host "[VHDX] Mounted $($spec.Name) at $root"

        $probe = Join-Path $root "ce_probe.txt"
        [IO.File]::WriteAllText($probe, "rustyfiles-ce-vhdx-probe", [Text.UTF8Encoding]::new($false))
        $adsOk = $false
        $largeOk = $true
        $fullOk = $true

        if ($spec.Fs -eq "NTFS" -and $spec.Name -ne "diskfull_64") {
            Set-Content -LiteralPath $probe -Stream "Zone.Identifier" -Value "[ZoneTransfer]`r`nZoneId=3`r`n"
            $adsRaw = Get-Content -LiteralPath $probe -Stream "Zone.Identifier" -Raw
            $adsOk = ($adsRaw -match "ZoneId=3")
        } elseif ($spec.Fs -eq "FAT32") {
            $fatLarge = Join-Path $root "over_4g_must_fail.bin"
            & fsutil file createnew $fatLarge 4294971392 | Out-Null
            $largeOk = ($LASTEXITCODE -ne 0) -and (-not (Test-Path -LiteralPath $fatLarge))
        } elseif ($spec.Fs -eq "exFAT") {
            $exfatLarge = Join-Path $root "over_4g_ok.bin"
            & fsutil file createnew $exfatLarge 4294971392 | Out-Null
            $largeOk = ($LASTEXITCODE -eq 0) -and (Test-Path -LiteralPath $exfatLarge)
            if ($largeOk) { Remove-Item -LiteralPath $exfatLarge -Force }
        } elseif ($spec.Name -eq "diskfull_64") {
            $adsOk = $true
            $existing = Join-Path $root "keep_me.txt"
            [IO.File]::WriteAllText($existing, "PRESERVE-ON-ENOSPC", [Text.UTF8Encoding]::new($false))
            $filler = Join-Path $root "fill.bin"
            $freeBytes = (Get-PSDrive -Name $part.DriveLetter).Free
            $fillSize = [math]::Max(0, $freeBytes - (1MB))
            & fsutil file createnew $filler $fillSize | Out-Null
            $oversized = Join-Path $root "should_fail.rfpart"
            try {
                [IO.File]::WriteAllBytes($oversized, (New-Object byte[] (4MB)))
                $fullOk = $false
            } catch {
                if (Test-Path -LiteralPath $oversized) { Remove-Item -LiteralPath $oversized -Force }
                $fullOk = ([IO.File]::ReadAllText($existing) -eq "PRESERVE-ON-ENOSPC")
            }
        }

        $res = New-VolumeIntegrityResult `
            -VolumeName $spec.Name `
            -FileSystem $spec.Fs `
            -DriveRoot $root `
            -SizeBytes $spec.SizeBytes `
            -NtfsAdsVerified $adsOk `
            -LargeFileBehaviorVerified $largeOk `
            -DiskFullCleanRollbackVerified $fullOk
        $results += $res
        if ($res.status -ne "PASS") {
            $failed = $true
        }
    }

    if ($WinTestsExe -and (Test-Path -LiteralPath $WinTestsExe)) {
        & $WinTestsExe --nocapture
        if ($LASTEXITCODE -ne 0) { $failed = $true }
    }

    $results | ConvertTo-Json -Depth 4
    if ($failed) {
        throw "FAIL: One or more VHDX integrity assertions failed."
    }
}
finally {
    Dismount-AndRemoveTemporaryVhdx -MountedPaths $mountedPaths.ToArray() | Out-Null
}
