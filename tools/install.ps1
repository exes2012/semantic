<#
.SYNOPSIS
  Builds and installs the unified Rust semantic.exe hub and C# Semantic.Daemon to %LOCALAPPDATA%\semantic\bin.

.DESCRIPTION
  Installed layout:
    %LOCALAPPDATA%\semantic\bin\semantic.exe
    %LOCALAPPDATA%\semantic\bin\daemon\Semantic.Daemon.exe
    %LOCALAPPDATA%\semantic\bin\daemon\Semantic.Daemon.dll
  Running installed daemons lock their files, so they are stopped first; semantic respawns them
  on the next .NET semantic call. A running semantic.exe (an open Claude Code / Antigravity MCP
  session) also locks its binary, in which case the script stops and names the PIDs instead of
  leaving a half-written install.

.PARAMETER NoPath
  Do not add %LOCALAPPDATA%\semantic\bin to the user PATH.

.PARAMETER Configuration
  Build configuration for the C# Roslyn daemon (default: Release).

.EXAMPLE
  powershell -File tools/install.ps1
#>
[CmdletBinding()]
param(
    [switch]$NoPath,
    [string]$Configuration = 'Release'
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$repo = Split-Path -Parent $PSScriptRoot
$root = Join-Path $env:LOCALAPPDATA 'semantic\bin'
$daemonDir = Join-Path $root 'daemon'

function Get-InstalledProcesses {
    Get-CimInstance Win32_Process -Filter "Name='dotnet.exe' OR Name='Semantic.Daemon.exe' OR Name='semantic.exe'" |
        Where-Object {
            ($_.CommandLine -and $_.CommandLine -like "*$root*") -or
            ($_.ExecutablePath -and $_.ExecutablePath -like "$root*")
        }
}

function Get-ProcessTreeDescendants {
    param(
        [int]$RootPid,
        $RootCreationDate,
        [hashtable]$ByParent
    )
    $result = @()
    $visited = New-Object 'System.Collections.Generic.HashSet[int]'
    [void]$visited.Add($RootPid)
    $queue = New-Object 'System.Collections.Generic.Queue[object]'
    $queue.Enqueue(@{ Pid = $RootPid; Created = $RootCreationDate })
    while ($queue.Count -gt 0) {
        $current = $queue.Dequeue()
        $children = $ByParent[[int]$current.Pid]
        if (-not $children) { continue }
        foreach ($child in $children) {
            $childPid = [int]$child.ProcessId
            if ($childPid -eq $PID -or $visited.Contains($childPid)) { continue }
            if ($current.Created -and $child.CreationDate -and ($child.CreationDate -lt $current.Created)) {
                continue
            }
            [void]$visited.Add($childPid)
            $result += $child
            $queue.Enqueue(@{ Pid = $childPid; Created = $child.CreationDate })
        }
    }
    return $result
}

function Stop-InstalledDaemons {
    $daemons = @(Get-InstalledProcesses | Where-Object {
        $_.Name -eq 'Semantic.Daemon.exe' -or
        ($_.CommandLine -and $_.CommandLine -like '*Semantic.Daemon*') -or
        ($_.Name -eq 'semantic.exe' -and $_.CommandLine -and $_.CommandLine -like '*--rust-daemon*')
    })
    if ($daemons.Count -eq 0) {
        return
    }

    $allProcs = @(Get-CimInstance Win32_Process)
    $byParent = @{}
    foreach ($proc in $allProcs) {
        $ppid = [int]$proc.ParentProcessId
        if (-not $byParent.ContainsKey($ppid)) {
            $byParent[$ppid] = New-Object 'System.Collections.ArrayList'
        }
        [void]$byParent[$ppid].Add($proc)
    }

    foreach ($daemon in $daemons) {
        $daemonPid = [int]$daemon.ProcessId
        $descendants = @(Get-ProcessTreeDescendants -RootPid $daemonPid -RootCreationDate $daemon.CreationDate -ByParent $byParent)
        if ($descendants.Count -gt 0) {
            $childSummary = ($descendants | ForEach-Object { "$($_.Name) ($($_.ProcessId))" }) -join ', '
            Write-Host "Stopping installed daemon $($daemon.Name) (pid $daemonPid) with child process tree: $childSummary"
        } else {
            Write-Host "Stopping installed daemon $($daemon.Name) (pid $daemonPid)"
        }

        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            & taskkill.exe /T /F /PID $daemonPid 2>&1 | Out-Null
        }
        finally {
            $ErrorActionPreference = $prevEap
        }

        for ($i = $descendants.Count - 1; $i -ge 0; $i--) {
            $childPid = [int]$descendants[$i].ProcessId
            if (Get-Process -Id $childPid -ErrorAction SilentlyContinue) {
                Stop-Process -Id $childPid -Force -ErrorAction SilentlyContinue
                Write-Host "  Stopped lingering child $($descendants[$i].Name) (pid $childPid)"
            }
        }
        if (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue) {
            Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue
        }
    }

    Start-Sleep -Milliseconds 500
}

