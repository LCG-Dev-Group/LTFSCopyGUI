# Regression guard for known post-Win7 imports, not a complete OS compatibility test.
$ErrorActionPreference = 'Stop'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$dumpbin = & $vswhere -latest -products '*' -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' | Select-Object -First 1
if (-not $dumpbin) { throw 'dumpbin.exe not found' }

$release = Join-Path $PSScriptRoot '..\LTFSCopyGUI\bin\x64\Release'
$blocked = '\b(combase\.dll|api-ms-win-core-synch-l1-2-0\.dll|WaitOnAddress|WakeByAddress(All|Single)|GetSystemTimePreciseAsFileTime|ProcessPrng|RoGetAgileReference|ltfs_shell(_ipc)?\.dll)\b'
foreach ($file in 'LTFSCopyGUI.exe', 'LTFSCopyGUI.Native.dll', 'ltfscopy_oxide_win7.dll') {
    $imports = & $dumpbin /nologo /imports (Join-Path $release $file)
    if ($LASTEXITCODE) { throw "Cannot inspect $file" }
    $unsupported = $imports -match $blocked
    if ($unsupported) { throw "$file imports unsupported Win7 dependencies $unsupported" }
}
