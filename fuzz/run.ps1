<#
.SYNOPSIS
Builds the fuzz targets on Windows and runs one of them. Needs a nightly toolchain.

.DESCRIPTION
Replaces `cargo fuzz run`, whose coverage options make every caught panic look like a
crash on Windows. They add calls (indirect call and comparison tracing) to unwinding code,
and LLVM turns those calls into illegal instructions there. Coverage level 3 without
comparison tracing adds none.

.EXAMPLE
.\run.ps1 pre_auth -Seconds 60

.EXAMPLE
.\run.ps1 pre_auth -Reproduce artifacts\pre_auth\crash-...
#>
param(
    [Parameter(Mandatory)][ValidateSet('pre_auth', 'post_auth', 'ipc')][string]$Target,
    [int]$Seconds = 60,
    [string]$Reproduce
)
$ErrorActionPreference = 'Stop'
$triple = 'x86_64-pc-windows-msvc'

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$runtime = 'VC\Tools\MSVC\*\bin\Hostx64\x64\clang_rt.asan_dynamic-x86_64.dll'
$asan = & $vswhere -latest -products * -find $runtime | Select-Object -Last 1
if (-not $asan) { throw 'The AddressSanitizer runtime of Visual Studio is not installed.' }

$previous = $env:RUSTFLAGS, $env:PATH
Push-Location $PSScriptRoot
try {
    $env:RUSTFLAGS = @(
        '--cfg fuzzing'
        '-Cpasses=sancov-module'
        '-Cllvm-args=-sanitizer-coverage-level=3'
        '-Cllvm-args=-sanitizer-coverage-inline-8bit-counters'
        '-Cllvm-args=-sanitizer-coverage-pc-table'
        '-Zsanitizer=address'
        '-Ccodegen-units=1'
        '-Clink-arg=/include:main'
    ) -join ' '
    # An explicit target keeps these flags away from build scripts and procedural macros.
    cargo +nightly build --locked --release --bins --target $triple
    if ($LASTEXITCODE -ne 0) { throw "The build failed with exit code $LASTEXITCODE." }

    $env:PATH = "$(Split-Path $asan);$env:PATH"
    # The server catches some panics, so an exception is not a finding by itself.
    $options = '-handle_winexcept=0', '-timeout=10', '-rss_limit_mb=2048'
    $program = "target\$triple\release\$Target.exe"
    if ($Reproduce) {
        & $program @options $Reproduce
    } else {
        New-Item -ItemType Directory -Force "corpus\$Target", "artifacts\$Target" | Out-Null
        & $program @options -max_len=8192 "-max_total_time=$Seconds" `
            "-artifact_prefix=artifacts\$Target\" "corpus\$Target" "seeds\$Target"
    }
    exit $LASTEXITCODE
} finally {
    Pop-Location
    $env:RUSTFLAGS, $env:PATH = $previous
}
