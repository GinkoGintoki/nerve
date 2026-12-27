# Moves the real app's window with the real mouse, as people do: on the
# sign-in page, and signed in to a throwaway server. Also double-clicks the top
# and uses the button that maximizes. For a computer that nobody is using: it
# takes the mouse.
#
#   .github/check-window-moves.ps1 -App nerve.exe -Server nerve-server.exe
param(
    [Parameter(Mandatory)] [string] $App,
    [Parameter(Mandatory)] [string] $Server
)
$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Win {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr w, out Rect r);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr w);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern void mouse_event(uint what, int x, int y, uint d, IntPtr e);
    public static void Down() { mouse_event(2, 0, 0, 0, IntPtr.Zero); }
    public static void Up() { mouse_event(4, 0, 0, 0, IntPtr.Zero); }
}
"@
[void][Win]::SetProcessDPIAware()

$folder = Join-Path ([IO.Path]::GetTempPath()) "nerve-window-$PID"
New-Item -ItemType Directory $folder | Out-Null
$failed = @()

function Get-Place($window) {
    $r = New-Object Win+Rect
    [void][Win]::GetWindowRect($window, [ref] $r)
    $r
}

# A little at a time: the app must see where the mouse is before the press.
function Move-Mouse($x, $y) {
    foreach ($step in 3, 2, 1, 0) {
        [void][Win]::SetCursorPos($x + $step, $y)
        Start-Sleep -Milliseconds 60
    }
}

function Start-Nerve($config) {
    $env:NERVE_CONFIG_DIR = $config
    $log = Join-Path $folder "app.err"
    $p = Start-Process $App -PassThru -RedirectStandardError $log
    foreach ($try in 1..60) {
        Start-Sleep -Milliseconds 500
        $p.Refresh()
        if ($p.MainWindowHandle -ne 0) { break }
    }
    if ($p.MainWindowHandle -eq 0) { throw "no window: $(Get-Content $log -Raw)" }
    Start-Sleep -Seconds 4
    [void][Win]::SetForegroundWindow($p.MainWindowHandle)
    Start-Sleep -Milliseconds 500
    $p
}

# $x and $y are inside of the window, as at 100 % scaling.
function Test-Drag($p, $what, $x, $y) {
    $scale = [Win]::GetDpiForWindow($p.MainWindowHandle) / 96
    $before = Get-Place $p.MainWindowHandle
    $fromX = [int] ($before.L + $x * $scale)
    $fromY = [int] ($before.T + $y * $scale)
    Move-Mouse $fromX $fromY
    [Win]::Down()
    Start-Sleep -Milliseconds 150
    foreach ($step in 1..10) {
        [void][Win]::SetCursorPos($fromX - 6 * $step, $fromY + 3 * $step)
        Start-Sleep -Milliseconds 30
    }
    [Win]::Up()
    Start-Sleep -Milliseconds 400
    $after = Get-Place $p.MainWindowHandle
    $moved = "$($after.L - $before.L), $($after.T - $before.T)"
    Write-Host "${what}: moved by $moved"
    if ($moved -ne "-60, 30") { $script:failed += "${what}: moved by $moved, not by -60, 30" }
}

function Test-Maximized($p, $what, $wanted) {
    Start-Sleep -Milliseconds 700
    $is = [Win]::IsZoomed($p.MainWindowHandle)
    Write-Host "${what}: maximized $is"
    if ($is -ne $wanted) { $script:failed += "${what}: maximized is $is" }
}

function Invoke-Click($p, $x, $y, $times) {
    $scale = [Win]::GetDpiForWindow($p.MainWindowHandle) / 96
    $place = Get-Place $p.MainWindowHandle
    # From the right edge if negative.
    $left = if ($x -lt 0) { $place.R } else { $place.L }
    Move-Mouse ([int] ($left + $x * $scale)) ([int] ($place.T + $y * $scale))
    foreach ($i in 1..$times) { [Win]::Down(); Start-Sleep -Milliseconds 40; [Win]::Up(); Start-Sleep -Milliseconds 40 }
}

(New-Object -ComObject Shell.Application).MinimizeAll()
Start-Sleep -Seconds 1

$p = Start-Nerve (Join-Path $folder "new")
# Beside the form, which reaches up to the top in a small window.
Test-Drag $p "sign-in page" 700 20
Stop-Process $p

$data = Join-Path $folder "data"
$out = Join-Path $folder "server.out"
$env:NERVE_GITHUB_REPO = ""
$s = Start-Process $Server -PassThru -RedirectStandardOutput $out -RedirectStandardError "$out.err" `
    -ArgumentList "--listen", "127.0.0.1:7900", "--data-dir", $data
try {
    foreach ($try in 1..40) {
        Start-Sleep -Milliseconds 250
        $said = "$(Get-Content $out, "$out.err" -Raw -ErrorAction SilentlyContinue)"
        if ($said -match "invite code\S*\s+(\S+)") { break }
    }
    if (-not $Matches) { throw "the server gave no invite" }
    $invite = $Matches[1] -replace "\x1b\[[0-9;]*m", ""
    $account = @{ invite = $invite; username = "tester"; password = "password1" } | ConvertTo-Json
    $session = Invoke-RestMethod "http://127.0.0.1:7900/api/auth/register" -Method Post `
        -ContentType "application/json" -Body $account
    $config = Join-Path $folder "signed-in"
    New-Item -ItemType Directory $config | Out-Null
    @{ server = "http://127.0.0.1:7900"; username = "tester"; token = $session.token } |
        ConvertTo-Json | Set-Content (Join-Path $config "session.json") -Encoding ascii

    $p = Start-Nerve $config
    Test-Drag $p "over the messages" 600 30
    Test-Drag $p "server's name" 100 34
    Invoke-Click $p 600 30 2
    Test-Maximized $p "double-click" $true
    Invoke-Click $p 600 30 2
    Test-Maximized $p "double-click again" $false
    Invoke-Click $p -78 32 1
    Test-Maximized $p "maximize button" $true
    Invoke-Click $p -78 32 1
    Test-Maximized $p "restore button" $false

    Add-Type -AssemblyName System.Drawing
    $place = Get-Place $p.MainWindowHandle
    $size = New-Object System.Drawing.Size ($place.R - $place.L), ($place.B - $place.T)
    $picture = New-Object System.Drawing.Bitmap $size.Width, $size.Height
    [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen($place.L, $place.T, 0, 0, $size)
    $picture.Save((Join-Path (Get-Location) "smoke-window.png"))
    Stop-Process $p
} finally {
    Stop-Process $s
}

if ($failed) { throw "the window doesn't do what it should:`n$($failed -join "`n")" }
