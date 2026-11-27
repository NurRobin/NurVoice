# Installs the LunarG Vulkan SDK on a CI runner (headers, vulkan-1.lib and
# glslc, which whisper.cpp's Vulkan backend needs to build) and hands
# VULKAN_SDK and its Bin folder to the following steps.
#   packaging\windows\install-vulkan-sdk.ps1
# Version and checksum are pinned; the checksum is the one LunarG publishes at
# https://vulkan.lunarg.com/sdk/sha/VERSION/windows/vulkansdk-windows-X64-VERSION.exe.json
$ErrorActionPreference = 'Stop'
$Version = '1.4.341.1'
$Sha256 = 'bcf2d75aa9556889ab974858666e20b3655b6055a0db704ccb47279ff33b5bfe'
$Root = "C:\VulkanSDK\$Version"

if (-not (Test-Path (Join-Path $Root 'Bin\glslc.exe'))) {
    $Exe = Join-Path $env:RUNNER_TEMP "vulkansdk-$Version.exe"
    Invoke-WebRequest -UseBasicParsing -Uri "https://sdk.lunarg.com/sdk/download/$Version/windows/vulkansdk-windows-X64-$Version.exe" -OutFile $Exe
    $Got = (Get-FileHash -Algorithm SHA256 $Exe).Hash.ToLowerInvariant()
    if ($Got -ne $Sha256) { throw "Vulkan SDK checksum mismatch: $Got" }
    & $Exe --root $Root --accept-licenses --default-answer --confirm-command install | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Vulkan SDK installer exited with $LASTEXITCODE" }
}
if (-not (Test-Path (Join-Path $Root 'Lib\vulkan-1.lib'))) { throw "Vulkan SDK incomplete in $Root" }
"VULKAN_SDK=$Root" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
(Join-Path $Root 'Bin') | Out-File -Append -Encoding utf8 $env:GITHUB_PATH
