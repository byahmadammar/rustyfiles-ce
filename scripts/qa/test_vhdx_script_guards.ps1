<#
.SYNOPSIS
    Offline mock unit test suite for scripts/qa/run_vhdx_integrity_suite.ps1 safety guards (Codex A21).
    NEVER creates, mounts, formats, or deletes any real disk or VHDX image.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$targetScript = Join-Path $PSScriptRoot "run_vhdx_integrity_suite.ps1"
. $targetScript -LoadFunctionsOnly

$passed = 0
$failed = 0

function Assert-Throws {
    param([string]$Name, [scriptblock]$Action, [string]$ExpectedPattern)
    try {
        & $Action | Out-Null
        Write-Host "[FAIL] $Name (expected throw matching '$ExpectedPattern', but succeeded)"
        $script:failed++
    } catch {
        $msg = $_.Exception.Message
        if ($msg -match $ExpectedPattern) {
            Write-Host "[PASS] $Name -> $msg"
            $script:passed++
        } else {
            Write-Host "[FAIL] $Name (unexpected error: $msg)"
            $script:failed++
        }
    }
}

$vmInfo = [pscustomobject]@{ Manufacturer = "Microsoft Corporation"; Model = "Virtual Machine" }
$physInfo = [pscustomobject]@{ Manufacturer = "LENOVO"; Model = "20XW003GUS" }
$goodMarker = { param($p) "RUSTYFILES_CE_DISPOSABLE_STAGE2_VM" }
$missingMarker = { param($p) $null }

# 1. Missing -AllowElevatedVmExecution
Assert-Throws "reject_missing_allow_flag" {
    Assert-DisposableVmEnvironment -AllowFlag $false -IsAdmin $true -ComputerSystem $vmInfo -MarkerReader $goodMarker
} "AllowElevatedVmExecution"

# 2. Missing C:\RF_DISPOSABLE_VM.marker
Assert-Throws "reject_missing_vm_marker" {
    Assert-DisposableVmEnvironment -AllowFlag $true -IsAdmin $true -ComputerSystem $vmInfo -MarkerReader $missingMarker
} "sentinel"

# 3. Physical host hardware rejected even with flag + admin + marker
Assert-Throws "reject_physical_host_hardware" {
    Assert-DisposableVmEnvironment -AllowFlag $true -IsAdmin $true -ComputerSystem $physInfo -MarkerReader $goodMarker
} "physical host"

# 4. Pre-existing VHDX target rejected without deleting anything
Assert-Throws "reject_existing_vhdx_target" {
    Assert-NoExistingVhdxTargets -Specs @(@{ File = "C:\mock\ce_ntfs_12g.vhdx" }) -ExistsCheck { param($p) $true }
} "will NOT be deleted"

# 5. Mismatched Disk.Location rejected before Initialize-Disk
$badLocDisk = [pscustomobject]@{ Number = 9; Location = "C:\other\user_data.vhdx"; PartitionStyle = "RAW"; IsSystem = $false; IsBoot = $false; Size = 12GB }
Assert-Throws "reject_mismatched_disk_location" {
    Assert-SafeRawMountedVhdxDisk -ExpectedVhdxPath "C:\mock\ce_ntfs_12g.vhdx" -ExpectedSizeBytes 12GB -DiskObject $badLocDisk
} "Location mismatch"

# 6. Non-RAW PartitionStyle rejected
$nonRawDisk = [pscustomobject]@{ Number = 9; Location = "C:\mock\ce_ntfs_12g.vhdx"; PartitionStyle = "GPT"; IsSystem = $false; IsBoot = $false; Size = 12GB }
Assert-Throws "reject_non_raw_disk" {
    Assert-SafeRawMountedVhdxDisk -ExpectedVhdxPath "C:\mock\ce_ntfs_12g.vhdx" -ExpectedSizeBytes 12GB -DiskObject $nonRawDisk
} "non-RAW"

# 7. System/Boot disk rejected
$sysDisk = [pscustomobject]@{ Number = 0; Location = "C:\mock\ce_ntfs_12g.vhdx"; PartitionStyle = "RAW"; IsSystem = $true; IsBoot = $true; Size = 12GB }
Assert-Throws "reject_system_boot_disk" {
    Assert-SafeRawMountedVhdxDisk -ExpectedVhdxPath "C:\mock\ce_ntfs_12g.vhdx" -ExpectedSizeBytes 12GB -DiskObject $sysDisk
} "system/boot"

# 8. Negative NTFS ADS marks status = FAIL (never PASS)
$negAds = New-VolumeIntegrityResult -VolumeName "ntfs_12g" -FileSystem "NTFS" -DriveRoot "Z:\" -SizeBytes 12GB -NtfsAdsVerified $false
if ($negAds.status -eq "FAIL") {
    Write-Host "[PASS] negative_ntfs_ads_marks_fail -> status=FAIL"
    $passed++
} else {
    Write-Host "[FAIL] negative_ntfs_ads_marks_fail -> expected FAIL, got $($negAds.status)"
    $failed++
}

# 9. Missing -AppExe rejected (no stub echo pass)
Assert-Throws "reject_missing_app_exe" {
    Assert-AppArtifactsProvided -AppExePath "" -ExistsCheck { param($p) $false }
} "AppExe"

# 10. Dismount-VHD failure fails closed and NEVER calls Remove-Item
$removeCalled = $false
Assert-Throws "dismount_failure_skips_remove" {
    Dismount-AndRemoveTemporaryVhdx `
        -MountedPaths @("C:\mock\ce_ntfs_12g.vhdx") `
        -DismountFn { param($p) throw "Simulated detach error" } `
        -IsAttachedFn { param($p) $true } `
        -RemoveFn { param($p) $script:removeCalled = $true }
} "FAIL-CLOSED CLEANUP"
if (-not $removeCalled) {
    Write-Host "[PASS] dismount_failure_never_removed_attached_vhdx"
    $passed++
} else {
    Write-Host "[FAIL] dismount_failure_never_removed_attached_vhdx (RemoveFn was called!)"
    $failed++
}

# Bonus positive control: valid mock VM + valid RAW disk + clean dismount succeed.
$okVm = Assert-DisposableVmEnvironment -AllowFlag $true -IsAdmin $true -ComputerSystem $vmInfo -MarkerReader $goodMarker
$goodDisk = [pscustomobject]@{ Number = 9; Location = "C:\mock\ce_ntfs_12g.vhdx"; PartitionStyle = "RAW"; IsSystem = $false; IsBoot = $false; Size = 12GB }
$okDisk = Assert-SafeRawMountedVhdxDisk -ExpectedVhdxPath "C:\mock\ce_ntfs_12g.vhdx" -ExpectedSizeBytes 12GB -DiskObject $goodDisk
if ($okVm -and $okDisk) {
    Write-Host "[PASS] positive_control_valid_vm_and_raw_disk"
    $passed++
} else {
    $failed++
}

Write-Host "SUMMARY: passed=$passed failed=$failed"
if ($failed -gt 0) {
    exit 1
}
exit 0
