[CmdletBinding()]
param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release"
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot

function Ensure-PathDir {
    param([string]$Dir)
    if ((Test-Path -LiteralPath $Dir)) {
        $parts = ($env:PATH -split ';') | Where-Object { $_ -and ($_.TrimEnd('\') -ine $Dir.TrimEnd('\')) }
        $env:PATH = (@($Dir) + $parts) -join ';'
    }
}

if (-not $env:JAVA_HOME) {
    $jdkCandidate = @(
        (Get-ChildItem -Path (Join-Path $env:USERPROFILE ".gradle\jdks") -Directory -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName),
        "C:\Program Files\Android\Android Studio\jbr",
        (Join-Path $env:LOCALAPPDATA "Programs\Android Studio\jbr")
    ) | Where-Object { $_ -and (Test-Path -LiteralPath (Join-Path $_ "bin\java.exe")) } | Select-Object -First 1
    if ($jdkCandidate) {
        $env:JAVA_HOME = $jdkCandidate
    }
}
if (-not $env:ANDROID_HOME) {
    $env:ANDROID_HOME = Join-Path $env:LOCALAPPDATA "Android\Sdk"
}
if (-not $env:ANDROID_NDK_HOME) {
    $ndkRoot = Join-Path $env:ANDROID_HOME "ndk"
    $latestNdk = Get-ChildItem -Path $ndkRoot -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending |
        Select-Object -First 1 -ExpandProperty FullName
    if ($latestNdk) {
        $env:ANDROID_NDK_HOME = $latestNdk
    }
}

Ensure-PathDir "$env:JAVA_HOME\bin"
Ensure-PathDir "$env:ANDROID_HOME\platform-tools"
Ensure-PathDir "$env:ANDROID_HOME\emulator"
Ensure-PathDir "$env:ANDROID_HOME\cmdline-tools\latest\bin"

Push-Location $RepoRoot
try {
    $jniOut = "android/app/src/main/jniLibs"
    $javaOut = "android/app/src/main/java"

    New-Item -ItemType Directory -Force -Path $jniOut | Out-Null
    New-Item -ItemType Directory -Force -Path $javaOut | Out-Null

    $ndkArgs = @(
        "ndk",
        "-t", "arm64-v8a",
        "-t", "x86_64",
        "-P", "26",
        "-o", $jniOut,
        "build",
        "-p", "core-client-ffi"
    )
    $prevRustFlags = $env:RUSTFLAGS
    if ($Profile -eq "release") {
        $ndkArgs += "--release"
        $remapFlags = "--remap-path-prefix=$env:USERPROFILE=/u --remap-path-prefix=$RepoRoot=/w -C strip=debuginfo"
        if ([string]::IsNullOrWhiteSpace($env:RUSTFLAGS)) {
            $env:RUSTFLAGS = $remapFlags
        } elseif (-not $env:RUSTFLAGS.Contains("--remap-path-prefix=")) {
            $env:RUSTFLAGS = "$($env:RUSTFLAGS) $remapFlags"
        }
    }

    Write-Host "[build-android-ffi] Running: cargo $($ndkArgs -join ' ')"
    try {
        & cargo @ndkArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo ndk build failed with exit code $LASTEXITCODE"
        }
    } finally {
        $env:RUSTFLAGS = $prevRustFlags
    }

    $x86So = Join-Path $RepoRoot "android\app\src\main\jniLibs\x86_64\libcore_client_ffi.so"
    $armSo = Join-Path $RepoRoot "android\app\src\main\jniLibs\arm64-v8a\libcore_client_ffi.so"
    if (-not (Test-Path -LiteralPath $x86So) -or ((Get-Item -LiteralPath $x86So).Length -eq 0)) {
        throw "Missing or empty x86_64 shared library: $x86So"
    }
    if (-not (Test-Path -LiteralPath $armSo) -or ((Get-Item -LiteralPath $armSo).Length -eq 0)) {
        throw "Missing or empty arm64-v8a shared library: $armSo"
    }

    Write-Host "[build-android-ffi] Generating UniFFI Kotlin bindings..."
    & cargo run -p core-client-ffi --bin uniffi-bindgen -- `
        generate `
        --library "android/app/src/main/jniLibs/x86_64/libcore_client_ffi.so" `
        --language kotlin `
        --no-format `
        --out-dir $javaOut
    if ($LASTEXITCODE -ne 0) {
        throw "uniffi-bindgen generate failed with exit code $LASTEXITCODE"
    }

    $ktFile = Join-Path $RepoRoot "android\app\src\main\java\uniffi\core_client_ffi\core_client_ffi.kt"
    if (-not (Test-Path -LiteralPath $ktFile) -or ((Get-Item -LiteralPath $ktFile).Length -eq 0)) {
        throw "Missing or empty generated Kotlin file: $ktFile"
    }

    Write-Host "[build-android-ffi] Generated artifacts:"
    Write-Host "  - $armSo"
    Write-Host "  - $x86So"
    Write-Host "  - $ktFile"
} finally {
    Pop-Location
}
