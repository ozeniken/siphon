# Gets Vulkan for a Windows machine without a GPU. Defines `Use-Driver`, which
# registers a driver for the whole machine: throwaway machines only.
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
$env:WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER = '1'
