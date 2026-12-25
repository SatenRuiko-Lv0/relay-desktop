[CmdletBinding()]
param(
    [string]$Repo = $(if ($env:RELAY_REPO) { $env:RELAY_REPO } else { "SatenRuiko-Lv0/relay-desktop" }),
    [string]$Version = $(if ($env:RELAY_VERSION) { $env:RELAY_VERSION } else { "latest" }),
    [string]$Bin = $(if ($env:RELAY_BIN) { $env:RELAY_BIN } else { "" }),
    [string]$InstallDir = $(if ($env:RELAY_INSTALL_DIR) { $env:RELAY_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "RelayDesktop" }),
    [int]$IpcPort = 19850,
    [switch]$Minimized,
    [switch]$NoAutostart,
    [switch]$NoShortcut,
    [switch]$DesktopShortcut,
    [switch]$NoVerifySha256,
    [switch]$NoLaunch,
    [switch]$Uninstall,
    [switch]$PurgeData,
    [switch]$AllowSmallTestBinary
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
}

$AssetName = "relay-host-app-windows-x86_64.exe"
$SumsName = "SHA256SUMS.txt"
$ExeName = "relay-host-app.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$RunRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "RelayDesktopHost"
$LegacyTaskName = "RelayDesktopHost"
$StartMenuShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Relay Desktop.lnk"
$DesktopShortcutPath = Join-Path ([Environment]::GetFolderPath("Desktop")) "Relay Desktop.lnk"
$DataDir = Join-Path $env:LOCALAPPDATA "RustDeskP2P\host"

function Exit-Script {
    param([int]$Code)
    $global:LASTEXITCODE = $Code
    if ($PSCommandPath) {
        exit $Code
    }
    if ($Code -ne 0) {
        throw "install-host-windows exited with code $Code"
    }
    return
}

function Write-Step {
    param([string]$Message)
    Write-Host "[relay-host] $Message"
}

function Write-WarnLine {
    param([string]$Message)
    Write-Host "[relay-host] WARN: $Message" -ForegroundColor Yellow
}

function Write-ErrLine {
    param([string]$Message)
    Write-Host "[relay-host] ERROR: $Message" -ForegroundColor Red
}

function Test-HostHealth {
    param([int]$Port)
    try {
        $resp = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/health" -Method Get -TimeoutSec 1 -UseBasicParsing -ErrorAction Stop
        return ($null -ne $resp -and $resp.ok -eq $true)
    } catch {
        return $false
    }
}

function Get-HostIpcToken {
    param([string]$HostDataDir)
    if ([string]::IsNullOrWhiteSpace($HostDataDir)) {
        return $null
    }
    $tokenPath = Join-Path $HostDataDir "ipc_token"
    if (-not (Test-Path -LiteralPath $tokenPath -PathType Leaf)) {
        return $null
    }
    try {
        $raw = Get-Content -LiteralPath $tokenPath -Raw -ErrorAction Stop
        if ($null -eq $raw) {
            return $null
        }
        $trimmed = $raw.Trim()
        if ($trimmed -match '^[0-9a-fA-F]{64}$') {
            return $trimmed
        }
        return $null
    } catch {
        return $null
    }
}

function Request-GracefulShutdown {
    param(
        [int]$Port,
        [string]$HostDataDir = $DataDir
    )
    if (-not (Test-HostHealth -Port $Port)) {
        return $false
    }
    try {
        $reqParams = @{
            Uri             = "http://127.0.0.1:$Port/host/shutdown"
            Method          = "Post"
            Body            = "{}"
            ContentType     = "application/json"
            TimeoutSec      = 2
            UseBasicParsing = $true
            ErrorAction     = "Stop"
        }
        $token = Get-HostIpcToken -HostDataDir $HostDataDir
        if ($token) {
            $reqParams["Headers"] = @{ "X-Relay-Token" = $token }
        }
        Invoke-RestMethod @reqParams | Out-Null
        return $true
    } catch {
        return $false
    }
}

