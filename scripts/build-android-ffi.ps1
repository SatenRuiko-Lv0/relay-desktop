[CmdletBinding()]
param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release",
    [ValidateSet("arm64-v8a", "x86_64", "armeabi-v7a", "x86")]
    [string[]]$Abis = @("arm64-v8a", "x86_64")
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Abis = @($Abis | Select-Object -Unique)
if ($Abis.Count -eq 0) {
    throw "At least one ABI must be specified via -Abis."
}

function Ensure-PathDir {
    param([string]$Dir)
    if ($Dir -and (Test-Path -LiteralPath $Dir)) {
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
        Sort-Object -Property @{
            Expression = {
                $v = $null
                if ([System.Version]::TryParse($_.Name, [ref]$v)) { $v } else { [System.Version]::new(0, 0) }
            }
        }, Name -Descending |
        Select-Object -First 1 -ExpandProperty FullName
    if ($latestNdk) {
        $env:ANDROID_NDK_HOME = $latestNdk
    }
}
if (-not $env:ANDROID_NDK_HOME -or -not (Test-Path -LiteralPath $env:ANDROID_NDK_HOME)) {
    throw "ANDROID_NDK_HOME is unset or does not exist: '$($env:ANDROID_NDK_HOME)'"
}

if ($env:JAVA_HOME) {
    Ensure-PathDir (Join-Path $env:JAVA_HOME "bin")
}
Ensure-PathDir (Join-Path $env:ANDROID_HOME "platform-tools")
Ensure-PathDir (Join-Path $env:ANDROID_HOME "emulator")
Ensure-PathDir (Join-Path $env:ANDROID_HOME "cmdline-tools\latest\bin")

Push-Location $RepoRoot
try {
    $jniOut = "android/app/src/main/jniLibs"
    $javaOut = "android/app/src/main/java"
    $jniOutAbs = Join-Path $RepoRoot $jniOut

    New-Item -ItemType Directory -Force -Path $jniOut | Out-Null
    New-Item -ItemType Directory -Force -Path $javaOut | Out-Null

    # Clean stale ABI directories not in the requested build matrix and remove old outputs
    # so a partial build failure cannot silently reuse stale .so artifacts.
    Get-ChildItem -Path $jniOutAbs -Directory -ErrorAction SilentlyContinue | ForEach-Object {
        if ($Abis -notcontains $_.Name) {
            Write-Host "[build-android-ffi] Removing stale jniLibs ABI dir: $($_.FullName)"
            Remove-Item -LiteralPath $_.FullName -Recurse -Force
        } else {
            $oldSo = Join-Path $_.FullName "libcore_client_ffi.so"
            if (Test-Path -LiteralPath $oldSo) {
                Remove-Item -LiteralPath $oldSo -Force
            }
        }
    }

    $ndkArgs = @("ndk")
    foreach ($abi in $Abis) {
        $ndkArgs += @("-t", $abi)
    }
    $ndkArgs += @(
        "-P", "26",
        "-o", $jniOut,
        "build",
        "--locked",
        "-p", "core-client-ffi"
    )
    if ($Profile -eq "release") {
        $ndkArgs += "--release"
    }

    $prevEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
    $prevRustFlags = $env:RUSTFLAGS
    $sep = [string][char]0x1F
    $flagList = New-Object System.Collections.Generic.List[string]
    if (-not [string]::IsNullOrEmpty($prevEncodedFlags)) {
        foreach ($f in ($prevEncodedFlags -split [char]0x1F)) {
            if ($f) { $flagList.Add($f) }
        }
    } elseif (-not [string]::IsNullOrWhiteSpace($prevRustFlags)) {
        foreach ($f in ($prevRustFlags -split '\s+')) {
            if ($f) { $flagList.Add($f) }
        }
    }

    # Always align PT_LOAD segments to 16 KB for Android 15/16 devices.
    $flagList.Add("-C")
    $flagList.Add("link-arg=-Wl,-z,max-page-size=16384")

    if ($Profile -eq "release") {
        $flagList.Add("-C")
        $flagList.Add("strip=debuginfo")
        if ($env:USERPROFILE) {
            $flagList.Add("--remap-path-prefix=$($env:USERPROFILE)=/u")
        }
        $flagList.Add("--remap-path-prefix=$RepoRoot=/w")
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".cargo" } else { "" }
        if ($cargoHome) {
            $flagList.Add("--remap-path-prefix=$cargoHome=/c")
        }
    }

    $env:RUSTFLAGS = $null
    $env:CARGO_ENCODED_RUSTFLAGS = ($flagList -join $sep)

    Write-Host "[build-android-ffi] Running: cargo $($ndkArgs -join ' ')"
    try {
        & cargo @ndkArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo ndk build failed with exit code $LASTEXITCODE"
        }
    } finally {
        $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedFlags
        $env:RUSTFLAGS = $prevRustFlags
    }

    $builtLibs = @()
    foreach ($abi in $Abis) {
        $soPath = Join-Path $jniOutAbs "$abi\libcore_client_ffi.so"
        if (-not (Test-Path -LiteralPath $soPath) -or ((Get-Item -LiteralPath $soPath).Length -eq 0)) {
            throw "Missing or empty $abi shared library: $soPath"
        }
        $builtLibs += $soPath
    }

    $bindgenAbi = if ($Abis -contains "arm64-v8a") { "arm64-v8a" } else { $Abis[0] }
    $bindgenSo = Join-Path $jniOut "$bindgenAbi/libcore_client_ffi.so"

    Write-Host "[build-android-ffi] Generating UniFFI Kotlin bindings from $bindgenSo..."
    & cargo run --locked -p core-client-ffi --bin uniffi-bindgen -- `
        generate `
        --library $bindgenSo `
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

    if ($Profile -eq "release") {
        $llvmStrip = Join-Path $env:ANDROID_NDK_HOME "toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-strip.exe"
        if (-not (Test-Path -LiteralPath $llvmStrip)) {
            throw "Missing NDK llvm-strip: $llvmStrip"
        }
        foreach ($so in $builtLibs) {
            $beforeBytes = (Get-Item -LiteralPath $so).Length
            & $llvmStrip --strip-all $so
            if ($LASTEXITCODE -ne 0) {
                throw "llvm-strip failed for $so with exit code $LASTEXITCODE"
            }
            $afterBytes = (Get-Item -LiteralPath $so).Length
            Write-Host "[build-android-ffi] Stripped $so : $beforeBytes -> $afterBytes bytes"
        }
    }

    Write-Host "[build-android-ffi] Generated artifacts:"
    foreach ($so in $builtLibs) {
        Write-Host "  - $so"
    }
    Write-Host "  - $ktFile"
} finally {
    Pop-Location
}
