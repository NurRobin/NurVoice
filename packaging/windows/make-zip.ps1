# Packs a finished Windows release build into target\packages\NurVoice-VERSION-windows-x64.zip:
# the programs, DLLs ONNX Runtime put next to them, the Visual C++ runtime,
# install.ps1, uninstall.ps1, the license texts and a VERSION file.
#   packaging\windows\make-zip.ps1 [-TargetDir target] [-Suffix cuda] [-VcRuntimeDir DIR] [-Version 0.1.0-dev.5+abc1234]
# A cross build passes -TargetDir target\x86_64-pc-windows-msvc and the folder
# with the runtime DLLs (scripts/windows-cross.sh does both).
[CmdletBinding()]
param(
    [string]$TargetDir = 'target',
    [string]$Suffix = '',
    # folder with vcruntime140.dll and msvcp140.dll; default: the redist of
    # the newest Visual Studio, found with vswhere
    [string]$VcRuntimeDir = '',
    # the version the programs were built as (a dev build sets
    # NURVOICE_VERSION); default: NURVOICE_VERSION, else Cargo.toml
    [string]$Version = ''
)
$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$Release = Join-Path (Join-Path $Root $TargetDir) 'release'
if (-not $Version) { $Version = $env:NURVOICE_VERSION }
if (-not $Version) {
    $Version = (Select-String -Path (Join-Path $Root 'Cargo.toml') -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
}
# build metadata (+sha) stays out of file names
$FileVersion = ($Version -split '\+')[0]
$Name = "NurVoice-$FileVersion-windows-x64" + $(if ($Suffix) { "-$Suffix" } else { '' })
$Out = Join-Path $Root 'target\packages'
$Stage = Join-Path $Out $Name

Remove-Item -Recurse -Force $Stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
foreach ($exe in 'nurvoiced.exe', 'nurvoice-asr.exe', 'nurvoicectl.exe') {
    Copy-Item (Join-Path $Release $exe) $Stage
}
# GPU builds of the transcription child, when build.ps1 made them
Get-ChildItem -Path $Release -Filter 'nurvoice-asr-*.exe' | Copy-Item -Destination $Stage
# the UI comes from the size profile (see Cargo.toml, profile.release-ui)
Copy-Item (Join-Path (Join-Path (Join-Path $Root $TargetDir) 'release-ui') 'nurvoice-ui.exe') $Stage
Get-ChildItem -Path $Release -Filter '*.dll' | Copy-Item -Destination $Stage
# The programs link the C runtime dynamically (ONNX Runtime's static library
# needs that), and a fresh Windows has no Visual C++ redistributable: the DLLs
# go next to the programs, the app-local install Microsoft documents.
if (-not $VcRuntimeDir) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $VcRuntimeDir = & $vswhere -latest -products * -find 'VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT' |
            Sort-Object | Select-Object -Last 1
    }
}
if (-not $VcRuntimeDir) { throw 'Visual C++ runtime not found; pass -VcRuntimeDir' }
foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'msvcp140_1.dll') {
    Copy-Item (Join-Path $VcRuntimeDir $dll) $Stage
}
Copy-Item (Join-Path $PSScriptRoot 'install.ps1'), (Join-Path $PSScriptRoot 'uninstall.ps1') $Stage
Copy-Item (Join-Path $Root 'LICENSE') (Join-Path $Stage 'LICENSE.txt')
Copy-Item (Join-Path $Root 'crates\nurvoice-ui\fonts\OFL.txt') (Join-Path $Stage 'OFL-fonts.txt')
# the settings page "licenses" opens it next to the programs
Copy-Item (Join-Path $Root 'THIRD-PARTY-LICENSES.md') $Stage
Set-Content -Path (Join-Path $Stage 'VERSION') -Value $Version -NoNewline

$Zip = "$Stage.zip"
Remove-Item -Force $Zip -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $Zip
Write-Host $Zip