function Get-MatchingHostProcesses {
    param([string]$ExpectedPath)
    $normExpected = [System.IO.Path]::GetFullPath($ExpectedPath).ToLowerInvariant()
    $matches = New-Object System.Collections.Generic.List[object]
    $inaccessibleCount = 0
    $procs = Get-Process -Name "relay-host-app" -ErrorAction SilentlyContinue
    foreach ($p in $procs) {
        $procPath = $null
        try {
            $procPath = $p.MainModule.FileName
        } catch {
            $procPath = $null
        }
        if ([string]::IsNullOrWhiteSpace($procPath)) {
            $inaccessibleCount++
            continue
        }
        try {
            if ([System.IO.Path]::GetFullPath($procPath).ToLowerInvariant() -eq $normExpected) {
                $matches.Add($p) | Out-Null
            }
        } catch {
        }
    }
    return [PSCustomObject]@{
        Matches = $matches
        InaccessibleCount = $inaccessibleCount
    }
}

function Stop-InstalledHost {
    param(
        [string]$ExpectedPath,
        [int]$Port
    )
    $shouldCallIpc = $true
    if (Test-Path -LiteralPath $ExpectedPath) {
        $probe = Get-MatchingHostProcesses -ExpectedPath $ExpectedPath
        if ($probe.Matches.Count -eq 0 -and $probe.InaccessibleCount -eq 0 -and $Port -ne 19850) {
            $shouldCallIpc = $false
        }
    }
    if ($shouldCallIpc) {
        if (Request-GracefulShutdown -Port $Port) {
            Write-Step "Requested graceful shutdown of running relay-host-app..."
            for ($i = 0; $i -lt 25; $i++) {
                Start-Sleep -Milliseconds 200
                $state = Get-MatchingHostProcesses -ExpectedPath $ExpectedPath
                if ($state.Matches.Count -eq 0 -and -not (Test-HostHealth -Port $Port)) {
                    break
                }
            }
        }
    }

    $after = Get-MatchingHostProcesses -ExpectedPath $ExpectedPath
    foreach ($p in $after.Matches) {
        try {
            Stop-Process -Id $p.Id -Force -ErrorAction Stop
            Write-Step "Stopped existing user process (PID $($p.Id))."
        } catch {
            Write-WarnLine "Could not stop PID $($p.Id): $($_.Exception.Message)"
        }
    }
    for ($i = 0; $i -lt 15; $i++) {
        $check = Get-MatchingHostProcesses -ExpectedPath $ExpectedPath
        if ($check.Matches.Count -eq 0) {
            break
        }
        Start-Sleep -Milliseconds 200
    }
}

function Test-PeBinary {
    param(
        [string]$Path,
        [switch]$AllowSmall
    )
    $item = Get-Item -LiteralPath $Path -ErrorAction Stop
    if (-not $AllowSmall -and $item.Length -lt 1048576) {
        throw "Candidate binary is unexpectedly small ($($item.Length) bytes): $Path"
    }
    if ($item.Length -lt 2) {
        throw "Candidate binary is empty: $Path"
    }
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        $b0 = $fs.ReadByte()
        $b1 = $fs.ReadByte()
    } finally {
        $fs.Dispose()
    }
    if ($b0 -ne 0x4D -or $b1 -ne 0x5A) {
        throw "Candidate file is not a valid Windows executable (missing MZ header)."
    }
}

function Get-FileSha256Hex {
    param([string]$FilePath)
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    $fs = [System.IO.File]::OpenRead($FilePath)
    try {
        $hashBytes = $sha256.ComputeHash($fs)
    } finally {
        $fs.Dispose()
        $sha256.Dispose()
    }
    return ([System.BitConverter]::ToString($hashBytes).Replace("-", "").ToLowerInvariant())
}

