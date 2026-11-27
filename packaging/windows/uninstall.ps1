# Removes NurVoice for the current user: stops it, deletes the programs in
# %LOCALAPPDATA%\Programs\NurVoice, the Start menu shortcut, the autostart
# value and the Apps entry. Then asks whether the archive, the models and the
# settings go too; the answer that keeps them is the default.
#   uninstall.ps1           ask
#   uninstall.ps1 -Yes      no questions, keep archive, models, settings
#   uninstall.ps1 -Purge    no questions, delete those as well
[CmdletBinding()]
param(
    [switch]$Yes,
    [switch]$Purge
)
$ErrorActionPreference = 'Stop'

$Dest = Join-Path $env:LOCALAPPDATA 'Programs\NurVoice'
$Data = Join-Path $env:LOCALAPPDATA 'NurVoice'
$Config = Join-Path $env:APPDATA 'NurVoice'
$Shortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\NurVoice.lnk'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NurVoice'

function Confirm-Delete([string]$Question) {
    if ($Purge) { return $true }
    if ($Yes -or -not [Environment]::UserInteractive) { return $false }
    $answer = Read-Host "$Question [y/N]"
    return $answer -match '^[yYjJ]'
}

$ctl = Join-Path $Dest 'nurvoicectl.exe'
# Windows PowerShell 5.1 turns stderr of a program into an error, which
# $ErrorActionPreference = 'Stop' makes fatal: a stopped daemon is fine here.
if (Test-Path $ctl) { try { & $ctl shutdown 2>$null | Out-Null } catch {}; Start-Sleep -Seconds 1 }
Get-Process -Name 'nurvoiced', 'nurvoice-ui', 'nurvoice-asr', 'nurvoice-asr-vulkan' -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith($Dest, [StringComparison]::OrdinalIgnoreCase) } |
    Stop-Process -Force
Start-Sleep -Milliseconds 500

Remove-ItemProperty -Path $RunKey -Name 'NurVoice' -ErrorAction SilentlyContinue
Remove-Item -Path $Shortcut -Force -ErrorAction SilentlyContinue
Remove-Item -Path $UninstallKey -Recurse -Force -ErrorAction SilentlyContinue
# PowerShell has read this script already; deleting its folder is fine
Remove-Item -Path $Dest -Recurse -Force -ErrorAction SilentlyContinue
Write-Host "removed $Dest"

if (Test-Path $Data) {
    if (Confirm-Delete "Delete the archive (recordings, transcripts, notes) in $Data?") {
        Get-ChildItem -Path $Data -Force | Where-Object { $_.Name -notin 'models', 'models-bench' } |
            Remove-Item -Recurse -Force
    }
    $models = Join-Path $Data 'models'
    if ((Test-Path $models) -and (Confirm-Delete "Delete the downloaded speech models in $models?")) {
        Remove-Item -Path $models, (Join-Path $Data 'models-bench') -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (-not (Get-ChildItem -Path $Data -Force)) { Remove-Item -Path $Data -Force }
}

if ((Test-Path $Config) -and (Confirm-Delete "Delete the settings in $Config and the AI API keys?")) {
    Remove-Item -Path $Config -Recurse -Force
    # API keys are generic credentials of the service "nurvoice" (target name.nurvoice)
    cmdkey /list | Select-String -Pattern 'Target:\s*(\S*\.nurvoice)\s*$' |
        ForEach-Object { cmdkey /delete:$($_.Matches[0].Groups[1].Value) | Out-Null }
}

Write-Host 'NurVoice removed'
