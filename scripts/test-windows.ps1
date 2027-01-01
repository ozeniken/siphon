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

# Two Vulkan drivers that draw on the CPU. `dzn` goes through D3D12 and can share
# textures with it, and `lvp` can resize a window.
$version = '26.3.3'
$archive = "$env:TEMP\mesa.7z"
Invoke-WebRequest -OutFile $archive `
    "https://github.com/pal1000/mesa-dist-win/releases/download/$version/mesa3d-$version-release-msvc.7z"
$hash = '13E1EAC06EAE95235D9FC539479E76249AAE620073DB2A9F3724C25A4D92F48C'
if ((Get-FileHash $archive).Hash -ne $hash) { throw 'Mesa is not the file it was' }
7z x $archive "-o$env:TEMP\mesa" | Out-Null
# A process with administrator rights ignores `VK_DRIVER_FILES`.
function Use-Driver($name) {
    $drivers = 'HKLM:\SOFTWARE\Khronos\Vulkan\Drivers'
    New-Item -Force $drivers | Out-Null
    New-ItemProperty $drivers -Name "$env:TEMP\mesa\x64\$name.json" -Value 0 -PropertyType DWord | Out-Null
}
Use-Driver dzn_icd.x86_64
$env:WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER = '1'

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