function Verify-Sha256File {
    param(
        [string]$FilePath,
        [string]$SumsPath,
        [string]$ExpectedName
    )
    $expectedHash = $null
    foreach ($rawLine in (Get-Content -LiteralPath $SumsPath -ErrorAction Stop)) {
        $line = $rawLine.Trim()
        if ([string]::IsNullOrEmpty($line) -or $line.StartsWith("#")) {
            continue
        }
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $name = $Matches[2].Trim()
            if ($name -eq $ExpectedName) {
                $expectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expectedHash) {
        throw "SHA256SUMS.txt does not contain an entry for '$ExpectedName'."
    }
    $actualHash = Get-FileSha256Hex -FilePath $FilePath
    if ($actualHash -ne $expectedHash) {
        throw "SHA-256 mismatch for $ExpectedName (expected $expectedHash, got $actualHash)."
    }
    Write-Step "SHA-256 verified ($actualHash)."
}

function New-ShortcutFile {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$WorkingDir
    )
    $parent = Split-Path -Path $ShortcutPath -Parent
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $shell = New-Object -ComObject WScript.Shell
    $sc = $shell.CreateShortcut($ShortcutPath)
    $sc.TargetPath = $TargetPath
    $sc.WorkingDirectory = $WorkingDir
    $sc.Description = "Relay Desktop - Windows Remote Host"
    $sc.Save()
}

function Test-LegacyElevatedTask {
    $proc = $null
    try {
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = "schtasks.exe"
        $psi.Arguments = "/Query /TN $LegacyTaskName"
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $proc = [System.Diagnostics.Process]::Start($psi)
        if ($null -eq $proc) {
            return $false
        }
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(3000)) {
            try { $proc.Kill() } catch {}
            return $false
        }
        $stdoutTask.Wait(1000) | Out-Null
        $stderrTask.Wait(1000) | Out-Null
        $null = if ($stdoutTask.IsCompleted -and -not $stdoutTask.IsFaulted) { $stdoutTask.Result } else { "" }
        $stderr = if ($stderrTask.IsCompleted -and -not $stderrTask.IsFaulted) { $stderrTask.Result } else { "" }
        if ($proc.ExitCode -eq 0) {
            return $true
        }
        $zhDenied = -join ([char[]]@(0x62D2, 0x7EDD, 0x8BBF, 0x95EE))
        if ($stderr -match "Access is denied" -or $stderr.Contains($zhDenied)) {
            return $true
        }
        return $false
    } catch {
        return $false
    } finally {
        if ($null -ne $proc) {
            $proc.Dispose()
        }
    }
}

