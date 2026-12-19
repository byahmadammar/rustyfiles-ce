<#
.SYNOPSIS
    Verifies PE64 Import Directory (IMAGE_DIRECTORY_ENTRY_IMPORT) vs Delay-Import Directory
    (IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT) across all 6 shipped RustyFiles CE binaries (Codex A13).
    Fails closed if ANY binary has a direct static import of mfplat.dll, mf.dll, or mfreadwrite.dll.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$BinDir,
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
$ForbiddenStaticDlls = @("mfplat.dll", "mf.dll", "mfreadwrite.dll")

function Get-PeRvaToOffset {
    param([uint32]$Rva, [array]$Sections)
    foreach ($s in $Sections) {
        $span = [math]::Max([uint32]$s.VirtualSize, [uint32]$s.SizeOfRawData)
        if ($Rva -ge $s.VirtualAddress -and $Rva -lt ($s.VirtualAddress + $span)) {
            return [int]($s.PointerToRawData + ($Rva - $s.VirtualAddress))
        }
    }
    return -1
}

function Read-AsciiZ {
    param([byte[]]$Bytes, [int]$Offset)
    if ($Offset -lt 0 -or $Offset -ge $Bytes.Length) { return "" }
    $end = $Offset
    while ($end -lt $Bytes.Length -and $Bytes[$end] -ne 0) { $end++ }
    return [Text.Encoding]::ASCII.GetString($Bytes, $Offset, $end - $Offset)
}

function Get-PeImportSummary {
    param([string]$Path)
    $bytes = [IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 64 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5A4D) {
        throw "Not a valid PE file: $Path"
    }
    $peOff = [BitConverter]::ToInt32($bytes, 0x3C)
    if ([BitConverter]::ToUInt32($bytes, $peOff) -ne 0x00004550) {
        throw "Missing PE signature: $Path"
    }
    $numSections = [BitConverter]::ToUInt16($bytes, $peOff + 6)
    $optSize = [BitConverter]::ToUInt16($bytes, $peOff + 20)
    $optOff = $peOff + 24
    $magic = [BitConverter]::ToUInt16($bytes, $optOff)
    if ($magic -ne 0x020B) {
        throw "Expected PE32+ (x64) magic 0x020B, got 0x$($magic.ToString('X')) in $Path"
    }
    # PE32+ data directories start at optOff + 112 (index 1 = Import, index 13 = Delay Import)
    $ddOff = $optOff + 112
    $importRva = [BitConverter]::ToUInt32($bytes, $ddOff + 1 * 8)
    $delayRva = [BitConverter]::ToUInt32($bytes, $ddOff + 13 * 8)

    $secOff = $optOff + $optSize
    $sections = @()
    for ($i = 0; $i -lt $numSections; $i++) {
        $o = $secOff + $i * 40
        $sections += [pscustomobject]@{
            VirtualSize = [BitConverter]::ToUInt32($bytes, $o + 8)
            VirtualAddress = [BitConverter]::ToUInt32($bytes, $o + 12)
            SizeOfRawData = [BitConverter]::ToUInt32($bytes, $o + 16)
            PointerToRawData = [BitConverter]::ToUInt32($bytes, $o + 20)
        }
    }

    $staticImports = New-Object System.Collections.Generic.List[string]
    if ($importRva -ne 0) {
        $off = Get-PeRvaToOffset -Rva $importRva -Sections $sections
        while ($off -ge 0 -and ($off + 20) -le $bytes.Length) {
            $nameRva = [BitConverter]::ToUInt32($bytes, $off + 12)
            if ($nameRva -eq 0) { break }
            $nameOff = Get-PeRvaToOffset -Rva $nameRva -Sections $sections
            $dll = (Read-AsciiZ -Bytes $bytes -Offset $nameOff).ToLowerInvariant()
            if ($dll -and -not $staticImports.Contains($dll)) { $staticImports.Add($dll) }
            $off += 20
        }
    }

    $delayImports = New-Object System.Collections.Generic.List[string]
    if ($delayRva -ne 0) {
        $off = Get-PeRvaToOffset -Rva $delayRva -Sections $sections
        while ($off -ge 0 -and ($off + 32) -le $bytes.Length) {
            $attrs = [BitConverter]::ToUInt32($bytes, $off)
            $dllNameRva = [BitConverter]::ToUInt32($bytes, $off + 4)
            if ($dllNameRva -eq 0) { break }
            if ($attrs -ne 1) {
                # Non-RVA VA descriptor (unexpected in modern MSVC PE32+)
                break
            }
            $nameOff = Get-PeRvaToOffset -Rva $dllNameRva -Sections $sections
            $dll = (Read-AsciiZ -Bytes $bytes -Offset $nameOff).ToLowerInvariant()
            if ($dll -and -not $delayImports.Contains($dll)) { $delayImports.Add($dll) }
            $off += 32
        }
    }

    $badStatic = @($staticImports | Where-Object { $ForbiddenStaticDlls -contains $_ })
    $mfDelayed = @($delayImports | Where-Object { $ForbiddenStaticDlls -contains $_ })

    return [pscustomobject]@{
        binary = (Split-Path -Leaf $Path)
        static_import_count = $staticImports.Count
        delay_import_count = $delayImports.Count
        forbidden_static_mf_imports = $badStatic
        delay_loaded_mf_dlls = $mfDelayed
        pass = ($badStatic.Count -eq 0)
    }
}

$results = @()
$anyFail = $false
foreach ($bin in $ExpectedBinaries) {
    $full = Join-Path $BinDir $bin
    if (-not (Test-Path -LiteralPath $full)) {
        throw "Missing shipped binary: $full"
    }
    $item = Get-PeImportSummary -Path $full
    $results += $item
    if (-not $item.pass) { $anyFail = $true }
}

$report = [pscustomobject]@{
    bin_dir = $BinDir
    forbidden_static_dlls = $ForbiddenStaticDlls
    all_passed = (-not $anyFail)
    binaries = $results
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
if ($anyFail) {
    throw "PE DELAYLOAD AUDIT FAILED: One or more binaries statically import Media Foundation DLLs!"
}
