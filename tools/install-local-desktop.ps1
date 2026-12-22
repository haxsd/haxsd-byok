[CmdletBinding()]
param(
    [string]$InstallDir = '',
    [switch]$SkipBuild,
    [switch]$Bundle,
    [switch]$NoRestart,
    [switch]$VerifyOnly,
    [switch]$RequireRepoVersion,
    [int]$RestartDelaySeconds = 0,
    [int]$KeepBackups = 1
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DesktopDir = Join-Path $RepoRoot 'apps\desktop'
$TauriConfigPath = Join-Path $DesktopDir 'src-tauri\tauri.conf.json'
$TauriCliPath = Join-Path $DesktopDir 'node_modules\@tauri-apps\cli\tauri.js'
$SrcExe = Join-Path $RepoRoot 'target\release\haxsd-byok-desktop.exe'
$ExeName = 'haxsd-byok-desktop.exe'

function Normalize-Version {
    param([string]$Version)
    if ([string]::IsNullOrWhiteSpace($Version)) {
        return ''
    }
    $match = [regex]::Match($Version.Trim(), '^(\d+)\.(\d+)\.(\d+)')
    if ($match.Success) {
        return ('{0}.{1}.{2}' -f $match.Groups[1].Value, $match.Groups[2].Value, $match.Groups[3].Value)
    }
    return $Version.Trim()
}

function Get-ExeFileVersion {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return ''
    }
    $info = (Get-Item -LiteralPath $Path).VersionInfo
    if ($null -eq $info) {
        return ''
    }
    $raw = $info.FileVersion
    if ([string]::IsNullOrWhiteSpace($raw)) {
        $raw = $info.ProductVersion
    }
    return (Normalize-Version ([string]$raw))
}

function Get-FileSha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToUpperInvariant()
}

function Get-DesktopProcesses {
    $procs = @(Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -ErrorAction SilentlyContinue)
    $main = @()
    $helpers = @()
    foreach ($proc in $procs) {
        $cmd = [string]$proc.CommandLine
        if ($cmd -match '--cleanup-after-exit') {
            $helpers += $proc
        } else {
            $main += $proc
        }
    }
    return [PSCustomObject]@{
        Main    = $main
        Helpers = $helpers
    }
}

