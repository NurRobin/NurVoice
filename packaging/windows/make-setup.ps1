# Compiles the setup target\packages\NurVoice-VERSION-Setup.exe with Inno Setup 6
# from the folder make-zip.ps1 staged (run make-zip.ps1 first).
#   packaging\windows\make-setup.ps1 [-Suffix cuda] [-Version 0.1.0-dev.5+abc1234] [-Iscc PATH]
# scripts/windows-cross.sh does the same with ISCC.exe under Wine.
[CmdletBinding()]
param(
    [string]$Suffix = '',
    # default: NURVOICE_VERSION, else Cargo.toml (as make-zip.ps1)
    [string]$Version = '',
    # default: Inno Setup 6 in Program Files (x86), where the GitHub runner image has it
    [string]$Iscc = ''
)
$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
if (-not $Version) { $Version = $env:NURVOICE_VERSION }
if (-not $Version) {
    $Version = (Select-String -Path (Join-Path $Root 'Cargo.toml') -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
}
$FileVersion = ($Version -split '\+')[0]
$Name = "NurVoice-$FileVersion-windows-x64" + $(if ($Suffix) { "-$Suffix" } else { '' })
$Out = Join-Path $Root 'target\packages'
$Stage = Join-Path $Out $Name
if (-not (Test-Path (Join-Path $Stage 'nurvoiced.exe'))) { throw "$Stage is not staged; run make-zip.ps1 first" }

if (-not $Iscc) {
    $Iscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'
    if (-not (Test-Path $Iscc)) {
        $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if ($cmd) { $Iscc = $cmd.Source }
    }
}
if (-not (Test-Path $Iscc)) { throw 'Inno Setup 6 (ISCC.exe) not found; pass -Iscc' }

$isccArgs = @('/Q', "/DVersion=$Version", "/DStage=$Stage", "/DRoot=$Root", "/O$Out")
if ($Suffix) { $isccArgs += "/DSuffix=$Suffix" }
& $Iscc @isccArgs (Join-Path $PSScriptRoot 'nurvoice.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with $LASTEXITCODE" }
Get-ChildItem -Path $Out -Filter "NurVoice-$FileVersion*-Setup.exe" | ForEach-Object { Write-Host $_.FullName }
