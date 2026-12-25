[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"

function Prepend-PathIdempotent {
    param([string]$Dir)
    if ([string]::IsNullOrWhiteSpace($Dir) -or -not (Test-Path -LiteralPath $Dir)) {
        throw "Required toolchain directory not found: $Dir"
    }
    $parts = ($env:PATH -split ';') | Where-Object { $_ -and ($_.TrimEnd('\') -ine $Dir.TrimEnd('\')) }
    $env:PATH = (@($Dir) + $parts) -join ';'
}

if (-not $env:JAVA_HOME) {
    $jdkCandidates = New-Object System.Collections.Generic.List[string]
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $gradleJdk = Get-ChildItem -Path (Join-Path $env:USERPROFILE ".gradle\jdks") -Directory -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName
        if ($gradleJdk) { $jdkCandidates.Add($gradleJdk) | Out-Null }
    }
    $jdkCandidates.Add("C:\Program Files\Android\Android Studio\jbr") | Out-Null
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $jdkCandidates.Add((Join-Path $env:LOCALAPPDATA "Programs\Android Studio\jbr")) | Out-Null
    }
    $jdkCandidate = $jdkCandidates | Where-Object { $_ -and (Test-Path -LiteralPath (Join-Path $_ "bin\java.exe")) } | Select-Object -First 1
    if ($jdkCandidate) {
        $env:JAVA_HOME = $jdkCandidate
    }
}
if (-not $env:ANDROID_HOME -and -not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    $env:ANDROID_HOME = Join-Path $env:LOCALAPPDATA "Android\Sdk"
}
if (-not $env:ANDROID_NDK_HOME -and -not [string]::IsNullOrWhiteSpace($env:ANDROID_HOME)) {
    $ndkRoot = Join-Path $env:ANDROID_HOME "ndk"
    $latestNdk = Get-ChildItem -Path $ndkRoot -Directory -ErrorAction SilentlyContinue |
        Sort-Object -Property @{
            Expression = {
                $ver = [version]::new(0, 0, 0, 0)
                $name = $_.Name
                if ([version]::TryParse($name, [ref]$ver)) {
                    $ver
                } elseif ($name -match '^(\d+(?:\.\d+){1,3})' -and [version]::TryParse($Matches[1], [ref]$ver)) {
                    $ver
                } else {
                    [version]::new(0, 0, 0, 0)
                }
            }
        }, @{
            Expression = { if ($_.Name -match '^\d+(?:\.\d+){1,3}$') { 1 } else { 0 } }
        }, @{
            Expression = { $_.Name }
        } -Descending |
        Select-Object -First 1 -ExpandProperty FullName
    if ($latestNdk) {
        $env:ANDROID_NDK_HOME = $latestNdk
    }
}

if ([string]::IsNullOrWhiteSpace($env:JAVA_HOME) -or -not (Test-Path -LiteralPath $env:JAVA_HOME)) {
    throw "JAVA_HOME not found: $env:JAVA_HOME"
}
if ([string]::IsNullOrWhiteSpace($env:ANDROID_HOME) -or -not (Test-Path -LiteralPath $env:ANDROID_HOME)) {
    throw "ANDROID_HOME not found: $env:ANDROID_HOME"
}
if ([string]::IsNullOrWhiteSpace($env:ANDROID_NDK_HOME) -or -not (Test-Path -LiteralPath $env:ANDROID_NDK_HOME)) {
    throw "ANDROID_NDK_HOME not found: $env:ANDROID_NDK_HOME"
}

Prepend-PathIdempotent "$env:JAVA_HOME\bin"
Prepend-PathIdempotent "$env:ANDROID_HOME\platform-tools"
Prepend-PathIdempotent "$env:ANDROID_HOME\emulator"
Prepend-PathIdempotent "$env:ANDROID_HOME\cmdline-tools\latest\bin"

Write-Host "[setup-env] JAVA_HOME=$env:JAVA_HOME"
Write-Host "[setup-env] ANDROID_HOME=$env:ANDROID_HOME"
Write-Host "[setup-env] ANDROID_NDK_HOME=$env:ANDROID_NDK_HOME"

# 1. Verify / install Android Rust targets
$installedTargets = (& rustup target list --installed) 2>&1
if ($LASTEXITCODE -ne 0) {
    throw "rustup target list --installed failed with exit code $LASTEXITCODE"
}
$requiredTargets = @("aarch64-linux-android", "x86_64-linux-android")
$missingTargets = @()
foreach ($target in $requiredTargets) {
    if ($installedTargets -notcontains $target) {
        $missingTargets += $target
    }
}
if ($missingTargets.Count -gt 0) {
    Write-Host "[setup-env] Installing Rust targets: $($missingTargets -join ', ')"
    & rustup target add @missingTargets
    if ($LASTEXITCODE -ne 0) {
        throw "rustup target add failed with exit code $LASTEXITCODE"
    }
} else {
    Write-Host "[setup-env] Android Rust targets already installed."
}

# 2. Verify / install cargo-ndk 4.1.2
$hasCargoNdk = $false
try {
    $null = & cargo ndk --version 2>$null
    if ($LASTEXITCODE -eq 0) {
        $hasCargoNdk = $true
    }
} catch {
    $hasCargoNdk = $false
}

if (-not $hasCargoNdk) {
    Write-Host "[setup-env] Installing cargo-ndk 4.1.2..."
    & cargo install cargo-ndk --version 4.1.2 --locked
    if ($LASTEXITCODE -ne 0) {
        throw "cargo install cargo-ndk failed with exit code $LASTEXITCODE"
    }
}
$ndkCliVer = & cargo ndk --version
if ($LASTEXITCODE -ne 0) {
    throw "cargo ndk --version failed with exit code $LASTEXITCODE"
}
Write-Host "[setup-env] $ndkCliVer"

# 3. Verify / create AVD rd_test
$emulatorExe = Join-Path $env:ANDROID_HOME "emulator\emulator.exe"
$avdManagerBat = Join-Path $env:ANDROID_HOME "cmdline-tools\latest\bin\avdmanager.bat"
if (-not (Test-Path -LiteralPath $emulatorExe)) {
    throw "emulator.exe not found: $emulatorExe"
}
if (-not (Test-Path -LiteralPath $avdManagerBat)) {
    throw "avdmanager.bat not found: $avdManagerBat"
}

$avdListRaw = & $emulatorExe -list-avds
if ($LASTEXITCODE -ne 0) {
    throw "emulator.exe -list-avds failed with exit code $LASTEXITCODE"
}
$avds = @($avdListRaw | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" })
if ($avds -notcontains "rd_test") {
    Write-Host "[setup-env] Creating AVD 'rd_test' (system-images;android-36;google_apis;x86_64, pixel_6)..."
    "no" | & $avdManagerBat create avd `
        --name rd_test `
        --package "system-images;android-36;google_apis;x86_64" `
        --device "pixel_6" `
        --force
    if ($LASTEXITCODE -ne 0) {
        throw "avdmanager create avd failed with exit code $LASTEXITCODE"
    }
    $avdListAfter = @((& $emulatorExe -list-avds) | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" })
    if ($LASTEXITCODE -ne 0 -or ($avdListAfter -notcontains "rd_test")) {
        throw "AVD 'rd_test' was not found after creation."
    }
} else {
    Write-Host "[setup-env] AVD 'rd_test' already exists."
}

Write-Host "[setup-env] Environment setup complete."
