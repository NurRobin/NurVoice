# Release build of the Windows programs into target\release and
# target\release-ui, ready for make-zip.ps1:
#   nurvoiced, nurvoicectl, nurvoice-ui
#   nurvoice-asr          Whisper and the ONNX models on the processor
#   nurvoice-asr-vulkan   Whisper through Vulkan (any card with a Vulkan
#                         driver); built only when VULKAN_SDK is set
#                         (install-vulkan-sdk.ps1). nurvoiced picks it once
#                         the self-test passed (nurvoiced::asr_process).
#   packaging\windows\build.ps1
$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
Push-Location $Root
try {
    function Invoke-Cargo { & cargo.exe @args; if ($LASTEXITCODE -ne 0) { throw "cargo $args failed" } }
    $Release = Join-Path $Root 'target\release'
    # no build machine paths (home directory, checkout) in the binaries
    $CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $env:RUSTFLAGS = "$env:RUSTFLAGS --remap-path-prefix=$Root=/nurvoice --remap-path-prefix=$CargoHome=/cargo".Trim()
    if ($env:VULKAN_SDK) {
        # the same binary target with other features: build it first and
        # keep a copy, the processor build below overwrites nurvoice-asr.exe
        Invoke-Cargo build --release --locked -p nurvoice-asr --bin nurvoice-asr --no-default-features --features nurvoice-asr/vulkan
        Copy-Item -Force (Join-Path $Release 'nurvoice-asr.exe') (Join-Path $Release 'nurvoice-asr-vulkan.exe')
    } else {
        Write-Warning 'VULKAN_SDK is not set: no nurvoice-asr-vulkan, transcription stays on the processor'
        Remove-Item -Force (Join-Path $Release 'nurvoice-asr-vulkan.exe') -ErrorAction SilentlyContinue
    }
    Invoke-Cargo build --release --locked -p nurvoiced --bin nurvoiced -p nurvoice-ipc --bin nurvoicectl -p nurvoice-asr --bin nurvoice-asr --no-default-features --features nurvoice-asr/onnx
    Invoke-Cargo build --profile release-ui --locked -p nurvoice-ui
} finally {
    Pop-Location
}
