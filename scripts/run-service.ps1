$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Refresh PATH so winget-installed tools (yt-dlp, deno, ffmpeg) are always available
$machinePath = [System.Environment]::GetEnvironmentVariable('Path', 'Machine')
$userPath = [System.Environment]::GetEnvironmentVariable('Path', 'User')
$env:Path = "$machinePath;$userPath"

$logFile = Join-Path $root 'netjuke-bridge.log'
$oldLogFile = Join-Path $root 'netjuke-bridge.old.log'
if ((Test-Path $logFile) -and ((Get-Item $logFile).Length -gt 5MB)) {
    Move-Item -Path $logFile -Destination $oldLogFile -Force
}

$exe = Join-Path $root 'rust\target\release\netjuke-bridge.exe'
if (-not (Test-Path $exe)) {
    Add-Content -Path $logFile -Value "[$(Get-Date -Format 's')] ERROR: binary not found: $exe"
    exit 1
}

Add-Content -Path $logFile -Encoding UTF8 -Value "[$(Get-Date -Format 's')] Starting Netjuke-Bridge..."
& cmd.exe /c "`"$exe`" >> `"$logFile`" 2>&1"
exit $LASTEXITCODE
