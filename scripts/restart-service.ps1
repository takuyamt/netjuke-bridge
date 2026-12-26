param(
    [switch]$Build,
    [int]$Port = 49200,
    [string]$TaskName = "NetjukeBridge"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host "[restart] Requesting graceful shutdown via loopback API..."
try {
    $null = Invoke-RestMethod -Method Post -Uri "http://127.0.0.1:$Port/api/shutdown" -Headers @{ 'X-Requested-With' = 'local' } -TimeoutSec 3
} catch {
    Write-Host "[restart] Shutdown API not reachable (already stopped or legacy binary)."
}

# Wait up to 5 seconds for netjuke-bridge.exe to exit cleanly
for ($i = 0; $i -lt 25; $i++) {
    $proc = Get-Process -Name 'netjuke-bridge' -ErrorAction SilentlyContinue
    if (-not $proc) { break }
    Start-Sleep -Milliseconds 200
}

# Wait up to 3 seconds for the scheduled task wrapper to exit naturally
$task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($task -and $task.State -eq 'Running') {
    for ($i = 0; $i -lt 15; $i++) {
        Start-Sleep -Milliseconds 200
        $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        if (-not $task -or $task.State -ne 'Running') { break }
    }
}

# Stop scheduled task wrapper if still running
if ($task -and $task.State -eq 'Running') {
    Write-Host "[restart] Stopping scheduled task '$TaskName'..."
    try {
        Stop-ScheduledTask -TaskName $TaskName
        Start-Sleep -Milliseconds 500
    } catch {
        Write-Warning "Failed to stop scheduled task '$TaskName': $($_.Exception.Message)"
    }
}

# Check if a process is still stuck (e.g. legacy Session 0 binary without /api/shutdown)
$remaining = Get-Process -Name 'netjuke-bridge' -ErrorAction SilentlyContinue
if ($remaining) {
    $pids = ($remaining | Select-Object -ExpandProperty Id) -join ', '
    Write-Error "netjuke-bridge.exe (PID: $pids) is still running (likely legacy Session 0 process). Run 'Stop-Process -Id $pids -Force' once in Administrator PowerShell, then retry."
    exit 1
}

if ($Build) {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if ((Test-Path $cargoBin) -and (-not ($env:Path -split ';' | Where-Object { $_ -eq $cargoBin }))) {
        $env:Path = "$cargoBin;$env:Path"
    }
    Write-Host "[restart] Building release binary..."
    $cargoToml = Join-Path $root 'rust\Cargo.toml'
    & cargo build --release --manifest-path $cargoToml
    if ($LASTEXITCODE -ne 0) {
        Write-Error "cargo build --release failed (exit code $LASTEXITCODE)"
        exit $LASTEXITCODE
    }
}

Write-Host "[restart] Starting scheduled task '$TaskName'..."
Start-ScheduledTask -TaskName $TaskName
Write-Host "[restart] Done."
