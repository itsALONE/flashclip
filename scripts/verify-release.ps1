[CmdletBinding()]
param([string]$Path = 'target/release/flashclip.exe')
$ErrorActionPreference = 'Stop'
$exe = Get-Item -LiteralPath $Path
if ($exe.Length -ge 4000000) { throw 'Release ceiling of 4,000,000 bytes exceeded' }
if ($exe.Length -ge 3000000) { throw 'Release target requires fewer than 3,000,000 bytes' }
$bytes = [IO.File]::ReadAllBytes($exe.FullName)
function Read-Word([int]$Offset) { [BitConverter]::ToUInt16($bytes, $Offset) }
function Read-Dword([int]$Offset) { [BitConverter]::ToUInt32($bytes, $Offset) }
$pe = Read-Dword 60
$optional = $pe + 24
if ((Read-Word 0) -ne 0x5a4d -or (Read-Dword $pe) -ne 0x4550 -or
    (Read-Word ($pe+4)) -ne 0x8664 -or (Read-Word $optional) -ne 0x20b) {
    throw 'Expected an AMD64 PE32+ image'
}
$sections = $optional + (Read-Word ($pe+20))
$count = Read-Word ($pe+6)
function Resolve-ImageOffset([long]$Rva) {
    for ($i=0; $i -lt $count; $i++) {
        $header = $sections + $i*40
        $delta = $Rva - (Read-Dword ($header+12))
        if ($delta -ge 0 -and $delta -lt (Read-Dword ($header+16))) {
            return (Read-Dword ($header+20)) + $delta
        }
    }
    throw "Invalid image RVA $Rva"
}
if ((Read-Dword ($optional+108)) -lt 14) { throw 'Missing PE data directories' }
if ((Read-Dword ($optional+112+13*8)) -ne 0) { throw 'Unexpected delay imports' }
$allowed = @(
    'advapi32.dll','api-ms-win-core-synch-l1-2-0.dll','api-ms-win-core-winrt-l1-1-0.dll',
    'bcryptprimitives.dll','combase.dll','comctl32.dll','d2d1.dll','d3d11.dll','dwmapi.dll',
    'dxgi.dll','gdi32.dll','kernel32.dll','mfplat.dll','mfreadwrite.dll','mmdevapi.dll',
    'msimg32.dll','ntdll.dll','ole32.dll','oleaut32.dll','shell32.dll','user32.dll',
    'winmm.dll','wtsapi32.dll'
)
$imports = @()
$offset = Resolve-ImageOffset (Read-Dword ($optional+120))
while ($nameRva = Read-Dword ($offset+12)) {
    $start = [int](Resolve-ImageOffset $nameRva)
    $end = [Array]::IndexOf($bytes,[byte]0,$start)
    $name = [Text.Encoding]::ASCII.GetString($bytes,$start,($end-$start)).ToLowerInvariant()
    if ($name -notin $allowed) { throw "Unapproved DLL $name" }
    $imports += $name
    $offset += 20
}
if (!$imports.Count) { throw 'Empty import table' }
$unique = @($imports | Sort-Object -Unique)
"AMD64 PE32+ | $($exe.Length) bytes | $($exe.Length / 1MB) MiB"
"$($imports.Count) descriptors | $($unique.Count) distinct Windows DLLs | no delay imports"
$unique -join ', '
"SHA256 $((Get-FileHash -LiteralPath $exe.FullName -Algorithm SHA256).Hash)"