function Test-IsAdministrator {
    try {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $principal = New-Object Security.Principal.WindowsPrincipal($identity)
        return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

function Get-RelayServiceImagePath {
    try {
        $item = Get-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\RelayDesktopService" -Name "ImagePath" -ErrorAction Stop
        return [string]$item.ImagePath
    } catch {
        return $null
    }
}

function Test-LegacyServiceInInstallDir {
    param(
        [string]$ServiceImagePath,
        [string]$UserInstallDir
    )
    if ([string]::IsNullOrWhiteSpace($ServiceImagePath)) {
        return $false
    }
    $clean = $ServiceImagePath.Trim()
    if ($clean.StartsWith('"')) {
        $endIdx = $clean.IndexOf('"', 1)
        if ($endIdx -gt 1) {
            $clean = $clean.Substring(1, $endIdx - 1)
        }
    } else {
        $spaceIdx = $clean.IndexOf(' ')
        if ($spaceIdx -gt 0) {
            $clean = $clean.Substring(0, $spaceIdx)
        }
    }
    try {
        $normSvc = [System.IO.Path]::GetFullPath($clean).ToLowerInvariant()
        $normDir = [System.IO.Path]::GetFullPath($UserInstallDir).TrimEnd('\').ToLowerInvariant() + "\"
        $localApp = if ($env:LOCALAPPDATA) { [System.IO.Path]::GetFullPath($env:LOCALAPPDATA).TrimEnd('\').ToLowerInvariant() + "\" } else { $null }
        return $normSvc.StartsWith($normDir) -or ($null -ne $localApp -and $normSvc.StartsWith($localApp))
    } catch {
        return $false
    }
}

if ($Uninstall) {
    Write-Step "Uninstalling Relay Desktop from $InstallDir..."
    Stop-InstalledHost -ExpectedPath $TargetExe -Port $IpcPort

    $svc = Get-Service -Name "RelayDesktopService" -ErrorAction SilentlyContinue
    $svcImg = if ($null -ne $svc) { Get-RelayServiceImagePath } else { $null }
    $isLegacyLocalSvc = Test-LegacyServiceInInstallDir -ServiceImagePath $svcImg -UserInstallDir $InstallDir
    if ($null -ne $svc) {
        if (Test-IsAdministrator) {
            if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
                Write-Step "Uninstalling RelayDesktopService..."
                & $TargetExe --uninstall-service
                if ($LASTEXITCODE -ne 0) {
                    Write-WarnLine "Service uninstall helper exited with code $LASTEXITCODE; falling back to sc.exe..."
                    sc.exe stop RelayDesktopService | Out-Null
                    for ($i = 0; $i -lt 50; $i++) {
                        $curSvc = Get-Service -Name "RelayDesktopService" -ErrorAction SilentlyContinue
                        if ($null -eq $curSvc -or $curSvc.Status -eq "Stopped") { break }
                        Start-Sleep -Milliseconds 100
                    }
                    sc.exe delete RelayDesktopService | Out-Null
                }
            } else {
                Write-Step "Stopping and removing RelayDesktopService..."
                sc.exe stop RelayDesktopService | Out-Null
                for ($i = 0; $i -lt 50; $i++) {
                    $curSvc = Get-Service -Name "RelayDesktopService" -ErrorAction SilentlyContinue
                    if ($null -eq $curSvc -or $curSvc.Status -eq "Stopped") { break }
                    Start-Sleep -Milliseconds 100
                }
                sc.exe delete RelayDesktopService | Out-Null
                $progSvcDir = Join-Path $env:ProgramData "RelayDesktop\service"
                if (Test-Path -LiteralPath $progSvcDir) {
                    Remove-Item -LiteralPath $progSvcDir -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        } else {
            if ($isLegacyLocalSvc -and (Test-Path -LiteralPath $TargetExe -PathType Leaf)) {
                Write-WarnLine "RelayDesktopService requires administrator rights to uninstall. Run once in an elevated terminal: & `"$TargetExe`" --uninstall-service"
            } else {
                Write-WarnLine "RelayDesktopService requires administrator rights to uninstall. Run once in an elevated terminal: sc.exe stop RelayDesktopService; sc.exe delete RelayDesktopService; Remove-Item -Recurse -Force `"$env:ProgramData\RelayDesktop\service`" -ErrorAction SilentlyContinue"
            }
        }
    }

    if (-not $NoAutostart) {
        try {
            $existing = Get-ItemProperty -Path $RunRegPath -Name $RunValueName -ErrorAction SilentlyContinue
            if ($null -ne $existing) {
                Remove-ItemProperty -Path $RunRegPath -Name $RunValueName -ErrorAction Stop
                Write-Step "Removed HKCU Run autostart entry."
            }
        } catch {
            Write-WarnLine "Failed to remove HKCU Run entry: $($_.Exception.Message)"
        }
    }

    if (-not $NoShortcut) {
        foreach ($lnk in @($StartMenuShortcut, $DesktopShortcutPath)) {
            if (Test-Path -LiteralPath $lnk) {
                Remove-Item -LiteralPath $lnk -Force -ErrorAction SilentlyContinue
                Write-Step "Removed shortcut: $lnk"
            }
        }
    }

    if (Test-Path -LiteralPath $InstallDir) {
        try {
            Remove-Item -LiteralPath $InstallDir -Recurse -Force -ErrorAction Stop
            Write-Step "Removed directory: $InstallDir"
        } catch {
            if ($isLegacyLocalSvc) {
                Write-ErrLine "Could not remove $InstallDir because an older pre-v1.0 RelayDesktopService ($svcImg) is locking relay-host-app.exe. Run `& `"$TargetExe`" --uninstall-service` in an elevated terminal, then re-run uninstall."
            } else {
                Write-ErrLine "Could not remove $InstallDir because relay-host-app.exe is still locked (if an older elevated tray app is running, right-click it -> exit, then re-run)."
            }
            Exit-Script 3
        }
    }

    if ($PurgeData -and (Test-Path -LiteralPath $DataDir)) {
        Remove-Item -LiteralPath $DataDir -Recurse -Force -ErrorAction SilentlyContinue
        Write-Step "Removed host data directory: $DataDir"
    }

    if (Test-LegacyElevatedTask) {
        Write-WarnLine "Optional cleanup: legacy elevated scheduled task '$LegacyTaskName' still exists. Remove it once from an elevated terminal with: schtasks /Delete /TN $LegacyTaskName /F"
    }
    Write-Step "Uninstall complete."
    Exit-Script 0
} else {
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("relay-host-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    $stageExe = "$TargetExe.new.$PID"

    try {
        $candidateExe = Join-Path $tmpDir $ExeName
        if (-not [string]::IsNullOrWhiteSpace($Bin)) {
            if (-not (Test-Path -LiteralPath $Bin -PathType Leaf)) {
                Write-ErrLine "Specified binary not found: $Bin"
                Exit-Script 1
            }
            Write-Step "Using local binary: $Bin"
            Copy-Item -LiteralPath $Bin -Destination $candidateExe -Force
        } else {
            $githubApiBase = if ($env:RELAY_GITHUB_API_BASE) { $env:RELAY_GITHUB_API_BASE.TrimEnd("/") } else { "https://api.github.com" }
            $githubWebBase = if ($env:RELAY_GITHUB_WEB_BASE) { $env:RELAY_GITHUB_WEB_BASE.TrimEnd("/") } else { "https://github.com" }
            $githubToken = if ($env:GITHUB_TOKEN) { $env:GITHUB_TOKEN.Trim() } else { "" }

            if (-not [string]::IsNullOrEmpty($githubToken)) {
                if ($githubToken -match '[\r\n]') {
                    throw "GITHUB_TOKEN must not contain newline characters."
                }
                $apiUrl = if ($Version -eq "latest") {
                    "$githubApiBase/repos/$Repo/releases/latest"
                } else {
                    "$githubApiBase/repos/$Repo/releases/tags/$Version"
                }
                $apiHeaders = @{
                    "User-Agent"    = "relay-desktop-installer"
                    "Accept"        = "application/vnd.github+json"
                    "Authorization" = "Bearer $githubToken"
                }
                $assetHeaders = @{
                    "User-Agent"    = "relay-desktop-installer"
                    "Accept"        = "application/octet-stream"
                    "Authorization" = "Bearer $githubToken"
                }
                Write-Step "Querying authenticated GitHub Release ($Repo @ $Version)..."
                $release = Invoke-RestMethod -Uri $apiUrl -Headers $apiHeaders -UseBasicParsing -ErrorAction Stop
                $assets = @()
                if ($null -ne $release -and $null -ne $release.assets) {
                    $assets = @($release.assets)
                }
                $binAsset = $assets | Where-Object { $_.name -eq $AssetName } | Select-Object -First 1
                if ($null -eq $binAsset -or -not $binAsset.id) {
                    throw "Could not locate asset '$AssetName' in release $Repo@$Version."
                }
                $binAssetUrl = "$githubApiBase/repos/$Repo/releases/assets/$($binAsset.id)"
                Write-Step "Downloading $AssetName from authenticated GitHub Release asset #$($binAsset.id)..."
                Invoke-WebRequest -Uri $binAssetUrl -OutFile $candidateExe -Headers $assetHeaders -UseBasicParsing -ErrorAction Stop

                if (-not $NoVerifySha256) {
                    $sumsAsset = $assets | Where-Object { $_.name -eq $SumsName } | Select-Object -First 1
                    if ($null -eq $sumsAsset -or -not $sumsAsset.id) {
                        throw "$SumsName is not attached to release $Repo@$Version; refusing to install unverified binary (pass -NoVerifySha256 to explicitly opt out)."
                    }
                    $sumsPath = Join-Path $tmpDir $SumsName
                    $sumsAssetUrl = "$githubApiBase/repos/$Repo/releases/assets/$($sumsAsset.id)"
                    Write-Step "Downloading $SumsName from authenticated GitHub Release asset #$($sumsAsset.id)..."
                    Invoke-WebRequest -Uri $sumsAssetUrl -OutFile $sumsPath -Headers $assetHeaders -UseBasicParsing -ErrorAction Stop
                    Verify-Sha256File -FilePath $candidateExe -SumsPath $sumsPath -ExpectedName $AssetName
                }
            } else {
                $baseUrl = if ($Version -eq "latest") {
                    "$githubWebBase/$Repo/releases/latest/download"
                } else {
                    "$githubWebBase/$Repo/releases/download/$Version"
                }
                $headers = @{ "User-Agent" = "relay-desktop-installer" }
                $dlUrl = "$baseUrl/$AssetName"
                Write-Step "Downloading $dlUrl ..."
                Invoke-WebRequest -Uri $dlUrl -OutFile $candidateExe -Headers $headers -UseBasicParsing -ErrorAction Stop

                if (-not $NoVerifySha256) {
                    $sumsUrl = "$baseUrl/$SumsName"
                    $sumsPath = Join-Path $tmpDir $SumsName
                    try {
                        Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -Headers $headers -UseBasicParsing -ErrorAction Stop
                    } catch {
                        $statusCode = $null
                        if ($_.Exception.Response -and $_.Exception.Response.StatusCode) {
                            $statusCode = [int]$_.Exception.Response.StatusCode
                        }
                        if ($statusCode -eq 404) {
                            throw "$SumsName not found on release $Repo@$Version (HTTP 404); refusing to install unverified binary (pass -NoVerifySha256 to explicitly opt out)."
                        }
                        throw "Failed to download $SumsName from $sumsUrl (pass -NoVerifySha256 only to explicitly opt out): $($_.Exception.Message)"
                    }
                    Verify-Sha256File -FilePath $candidateExe -SumsPath $sumsPath -ExpectedName $AssetName
                }
            }
        }

        Test-PeBinary -Path $candidateExe -AllowSmall:$AllowSmallTestBinary

        if (-not (Test-Path -LiteralPath $InstallDir)) {
            New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        }

        $svc = Get-Service -Name "RelayDesktopService" -ErrorAction SilentlyContinue
        $svcImg = if ($null -ne $svc) { Get-RelayServiceImagePath } else { $null }
        $isLegacyLocalSvc = Test-LegacyServiceInInstallDir -ServiceImagePath $svcImg -UserInstallDir $InstallDir
        $isAdmin = Test-IsAdministrator
        if ($isLegacyLocalSvc -and $isAdmin) {
            Write-Step "Stopping legacy pre-v1.0 RelayDesktopService in $InstallDir so it can migrate to %ProgramData%..."
            sc.exe stop RelayDesktopService | Out-Null
            for ($i = 0; $i -lt 50; $i++) {
                $curSvc = Get-Service -Name "RelayDesktopService" -ErrorAction SilentlyContinue
                if ($null -eq $curSvc -or $curSvc.Status -eq "Stopped") { break }
                Start-Sleep -Milliseconds 100
            }
        }

        Stop-InstalledHost -ExpectedPath $TargetExe -Port $IpcPort

        Copy-Item -LiteralPath $candidateExe -Destination $stageExe -Force
        $replaced = $false
        $lastErr = $null
        for ($attempt = 0; $attempt -lt 10; $attempt++) {
            try {
                Move-Item -LiteralPath $stageExe -Destination $TargetExe -Force -ErrorAction Stop
                $replaced = $true
                break
            } catch {
                $lastErr = $_
                Start-Sleep -Milliseconds 300
            }
        }
        if (-not $replaced) {
            if (Test-Path -LiteralPath $stageExe) {
                Remove-Item -LiteralPath $stageExe -Force -ErrorAction SilentlyContinue
            }
            Write-ErrLine "Unable to replace $TargetExe ($($lastErr.Exception.Message))."
            if ($isLegacyLocalSvc) {
                Write-ErrLine "Upgrade hint: an older pre-v1.0 RelayDesktopService points to %LOCALAPPDATA% ($svcImg) and is locking $TargetExe."
                Write-ErrLine "Run once in an elevated terminal: & `"$TargetExe`" --install-service (or disable & re-enable 系统增强服务 in the app) to move the service to %ProgramData%\RelayDesktop\service\ so all future upgrades succeed with zero UAC."
            } else {
                Write-ErrLine "An existing instance (likely an older elevated version) is still open."
                Write-ErrLine "Please right-click the Relay Desktop tray icon -> Exit once, then re-run this installer (zero UAC from this version onward)."
            }
            Exit-Script 3
        }
        Write-Step "Installed to $TargetExe (per-user, zero UAC)."

        if ($null -ne $svc) {
            if ($isAdmin) {
                Write-Step "Updating RelayDesktopService binary in %ProgramData%\RelayDesktop\service\..."
                & $TargetExe --install-service
                if ($LASTEXITCODE -ne 0) {
                    Write-WarnLine "RelayDesktopService update exited with code $LASTEXITCODE; you can re-enable it from Settings -> 系统增强服务."
                }
            } elseif ($isLegacyLocalSvc) {
                Write-WarnLine "Upgrade hint: legacy pre-v1.0 RelayDesktopService still points to %LOCALAPPDATA% ($svcImg). Re-enable 系统增强服务 once in Settings (or run `& `"$TargetExe`" --install-service` elevated) to migrate it to %ProgramData%\RelayDesktop\service\."
            } else {
                $commonAppData = [Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)
                if ([string]::IsNullOrWhiteSpace($commonAppData)) {
                    $commonAppData = $env:ProgramData
                }
                if (-not [string]::IsNullOrWhiteSpace($commonAppData)) {
                    $svcExe = Join-Path $commonAppData "RelayDesktop\service\$ExeName"
                    if (Test-Path -LiteralPath $svcExe -PathType Leaf) {
                        $mismatch = $false
                        try {
                            $targetHash = (Get-FileHash -LiteralPath $TargetExe -Algorithm SHA256 -ErrorAction Stop).Hash
                            $svcHash = (Get-FileHash -LiteralPath $svcExe -Algorithm SHA256 -ErrorAction Stop).Hash
                            if ($targetHash -ne $svcHash) {
                                $mismatch = $true
                            }
                        } catch {
                            Write-WarnLine "Could not compare SHA-256 of RelayDesktopService binary ($svcExe): $($_.Exception.Message)"
                        }
                        if ($mismatch) {
                            Write-WarnLine "RelayDesktopService binary ($svcExe) differs from the newly installed $TargetExe (SHA-256 mismatch); the SYSTEM service is running a stale version."
                            $canPrompt = $false
                            try {
                                $canPrompt = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected
                            } catch {
                                $canPrompt = $false
                            }
                            $shouldUpdateHint = $true
                            if ($canPrompt) {
                                try {
                                    $reply = Read-Host "[relay-host] Elevate now via UAC to update RelayDesktopService? [y/N]"
                                    if ($reply -match '^(?i)y(es)?$') {
                                        $shouldUpdateHint = $false
                                        try {
                                            $elevProc = Start-Process -FilePath $TargetExe -ArgumentList @("--install-service") -Verb RunAs -Wait -PassThru -ErrorAction Stop
                                            if ($elevProc.ExitCode -eq 0) {
                                                Write-Step "RelayDesktopService updated successfully."
                                            } else {
                                                Write-WarnLine "Elevated service update exited with code $($elevProc.ExitCode). Run `& `"$TargetExe`" --install-service` in an elevated terminal to update RelayDesktopService."
                                            }
                                        } catch {
                                            Write-WarnLine "Elevation declined or failed ($($_.Exception.Message)). Run `& `"$TargetExe`" --install-service` in an elevated terminal to update RelayDesktopService."
                                        }
                                    }
                                } catch {
                                    $shouldUpdateHint = $true
                                }
                            }
                            if ($shouldUpdateHint) {
                                Write-WarnLine "Run `& `"$TargetExe`" --install-service` in an elevated terminal (or re-enable 系统增强服务 in Settings) to update RelayDesktopService."
                            }
                        }
                    } else {
                        Write-WarnLine "RelayDesktopService is registered, but expected service binary was not found at $svcExe. Run `& `"$TargetExe`" --install-service` in an elevated terminal to repair it."
                    }
                }
            }
        }

        if (-not $NoAutostart) {
            if (-not (Test-Path -LiteralPath $RunRegPath)) {
                New-Item -Path $RunRegPath -Force | Out-Null
            }
            $runCmd = "`"$TargetExe`" --minimized"
            Set-ItemProperty -Path $RunRegPath -Name $RunValueName -Value $runCmd -Type String -Force
            Write-Step "Enabled per-user logon autostart (HKCU Run, no UAC prompt)."
        }

        if (-not $NoShortcut) {
            try {
                New-ShortcutFile -ShortcutPath $StartMenuShortcut -TargetPath $TargetExe -WorkingDir $InstallDir
                Write-Step "Created Start Menu shortcut: $StartMenuShortcut"
                if ($DesktopShortcut) {
                    New-ShortcutFile -ShortcutPath $DesktopShortcutPath -TargetPath $TargetExe -WorkingDir $InstallDir
                    Write-Step "Created Desktop shortcut: $DesktopShortcutPath"
                }
            } catch {
                Write-WarnLine "Could not create shortcut: $($_.Exception.Message)"
            }
        }

        if (Test-LegacyElevatedTask) {
            Write-WarnLine "Detected legacy elevated logon task '$LegacyTaskName'. Relay Desktop now runs without UAC; to remove the old task once, run in an elevated terminal: schtasks /Delete /TN $LegacyTaskName /F"
        }

        if (-not $NoLaunch) {
            $launchArgs = New-Object System.Collections.Generic.List[string]
            if ($Minimized) {
                $launchArgs.Add("--minimized") | Out-Null
            }
            if ($IpcPort -ne 19850) {
                $launchArgs.Add("--ipc-listen") | Out-Null
                $launchArgs.Add("127.0.0.1:$IpcPort") | Out-Null
            }
            if ($launchArgs.Count -gt 0) {
                Start-Process -FilePath $TargetExe -ArgumentList $launchArgs.ToArray() -WorkingDirectory $InstallDir | Out-Null
            } else {
                Start-Process -FilePath $TargetExe -WorkingDirectory $InstallDir | Out-Null
            }
            $healthy = $false
            for ($i = 0; $i -lt 32; $i++) {
                Start-Sleep -Milliseconds 250
                if (Test-HostHealth -Port $IpcPort) {
                    $healthy = $true
                    break
                }
            }
            if ($healthy) {
                Write-Step "Relay Desktop is running and healthy on http://127.0.0.1:$IpcPort ."
            } else {
                Write-WarnLine "Launched $TargetExe, waiting for IPC port $IpcPort timed out."
            }
        }

        Write-Step "Done."
        Exit-Script 0
    } catch {
        if ($_.Exception.Message -like "install-host-windows exited with code *") {
            throw
        }
        Write-ErrLine $_.Exception.Message
        Exit-Script 1
    } finally {
        if (Test-Path -LiteralPath $stageExe) {
            Remove-Item -LiteralPath $stageExe -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path -LiteralPath $tmpDir) {
            Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
