# Installs the setup `Old`, starts Siphon, and runs the setup `New` over it the way
# the updater does. Fails unless the new version is in place and running after it.
# It replaces the installed Siphon: throwaway machines only.
param(
    [Parameter(Mandatory)] [string] $Old,
    [Parameter(Mandatory)] [string] $New
)

$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\mesa.ps1"
Use-Driver lvp_icd.x86_64

$folder = "$env:LOCALAPPDATA\Programs\Siphon"
function Install($setup, $arguments) {
    $run = Start-Process $setup -ArgumentList $arguments -PassThru
    $null = $run.Handle
    if (-not $run.WaitForExit(120000)) { throw "$setup still runs after 2 minutes" }
    if ($run.ExitCode -ne 0) { throw "$setup ended with $($run.ExitCode)" }
}
function Get-Hashes { Get-FileHash "$folder\siphon.exe", "$folder\siphon-daemon.exe" | ForEach-Object Hash }
function Wait-Running {
    foreach ($try in 1..60) {
        $running = Get-Process siphon, siphon-daemon -ErrorAction SilentlyContinue
        if (@($running | ForEach-Object Name | Sort-Object -Unique).Count -eq 2) { break }
        Start-Sleep 1
    }
    # One that fails at its start is gone by now.
    Start-Sleep 5
    $running = @(Get-Process siphon, siphon-daemon -ErrorAction SilentlyContinue)
    if ($running.Count -ne 2) { throw "expected Siphon and its daemon, found: $($running.Name)" }
    $running.Id
}

try {
    Install $Old '/S'
    $before = Get-Hashes
    Start-Process "$folder\siphon.exe"
    $first = Wait-Running
    'the old version runs'
    Install $New '/S', '/RESTART'
    $second = Wait-Running
    if ($second | Where-Object { $_ -in $first }) { throw 'the old version was not closed' }
    if (Get-Hashes | Where-Object { $_ -in $before }) { throw 'the files are still the old ones' }
    if (Test-Path "$folder\setup-files.tmp") { throw 'setup left files behind' }
    'the new version runs'
} finally {
    Get-Process siphon, siphon-daemon -ErrorAction SilentlyContinue | Stop-Process -Force
}
