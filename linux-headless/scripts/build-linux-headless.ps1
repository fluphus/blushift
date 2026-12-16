#requires -Version 5.1
<#
.SYNOPSIS
    Build the Blushift Linux headless CLI for x86_64-unknown-linux-musl (static ELF)
    and verify its ELF headers.

.DESCRIPTION
    Builds only the standalone `linux-headless/` crate (NOT the Tauri GUI) for the musl
    target. rustup's bundled `rust-lld` links Rust objects, but the unified kernel now
    pulls `ring` (via rustls/ureq) and therefore needs a musl-capable C toolchain:
    install `musl-tools` (musl-gcc) or an `x86_64-linux-musl-gcc` cross compiler in WSL
    before expecting a fully static build to succeed. rust-lld alone only covers
    Rust-owned objects; a missing C toolchain fails the build honestly.

    The musl settings in linux-headless/.cargo/config.toml use a static non-PIE ELF
    to avoid intermittent startup failures under QEMU Alpine.

    The output is a Linux ELF; Windows cannot execute it. This script only verifies the
    ELF structure/static linkage. It does NOT prove the binary runs on Linux.

.PARAMETER Target
    Default: x86_64-unknown-linux-musl

.PARAMETER SkipTargetAdd
    Skip `rustup target add` when the target is already installed.

.PARAMETER SkipVerify
    Skip the llvm-readobj ELF checks (also skipped with a warning if llvm-readobj is absent).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\linux-headless\scripts\build-linux-headless.ps1
#>
[CmdletBinding()]
param(
    [string]$Target = 'x86_64-unknown-linux-musl',
    [switch]$SkipTargetAdd,
    [switch]$SkipVerify
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$CrateRoot = Split-Path -Parent $PSScriptRoot
$BinName = 'blushift-linux-headless'

function Invoke-Checked {
    param(
        [Parameter(Mandatory = $true)][scriptblock]$Command,
        [Parameter(Mandatory = $true)][string]$What
    )
    & $Command
    if ($LASTEXITCODE -ne 0) {
        throw "$What failed (exit=$LASTEXITCODE)"
    }
}

Push-Location $CrateRoot
try {
    Write-Host "[1/4] rustup target: $Target"
    $installed = & rustup target list --installed
    if ($LASTEXITCODE -ne 0) { throw 'rustup is not available; install a Rust toolchain first' }
    if (-not ($installed -contains $Target)) {
        if ($SkipTargetAdd) { throw "target $Target is missing (with -SkipTargetAdd)" }
        Invoke-Checked { rustup target add $Target } "rustup target add $Target"
    }

    Write-Host '[2/4] locate rust-lld (LLD linker bundled with Rust)'
    $rustcVersion = & rustc -vV
    if ($LASTEXITCODE -ne 0) { throw 'rustc is not available' }
    $hostLine = $rustcVersion | Where-Object { $_ -match '^host: ' } | Select-Object -First 1
    if (-not $hostLine) { throw 'cannot parse host triple from `rustc -vV`' }
    $hostTriple = ($hostLine -replace '^host: ', '').Trim()
    $sysroot = (& rustc --print sysroot).Trim()
    $lldDir = Join-Path $sysroot "lib/rustlib/$hostTriple/bin"
    $rustLld = Join-Path $lldDir 'rust-lld'
    if (-not (Test-Path -LiteralPath $rustLld)) {
        $rustLld = Join-Path $lldDir 'rust-lld.exe'
    }
    $linkerVar = "CARGO_TARGET_$(($Target -replace '-', '_').ToUpper())_LINKER"
    if (-not (Test-Path -LiteralPath $rustLld)) {
        throw "rust-lld not found in $lldDir; alternative: install musl tools and set $linkerVar"
    }
    Set-Item -Path "env:$linkerVar" -Value $rustLld
    Write-Host "      $linkerVar = $rustLld"

    # `ring` (rustls/ureq) ships C/asm; rust-lld cannot compile it. Detect a
    # musl-capable C compiler and warn instead of pretending rust-lld is enough.
    $muslCc = @('musl-gcc', 'x86_64-linux-musl-gcc', 'x86_64-unknown-linux-musl-gcc') |
        Where-Object { Get-Command $_ -ErrorAction SilentlyContinue } |
        Select-Object -First 1
    if (-not $muslCc) {
        Write-Warning 'No musl-capable C compiler found (musl-gcc / x86_64-linux-musl-gcc).'
        Write-Warning 'The build will likely fail in ring while compiling C/asm. Install musl-tools (WSL) or use a musl cross toolchain.'
    }
    else {
        Write-Host "      musl C compiler: $($muslCc.Source)"
    }

    Write-Host "[3/4] cargo build --release --target $Target"
    Invoke-Checked { cargo build --release --target $Target } 'cargo build --release'

    $exe = Join-Path $CrateRoot "target/$Target/release/$BinName"
    if (-not (Test-Path -LiteralPath $exe)) { throw "build reported success but artifact is missing: $exe" }
    $item = Get-Item -LiteralPath $exe
    $sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
    Write-Host "[4/4] artifact: $($item.FullName)"
    Write-Host "      size: $($item.Length) bytes ($([math]::Round($item.Length / 1MB, 3)) MiB)"
    Write-Host "      sha256: $sha"

    if (-not $SkipVerify) {
        $readobj = Join-Path $lldDir 'llvm-readobj'
        if (-not (Test-Path -LiteralPath $readobj)) {
            $readobj = Join-Path $lldDir 'llvm-readobj.exe'
        }
        if (-not (Test-Path -LiteralPath $readobj)) {
            Write-Warning 'llvm-readobj not found; skipping ELF verification (no pass is claimed)'
        }
        else {
            $headers = (& $readobj --file-headers $exe | Out-String)
            if ($headers -notmatch 'Format:\s+elf64-x86-64') { throw 'ELF check failed: not elf64-x86-64' }
            if ($headers -notmatch 'Arch:\s+x86_64') { throw 'ELF check failed: arch is not x86_64' }
            # .cargo/config.toml: relocation-model=static => ET_EXEC (not static PIE).
            if ($headers -notmatch 'Type:\s+Executable') {
                throw "ELF check failed: expected Type Executable (static non-PIE); got:$headers"
            }

            $programHeaders = (& $readobj --program-headers $exe | Out-String)
            if ($programHeaders -match 'PT_INTERP') { throw 'ELF check failed: PT_INTERP present (not static)' }

            # No DT_NEEDED: no dynamic dependency on host glibc/musl.
            $dynamic = (& $readobj --dynamic-table $exe 2>&1 | Out-String)
            if ($dynamic -match 'NEEDED') { throw 'ELF check failed: DT_NEEDED present (not fully static)' }

            Write-Host '      ELF: elf64-x86-64; Type Executable (static non-PIE); no PT_INTERP; no DT_NEEDED (static)'
            Write-Host '      NOTE: structural check only; the binary was not executed on Linux.'
        }
    }
}
finally {
    Pop-Location
}
