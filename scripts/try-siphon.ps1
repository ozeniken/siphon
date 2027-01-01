# Uses Siphon as a person would and fails when something is off: opens it, resizes
# its window by the border, closes it to the tray, has a second launch bring it
# back, and quits it. Moves the mouse and minimizes every other window.
param(
    [Parameter(Mandatory)] [string] $Siphon,
    # Where the screenshots and logs go.
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class Win {
    public struct Rect { public int Left, Top, Right, Bottom; }
    delegate bool Each(IntPtr window, IntPtr data);

    [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr data);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int x, int y, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll")] public static extern bool SystemParametersInfo(uint action, uint value, IntPtr data, uint flags);

    // Siphon's main window, also while it is hidden.
    public static IntPtr Find(uint of) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, data) => {
            uint process;
            GetWindowThreadProcessId(window, out process);
            var title = new StringBuilder(99);
            GetWindowText(window, title, title.Capacity);
            if (process != of || !title.ToString().StartsWith("Siphon")) return true;
            found = window;
            return false;
        }, IntPtr.Zero);
        return found;
    }
}
'@

function Wait-For([string] $what, [int] $seconds, [scriptblock] $done) {
    $until = (Get-Date).AddSeconds($seconds)
    while (-not (& $done)) {
        if ((Get-Date) -gt $until) { throw "$what did not happen within $seconds s" }
        Start-Sleep -Milliseconds 100
    }
    "ok: $what"
}

function Get-Bounds {
    $rect = New-Object Win+Rect
    [void][Win]::GetWindowRect($window, [ref] $rect)
    $rect
}

# Whether the interface fills `width` pixels from `left`, `top`: mostly its dark
# grey, where the desktop is blue and a frame without a picture is black.
function Test-Drawn([string] $name, [int] $left, [int] $top, [int] $width, [int] $height) {
    $shot = New-Object Drawing.Bitmap $screen.Width, $screen.Height
    $graphics = [Drawing.Graphics]::FromImage($shot)
    $graphics.CopyFromScreen(0, 0, 0, 0, $shot.Size)
    $graphics.Dispose()
    $shot.Save("$Out\$name.png")
    $grey = 0; $all = 0
    for ($y = $top; $y -lt $top + $height; $y += 7) {
        for ($x = $left; $x -lt $left + $width; $x += 7) {
            $pixel = $shot.GetPixel($x, $y)
            $low = [Math]::Min([Math]::Min($pixel.R, $pixel.G), $pixel.B)
            $high = [Math]::Max([Math]::Max($pixel.R, $pixel.G), $pixel.B)
            if ($low -ge 8 -and $high -le 64) { $grey++ }
            $all++
        }
    }
    $shot.Dispose()
    Write-Host "${name}: $grey of $all samples are the interface's grey"
    $grey -gt $all * 0.6
}

Add-Type -AssemblyName System.Windows.Forms
$screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
# A server only drags an outline unless told otherwise (SPI_SETDRAGFULLWINDOWS).
[void][Win]::SystemParametersInfo(0x25, 1, [IntPtr]::Zero, 0)
(New-Object -ComObject Shell.Application).MinimizeAll()
$state = "$env:LOCALAPPDATA\com.iken.siphon.debug"

$run = Start-Process $Siphon -PassThru -NoNewWindow
# Without this the exit code is lost.
$null = $run.Handle
try {
    Wait-For 'the window opens' 30 {
        if ($run.HasExited) { throw "Siphon exited with $($run.ExitCode)" }
        $script:window = [Win]::Find($run.Id)
        $window -ne [IntPtr]::Zero -and [Win]::IsWindowVisible($window)
    }
    [void][Win]::SetWindowPos($window, [IntPtr]::Zero, 60, 40, 700, 500, 0)
    Wait-For 'the interface is drawn' 20 { Test-Drawn '1-open' 64 44 690 490 }

    $right = (Get-Bounds).Right - 3
    [void][Win]::SetCursorPos($right, 290)
    Start-Sleep -Milliseconds 300
    [Win]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    try {
        foreach ($step in 1..20) {
            Start-Sleep -Milliseconds 50
            [void][Win]::SetCursorPos($right + 9 * $step, 290)
        }
        Wait-For 'the window follows the mouse' 5 { [Math]::Abs((Get-Bounds).Right - 940) -le 4 }
        Wait-For 'the new part is drawn during the drag' 5 { Test-Drawn '2-dragging' 764 44 170 490 }
    } finally {
        [Win]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    }
    Start-Sleep -Milliseconds 500
    Wait-For 'the new part is drawn after the drag' 5 { Test-Drawn '3-dragged' 764 44 170 490 }

    $close = { [void][Win]::PostMessage($window, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) }
    & $close
    Wait-For 'closing hides the window' 10 { -not [Win]::IsWindowVisible($window) }
    if ($run.HasExited) { throw 'closing ended Siphon' }

    $second = Start-Process $Siphon -PassThru -NoNewWindow
    Wait-For 'a second launch ends by itself' 10 { $second.HasExited }
    Wait-For 'it brings the window back' 10 { [Win]::IsWindowVisible($window) }
    Wait-For 'the window is drawn again' 10 { Test-Drawn '4-back' 64 44 870 490 }

    & $close
    Wait-For 'closing hides the window again' 10 { -not [Win]::IsWindowVisible($window) }
    # Nobody can click the close button of a hidden window, so this one quits.
    & $close
    Wait-For 'Siphon quits' 20 { $run.HasExited }
    if ($run.ExitCode -ne 0) { throw "Siphon exited with $($run.ExitCode)" }
    Wait-For 'its daemon ends too' 10 { -not (Get-Process siphon-daemon -ErrorAction SilentlyContinue) }

    $errors = Get-Content "$state\*.log" | Select-String '"level":"ERROR"|panicked|WSI: swapchain'
    if ($errors) { throw "the log has errors: $($errors -join "`n")" }
} finally {
    Get-Process siphon, siphon-daemon -ErrorAction SilentlyContinue | Stop-Process -Force
    Copy-Item "$state\*.log" $Out -ErrorAction SilentlyContinue
}