Stop-InstalledDaemons

$hubs = @(Get-InstalledProcesses | Where-Object {
    $_.Name -eq 'semantic.exe' -and (-not $_.CommandLine -or $_.CommandLine -notlike '*--rust-daemon*')
})
$hubRunning = $hubs.Count -gt 0
if ($hubRunning) {
    $pids = ($hubs | ForEach-Object { $_.ProcessId }) -join ', '
    Write-Host "Note: semantic.exe is currently running (pid $pids); will hot-swap binary via rename (restart IDE/MCP sessions to pick up the new binary)."
}

$rustManifest = Join-Path $repo 'rust\Cargo.toml'
if (-not (Test-Path $rustManifest)) {
    throw "Rust workspace manifest not found: $rustManifest"
}

$staging = Join-Path ([System.IO.Path]::GetTempPath()) ("semantic-publish-" + [guid]::NewGuid().ToString('N'))
try {
    Write-Host "Building Rust hub (release) from $rustManifest"
    & cargo build --release --manifest-path $rustManifest --bin semantic
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed with exit code $LASTEXITCODE" }

    $rustExe = Join-Path $repo 'rust\target\release\semantic.exe'
    if (-not (Test-Path $rustExe)) { throw "Expected Rust binary missing: $rustExe" }

    Write-Host "Publishing C# Semantic.Daemon ($Configuration) to staging $staging"
    $stagingDaemon = Join-Path $staging 'daemon'
    & dotnet publish (Join-Path $repo 'src\Semantic.Daemon\Semantic.Daemon.csproj') -c $Configuration -o $stagingDaemon --nologo -v q
    if ($LASTEXITCODE -ne 0) { throw "dotnet publish (daemon) failed with exit code $LASTEXITCODE" }

    New-Item -ItemType Directory -Force $root | Out-Null

    # Stop any daemons that respawned during build, wait for OS handle release, then swap atomically.
    Stop-InstalledDaemons
    if (Test-Path $daemonDir) { Remove-Item -Recurse -Force $daemonDir }
    Move-Item $stagingDaemon $daemonDir

    # Clean up any unlocked .old binaries from prior hot-swaps.
    Get-ChildItem -Path $root -Filter 'semantic.exe.old*' -ErrorAction SilentlyContinue |
        ForEach-Object { Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue }

    # Install Rust semantic.exe directly into %LOCALAPPDATA%\semantic\bin\.
    # On Windows, a running .exe cannot be overwritten in-place, but can be renamed out of the way.
    # Always stage via rename when the target exists (a session or daemon may have launched during build).
    $exe = Join-Path $root 'semantic.exe'
    if (Test-Path $exe) {
        $backup = Join-Path $root ("semantic.exe.old." + [guid]::NewGuid().ToString('N').Substring(0, 8))
        Move-Item -Path $exe -Destination $backup -Force
        Remove-Item -Force $backup -ErrorAction SilentlyContinue
    }
    Copy-Item -Path $rustExe -Destination $exe -Force
}
finally {
    if (Test-Path $staging) { Remove-Item -Recurse -Force $staging }
}

$exe = Join-Path $root 'semantic.exe'
if (-not (Test-Path $exe)) { throw "Install finished but $exe is missing." }
$daemonExe = Join-Path $daemonDir 'Semantic.Daemon.exe'
$daemonDll = Join-Path $daemonDir 'Semantic.Daemon.dll'
if (-not (Test-Path $daemonExe) -and -not (Test-Path $daemonDll)) {
    throw "Install finished but Semantic.Daemon binary is missing in $daemonDir."
}

if (-not $NoPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @($userPath -split ';' | Where-Object { $_ })
    if ($entries -notcontains $root) {
        $entries = @($entries) + $root
        [Environment]::SetEnvironmentVariable('Path', ($entries -join ';'), 'User')
        Write-Host "Added $root to the user PATH (new terminals and sessions pick it up)."
    }
}

Write-Host "Installed Rust hub: $exe"
Write-Host "Installed C# daemon: $daemonDir"
Write-Host "MCP config: { `"command`": `"$($exe -replace '\\', '\\')`" }"
