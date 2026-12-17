# Build MASSCAP on Windows with the ASIO input enabled.
# Prerequisites: Rust (rustup), LLVM (winget install LLVM.LLVM or choco install llvm).
# The Steinberg ASIO SDK is downloaded by asio-sys at build time; set CPAL_ASIO_DIR
# to use a local copy instead.
$ErrorActionPreference = "Stop"
if (-not $env:LIBCLANG_PATH) {
    $candidates = @("C:\Program Files\LLVM\bin", "$env:LOCALAPPDATA\Programs\LLVM\bin")
    foreach ($c in $candidates) { if (Test-Path "$c\libclang.dll") { $env:LIBCLANG_PATH = $c; break } }
}
if (-not $env:LIBCLANG_PATH) { Write-Warning "LIBCLANG_PATH not set and LLVM not found; asio-sys bindgen will fail." }
# ASIO SDK 2.3.5 includes headers by path from the SDK root ("host/pc/asiolist.h"),
# but asio-sys 0.4 only adds host, common and host/pc: add the root for cl and bindgen.
# asio-sys uses CPAL_ASIO_DIR, else downloads to %TEMP%\asio_sdk.
$sdk = if ($env:CPAL_ASIO_DIR) { $env:CPAL_ASIO_DIR } else { Join-Path ([IO.Path]::GetTempPath()) "asio_sdk" }
$env:CL = "/I`"$sdk`" $env:CL"
# A newer MSVC STL rejects an older libclang; bindgen only reads declarations.
$env:BINDGEN_EXTRA_CLANG_ARGS = "`"-I$sdk`" -D_ALLOW_COMPILER_AND_STL_VERSION_MISMATCH $env:BINDGEN_EXTRA_CLANG_ARGS"
cargo build --release --workspace --features masscap-cli/asio,masscap/asio,masscap-play/asio
Write-Host "Binaries: target\release\masscap.exe, target\release\masscap-cli.exe, target\release\masscap-play.exe"
