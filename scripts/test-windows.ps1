# Runs what `nix build .#windows-tests` made, on a Windows machine without a GPU:
# the test programs, and then Siphon itself (`try-siphon.ps1`). Meant for a throwaway GitHub runner:
# it registers a Vulkan driver for the whole machine and moves the mouse.
param(
    [Parameter(Mandatory)] [string] $Payload,
    # Where the screenshots and logs go.
    [Parameter(Mandatory)] [string] $Out,
    # Only the test of the composition swapchain, which a Windows Server cannot run.
    [switch] $SwapChainOnly
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
New-Item -ItemType Directory -Force $Out | Out-Null

. "$PSScriptRoot\mesa.ps1"
Use-Driver dzn_icd.x86_64

# Runs a test program, for two minutes at most.
function Invoke-Test($program, $arguments) {
    $log = "$Out\$($program.BaseName).txt"
    $run = Start-Process $program.FullName -ArgumentList (@('--test-threads=4') + @($arguments | Where-Object { $_ })) `
        -PassThru -NoNewWindow -RedirectStandardOutput $log -RedirectStandardError "$log.err"
    # Without this the exit code is lost.
    $null = $run.Handle
    $ended = $run.WaitForExit(120000)
    if (-not $ended) { $run.Kill(); $run.WaitForExit() }
    Write-Host "::group::$($program.Name)"
    Get-Content $log, "$log.err" | Out-Host
    Write-Host '::endgroup::'
    if (-not $ended) { "$($program.Name): still running after 2 minutes" }
    elseif ($run.ExitCode -ne 0) { "$($program.Name): exit code $($run.ExitCode)" }
    elseif ($SwapChainOnly -and -not (Select-String '1 passed' $log)) { 'the swap chain test did not run' }
    elseif ($SwapChainOnly -and (Select-String 'skipped:' $log)) { 'the swap chain test was skipped' }
}

if ($SwapChainOnly) {
    $program = Get-Item "$Payload\tests\siphon-????????????????.exe"
    $failed = @(Invoke-Test $program 'presented_frames_reach_the_window', '--nocapture')
} else {
    $failed = @(Get-ChildItem "$Payload\tests\*.exe" | ForEach-Object { Invoke-Test $_ })
    Use-Driver lvp_icd.x86_64
    try { & "$PSScriptRoot\try-siphon.ps1" -Siphon "$Payload\siphon.exe" -Out $Out | Out-Host }
    catch { $failed += "Siphon: $_" }
}

if ($failed) {
    $failed | ForEach-Object { Write-Host "::error::$_" }
    exit 1
}