function Resolve-InstallDir {
    param(
        [string]$Requested,
        $DesktopProcesses = $null
    )
    if (-not [string]::IsNullOrWhiteSpace($Requested)) {
        $resolved = Resolve-Path -LiteralPath $Requested -ErrorAction Stop
        return $resolved.Path.TrimEnd('\')
    }
    $envDir = [Environment]::GetEnvironmentVariable('HAXSD_BYOK_INSTALL_DIR')
    if (-not [string]::IsNullOrWhiteSpace($envDir)) {
        $resolved = Resolve-Path -LiteralPath $envDir -ErrorAction Stop
        return $resolved.Path.TrimEnd('\')
    }
    if ($null -eq $DesktopProcesses) {
        $DesktopProcesses = Get-DesktopProcesses
    }
    foreach ($proc in $DesktopProcesses.Main) {
        $exePath = [string]$proc.ExecutablePath
        if (-not [string]::IsNullOrWhiteSpace($exePath) -and (Test-Path -LiteralPath $exePath -PathType Leaf)) {
            return (Split-Path -Parent $exePath).TrimEnd('\')
        }
    }
    $registryPaths = @(
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    foreach ($regPath in $registryPaths) {
        $entries = @(Get-ItemProperty -Path $regPath -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -eq 'haxsd byok' })
        foreach ($entry in $entries) {
            $location = [string]$entry.InstallLocation
            if (-not [string]::IsNullOrWhiteSpace($location)) {
                $clean = $location.Trim().Trim('"').Trim()
                if (-not [string]::IsNullOrWhiteSpace($clean) -and (Test-Path -LiteralPath $clean -PathType Container)) {
                    $resolved = Resolve-Path -LiteralPath $clean -ErrorAction Stop
                    return $resolved.Path.TrimEnd('\')
                }
            }
        }
    }
    throw "Unable to locate 'haxsd byok' install directory. Pass -InstallDir <path> or set HAXSD_BYOK_INSTALL_DIR."
}

function Invoke-LoopbackGet {
    param(
        [string]$Url,
        [int]$TimeoutMs = 1500
    )
    $request = $null
    $response = $null
    try {
        $request = [System.Net.HttpWebRequest]::Create($Url)
        $request.Method = 'GET'
        $request.Proxy = $null
        $request.Timeout = $TimeoutMs
        $request.ReadWriteTimeout = $TimeoutMs
        $request.AllowAutoRedirect = $false
        $response = [System.Net.HttpWebResponse]$request.GetResponse()
        $statusCode = [int]$response.StatusCode
        $body = ''
        $stream = $response.GetResponseStream()
        if ($null -ne $stream) {
            $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
            try {
                $body = $reader.ReadToEnd()
            } finally {
                $reader.Dispose()
            }
        }
        return [PSCustomObject]@{
            StatusCode = $statusCode
            Body       = $body
        }
    } catch [System.Net.WebException] {
        if ($null -ne $_.Exception.Response) {
            try {
                $errResp = [System.Net.HttpWebResponse]$_.Exception.Response
                return [PSCustomObject]@{
                    StatusCode = [int]$errResp.StatusCode
                    Body       = ''
                }
            } catch {
                return $null
            }
        }
        return $null
    } catch {
        return $null
    } finally {
        if ($null -ne $response) {
            try { $response.Close() } catch {}
        }
    }
}

function Invoke-LiveHealthProbe {
    param(
        [string]$ExpectedExePath,
        [string]$ExpectedSha256 = '',
        [int]$TimeoutSeconds = 15
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    $lastReason = 'No matching running desktop process found.'

    while ($true) {
        $desktopProcs = Get-DesktopProcesses
        if ($desktopProcs.Main.Count -eq 0) {
            $lastReason = 'No running haxsd-byok-desktop main process found (cleanup helper excluded).'
        } else {
            foreach ($proc in $desktopProcs.Main) {
                $procPid = [int]$proc.ProcessId
                $procPath = [string]$proc.ExecutablePath
                if ([string]::IsNullOrWhiteSpace($procPath) -or -not (Test-Path -LiteralPath $procPath -PathType Leaf)) {
                    $lastReason = ("Main PID {0} executable path is unavailable." -f $procPid)
                    continue
                }
                if (-not [string]::Equals($procPath, $ExpectedExePath, [System.StringComparison]::OrdinalIgnoreCase)) {
                    $lastReason = ("Running main PID {0} path mismatch: running={1}, expected={2}." -f $procPid, $procPath, $ExpectedExePath)
                    continue
                }
                if (-not [string]::IsNullOrWhiteSpace($ExpectedSha256)) {
                    try {
                        $runningSha = Get-FileSha256 -Path $procPath
                    } catch {
                        $lastReason = ("Failed to hash running main PID {0}: {1}" -f $procPid, $_.Exception.Message)
                        continue
                    }
                    if ($runningSha -ne $ExpectedSha256.ToUpperInvariant()) {
                        $lastReason = ("Running main PID {0} SHA-256 mismatch: running={1}, expected={2}." -f $procPid, $runningSha, $ExpectedSha256.ToUpperInvariant())
                        continue
                    }
                }

                $connections = @(Get-NetTCPConnection -State Listen -OwningProcess $procPid -ErrorAction SilentlyContinue)
                $ports = @()
                foreach ($conn in $connections) {
                    $addr = [string]$conn.LocalAddress
                    if (@('127.0.0.1', '::1', '0.0.0.0', '::') -contains $addr) {
                        $portNum = [int]$conn.LocalPort
                        if ($ports -notcontains $portNum) {
                            $ports += $portNum
                        }
                    }
                }
                if ($ports.Count -eq 0) {
                    $lastReason = ("Main PID {0} has no listening loopback ports yet." -f $procPid)
                    continue
                }

                foreach ($port in $ports) {
                    $health = Invoke-LoopbackGet -Url ("http://127.0.0.1:{0}/__byok-api__/healthz" -f $port) -TimeoutMs 600
                    if ($null -eq $health -or $health.StatusCode -lt 200 -or $health.StatusCode -ge 300) {
                        continue
                    }
                    $index = Invoke-LoopbackGet -Url ("http://127.0.0.1:{0}/__byok-api__/" -f $port) -TimeoutMs 1000
                    if ($null -eq $index) {
                        $lastReason = ("Port {0} healthz={1} but index request failed." -f $port, $health.StatusCode)
                        continue
                    }
                    if ($index.Body -match '(?i)frontend development server is unavailable') {
                        $lastReason = ("Port {0} returned 'frontend development server is unavailable' (missing embedded frontend / custom-protocol)." -f $port)
                        continue
                    }
                    $isHtml = ($index.Body -match '(?i)<!doctype\s+html|<html')
                    if ($index.StatusCode -eq 200 -and $isHtml) {
                        return [PSCustomObject]@{
                            Ok            = $true
                            ProcessId     = $procPid
                            ExecutablePath = $procPath
                            Sha256        = if ($ExpectedSha256) { $ExpectedSha256.ToUpperInvariant() } else { Get-FileSha256 -Path $procPath }
                            Port          = $port
                            HealthzStatus = $health.StatusCode
                            IndexStatus   = $index.StatusCode
                            HtmlLength    = $index.Body.Length
                        }
                    }
                    $lastReason = ("Port {0} healthz={1} returned index status={2} html={3}." -f $port, $health.StatusCode, $index.StatusCode, $isHtml)
                }
            }
        }

        if ((Get-Date) -ge $deadline) {
            break
        }
        Start-Sleep -Milliseconds 400
    }

    return [PSCustomObject]@{
        Ok     = $false
        Reason = $lastReason
    }
}

function Invoke-DesktopBuild {
    param([switch]$CreateBundle)
    if (-not (Test-Path -LiteralPath $TauriCliPath -PathType Leaf)) {
        throw "Tauri CLI not found at $TauriCliPath. Run 'npm --prefix apps/desktop ci' first."
    }
    Push-Location -LiteralPath $DesktopDir
    try {
        if ($CreateBundle) {
            # Pass arguments through base64-encoded JS so PowerShell 5.1 never strips double quotes in --config JSON.
            $js = "const {spawnSync}=require('node:child_process');const args=['node_modules/@tauri-apps/cli/tauri.js','build','--bundles','nsis'];const key=process.env.TAURI_SIGNING_PRIVATE_KEY||'';if(!key.trim()){args.push('--config','{`"bundle`":{`"createUpdaterArtifacts`":false}}');}const r=spawnSync(process.execPath,args,{stdio:'inherit'});process.exit(r.status??1);"
            $encoded = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($js))
            & node -e "eval(Buffer.from(process.argv[1],'base64').toString('utf8'))" $encoded
        } else {
            & node 'node_modules\@tauri-apps\cli\tauri.js' build --no-bundle
        }
        if ($LASTEXITCODE -ne 0) {
            throw "Desktop build failed with exit code $LASTEXITCODE."
        }
    } finally {
        Pop-Location
    }
}

function Stop-DesktopMainAndWait {
    param(
        [int]$GracefulSeconds = 5,
        [int]$MaxTotalSeconds = 15
    )
    $desktopProcs = Get-DesktopProcesses
    $mainPids = @($desktopProcs.Main | ForEach-Object { [int]$_.ProcessId })
    if ($mainPids.Count -eq 0 -and $desktopProcs.Helpers.Count -eq 0) {
        return
    }

    foreach ($procId in $mainPids) {
        try {
            Stop-Process -Id $procId -ErrorAction SilentlyContinue
        } catch {}
    }

    $graceDeadline = (Get-Date).AddSeconds($GracefulSeconds)
    while ((Get-Date) -lt $graceDeadline) {
        $cur = Get-DesktopProcesses
        if ($cur.Main.Count -eq 0 -and $cur.Helpers.Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 300
    }

    $cur = Get-DesktopProcesses
    foreach ($proc in $cur.Main) {
        try {
            Stop-Process -Id ([int]$proc.ProcessId) -Force -ErrorAction SilentlyContinue
        } catch {}
    }

    $remaining = [Math]::Max(1, $MaxTotalSeconds - $GracefulSeconds)
    $hardDeadline = (Get-Date).AddSeconds($remaining)
    while ((Get-Date) -lt $hardDeadline) {
        $cur = Get-DesktopProcesses
        if ($cur.Main.Count -eq 0 -and $cur.Helpers.Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 300
    }

    $leftover = Get-DesktopProcesses
    if ($leftover.Main.Count -gt 0 -or $leftover.Helpers.Count -gt 0) {
        throw ("Timed out waiting for desktop processes to exit (main={0}, helpers={1})." -f $leftover.Main.Count, $leftover.Helpers.Count)
    }
}

function Start-DelayedRestart {
    param(
        [string]$ExePath,
        [int]$DelaySeconds
    )
    $escapedExe = $ExePath.Replace("'", "''")
    $innerScript = @"
Start-Sleep -Seconds $DelaySeconds
`$procs = @(Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -ErrorAction SilentlyContinue)
`$main = @(`$procs | Where-Object { ([string]`$_.CommandLine) -notmatch '--cleanup-after-exit' })
foreach (`$p in `$main) { try { Stop-Process -Id ([int]`$p.ProcessId) -ErrorAction SilentlyContinue } catch {} }
`$deadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt `$deadline) {
    `$cur = @(Get-CimInstance Win32_Process -Filter "Name='$ExeName'" -ErrorAction SilentlyContinue)
    if (`$cur.Count -eq 0) { break }
    Start-Sleep -Milliseconds 300
}
Start-Process -FilePath '$escapedExe'
"@
    $encoded = [Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($innerScript))
    Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', $encoded) | Out-Null
}

if (-not (Test-Path -LiteralPath $TauriConfigPath -PathType Leaf)) {
    throw "Tauri config not found: $TauriConfigPath"
}
$expectedVersion = Normalize-Version ([string]((Get-Content -LiteralPath $TauriConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json).version))
if ([string]::IsNullOrWhiteSpace($expectedVersion)) {
    throw "Failed to parse version from $TauriConfigPath"
}

if ($VerifyOnly) {
    $desktopProcs = Get-DesktopProcesses
    $resolvedInstallDir = Resolve-InstallDir -Requested $InstallDir -DesktopProcesses $desktopProcs
    $dstExe = Join-Path $resolvedInstallDir $ExeName
    if (-not (Test-Path -LiteralPath $dstExe -PathType Leaf)) {
        Write-Error "Installed executable not found: $dstExe"
        exit 1
    }
    $installedVersion = Get-ExeFileVersion -Path $dstExe
    $installedSha = Get-FileSha256 -Path $dstExe
    Write-Host ("InstallDir={0}" -f $resolvedInstallDir)
    Write-Host ("InstalledExe={0}" -f $dstExe)
    Write-Host ("InstalledVersion={0} | RepoVersion={1} | InstalledSha256={2}" -f $installedVersion, $expectedVersion, $installedSha)

    if ($installedVersion -ne $expectedVersion) {
        if ($RequireRepoVersion) {
            Write-Error ("Version drift detected: installed={0}, repo={1} (from tauri.conf.json)." -f $installedVersion, $expectedVersion)
            exit 1
        }
        Write-Host ("[WARN] Version drift: installed={0} repo={1}" -f $installedVersion, $expectedVersion)
    }

    $probe = Invoke-LiveHealthProbe -ExpectedExePath $dstExe -ExpectedSha256 $installedSha -TimeoutSeconds 5
    if (-not $probe.Ok) {
        Write-Error ("Live health probe failed: {0}" -f $probe.Reason)
        exit 1
    }
    Write-Host ("RunningMainPID={0} | Port={1} | healthz={2} | index={3} | htmlBytes={4}" -f $probe.ProcessId, $probe.Port, $probe.HealthzStatus, $probe.IndexStatus, $probe.HtmlLength)
    exit 0
}

$desktopProcs = Get-DesktopProcesses
$resolvedInstallDir = Resolve-InstallDir -Requested $InstallDir -DesktopProcesses $desktopProcs
$dstExe = Join-Path $resolvedInstallDir $ExeName
Write-Host ("InstallDir={0} | RepoVersion={1}" -f $resolvedInstallDir, $expectedVersion)

if (-not $SkipBuild) {
    Write-Host ("Building desktop binary (Bundle={0})..." -f [bool]$Bundle)
    Invoke-DesktopBuild -CreateBundle:$Bundle
}

if (-not (Test-Path -LiteralPath $SrcExe -PathType Leaf)) {
    throw "Built executable not found: $SrcExe"
}
$srcInfo = Get-Item -LiteralPath $SrcExe
if ($srcInfo.Length -lt 1MB) {
    throw ("Built executable looks too small ({0} bytes): {1}" -f $srcInfo.Length, $SrcExe)
}
$srcVersion = Get-ExeFileVersion -Path $SrcExe
if ($srcVersion -ne $expectedVersion) {
    throw ("Built executable version mismatch: built={0}, expected={1} ({2})." -f $srcVersion, $expectedVersion, $SrcExe)
}
$srcSha = Get-FileSha256 -Path $SrcExe
Write-Host ("SourceBinary={0} | Version={1} | Size={2} | Sha256={3}" -f $SrcExe, $srcVersion, $srcInfo.Length, $srcSha)

$backupPath = $null
try {
    if (Test-Path -LiteralPath $dstExe -PathType Leaf) {
        $oldVersion = Get-ExeFileVersion -Path $dstExe
        if ([string]::IsNullOrWhiteSpace($oldVersion)) {
            $oldVersion = 'unknown'
        }
        $stamp = Get-Date -Format 'yyyyMMddHHmmss'
        $backupPath = Join-Path $resolvedInstallDir ("haxsd-byok-desktop.bak-{0}-{1}.exe" -f $oldVersion, $stamp)
        Move-Item -LiteralPath $dstExe -Destination $backupPath -Force
    }
    Copy-Item -LiteralPath $SrcExe -Destination $dstExe -Force
    $dstSha = Get-FileSha256 -Path $dstExe
    $dstVersion = Get-ExeFileVersion -Path $dstExe
    if ($dstSha -ne $srcSha -or $dstVersion -ne $expectedVersion) {
        throw ("Installed verification failed: version={0} (expected {1}), sha256={2} (expected {3})." -f $dstVersion, $expectedVersion, $dstSha, $srcSha)
    }
    Write-Host ("InstalledExe={0} | Version={1} | Sha256={2}" -f $dstExe, $dstVersion, $dstSha)
    if ($backupPath) {
        Write-Host ("Backup={0}" -f $backupPath)
    }
} catch {
    Write-Host ("[ERROR] Install step failed: {0}. Attempting rollback..." -f $_.Exception.Message)
    if ($backupPath -and (Test-Path -LiteralPath $backupPath -PathType Leaf)) {
        try {
            if (Test-Path -LiteralPath $dstExe -PathType Leaf) {
                Remove-Item -LiteralPath $dstExe -Force -ErrorAction SilentlyContinue
            }
            Move-Item -LiteralPath $backupPath -Destination $dstExe -Force
            Write-Host ("[ROLLBACK] Restored previous binary from {0}" -f $backupPath)
        } catch {
            Write-Host ("[ROLLBACK FAILED] {0}" -f $_.Exception.Message)
        }
    }
    throw
}

if ($NoRestart) {
    Write-Host "-NoRestart specified; skipped process restart and live health probe."
    exit 0
}

if ($RestartDelaySeconds -gt 0) {
    Start-DelayedRestart -ExePath $dstExe -DelaySeconds $RestartDelaySeconds
    Write-Host ("Scheduled delayed restart in {0}s. Run with -VerifyOnly after restart to verify live health." -f $RestartDelaySeconds)
    exit 0
}

Write-Host "Stopping running desktop main process and waiting for cleanup helper..."
Stop-DesktopMainAndWait
Start-Process -FilePath $dstExe | Out-Null
Write-Host "Started new desktop binary; waiting for live health probe..."
$probe = Invoke-LiveHealthProbe -ExpectedExePath $dstExe -ExpectedSha256 $dstSha -TimeoutSeconds 25
if (-not $probe.Ok) {
    throw ("Live health probe failed after restart: {0}" -f $probe.Reason)
}
Write-Host ("Restart verified: PID={0} | Port={1} | healthz={2} | index={3} | htmlBytes={4}" -f $probe.ProcessId, $probe.Port, $probe.HealthzStatus, $probe.IndexStatus, $probe.HtmlLength)

if ($KeepBackups -lt 0) {
    $KeepBackups = 0
}
$backups = @(Get-ChildItem -LiteralPath $resolvedInstallDir -Filter 'haxsd-byok-desktop.bak-*.exe' -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending)
if ($backups.Count -gt $KeepBackups) {
    $toRemove = @($backups | Select-Object -Skip $KeepBackups)
    foreach ($item in $toRemove) {
        Remove-Item -LiteralPath $item.FullName -Force -ErrorAction SilentlyContinue
    }
}
exit 0
