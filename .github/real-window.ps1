# For the checks that use the real app with the real mouse and keyboard, on a
# computer that nobody is using. Read it with ". real-window.ps1"; $App is
# nerve.exe, $Server nerve-server.exe, $folder a place for files.

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Win {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr w, out Rect r);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr w, int how);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr w);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [StructLayout(LayoutKind.Sequential)] public struct Spot { public int X, Y; }
    [DllImport("user32.dll")] static extern bool GetCursorPos(out Spot at);
    [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(Spot at);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool IsHungAppWindow(IntPtr w);
    [DllImport("user32.dll")] static extern int GetWindowThreadProcessId(IntPtr w, out int id);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int GetClassName(IntPtr w, System.Text.StringBuilder name, int room);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int GetWindowText(IntPtr w, System.Text.StringBuilder text, int room);
    static string Describe(IntPtr w) {
        var name = new System.Text.StringBuilder(200);
        var text = new System.Text.StringBuilder(200);
        int id;
        GetClassName(w, name, 200);
        GetWindowText(w, text, 200);
        GetWindowThreadProcessId(w, out id);
        string hangs = IsHungAppWindow(w) ? ", which hangs" : "";
        return "'" + text + "' (" + name + ") of process " + id + hangs;
    }
    // Who gets what the mouse and the keyboard do now.
    public static string Receivers() {
        Spot at;
        GetCursorPos(out at);
        return "mouse at " + at.X + ", " + at.Y + " on " + Describe(WindowFromPoint(at))
            + ", keyboard with " + Describe(GetForegroundWindow());
    }
    [DllImport("user32.dll")] static extern void mouse_event(uint what, int x, int y, int d, IntPtr e);
    [DllImport("user32.dll")] static extern void keybd_event(byte key, byte scan, uint what, IntPtr e);
    [DllImport("kernel32.dll")] static extern IntPtr OpenThread(uint access, bool inherit, int id);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern int GetThreadDescription(IntPtr t, out IntPtr name);
    [DllImport("kernel32.dll")] static extern bool QueryThreadCycleTime(IntPtr t, out ulong cycles);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
    public static ulong Cycles(int id) {
        IntPtr t = OpenThread(0x800, false, id);
        ulong cycles = 0;
        if (t == IntPtr.Zero) return 0;
        QueryThreadCycleTime(t, out cycles);
        CloseHandle(t);
        return cycles;
    }
    public static string ThreadName(int id) {
        IntPtr t = OpenThread(0x800, false, id), name = IntPtr.Zero;
        if (t == IntPtr.Zero) return "";
        GetThreadDescription(t, out name);
        CloseHandle(t);
        string said = name == IntPtr.Zero ? "" : Marshal.PtrToStringUni(name);
        LocalFree(name);
        return said;
    }
    public static void Down() { mouse_event(2, 0, 0, 0, IntPtr.Zero); }
    public static void Up() { mouse_event(4, 0, 0, 0, IntPtr.Zero); }
    public static void Wheel(int by) { mouse_event(0x800, 0, 0, by, IntPtr.Zero); }
    public static void Press(byte key) { keybd_event(key, 0, 0, IntPtr.Zero); }
    public static void Release(byte key) { keybd_event(key, 0, 2, IntPtr.Zero); }
}
"@
[void][Win]::SetProcessDPIAware()

# GitHub's computers sometimes start with a message about their paging file,
# which stays in front of everything.
function Clear-Desktop {
    Get-Process | Where-Object MainWindowTitle -eq "System Properties" | Stop-Process -Force
    (New-Object -ComObject Shell.Application).MinimizeAll()
    Start-Sleep -Seconds 1
}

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

# Inside of the window, as at 100 % scaling. From the right or the bottom edge
# if negative.
function Move-MouseIn($p, $x, $y) {
    $scale = [Win]::GetDpiForWindow($p.MainWindowHandle) / 96
    $place = Get-Place $p.MainWindowHandle
    $left = if ($x -lt 0) { $place.R } else { $place.L }
    $top = if ($y -lt 0) { $place.B } else { $place.T }
    Move-Mouse ([int] ($left + $x * $scale)) ([int] ($top + $y * $scale))
}

function Invoke-Click($p, $x, $y, $times = 1) {
    Move-MouseIn $p $x $y
    foreach ($i in 1..$times) { [Win]::Down(); Start-Sleep -Milliseconds 40; [Win]::Up(); Start-Sleep -Milliseconds 40 }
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

function Save-Window($p, $name) {
    $place = Get-Place $p.MainWindowHandle
    $size = New-Object System.Drawing.Size ($place.R - $place.L), ($place.B - $place.T)
    $picture = New-Object System.Drawing.Bitmap $size.Width, $size.Height
    [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen($place.L, $place.T, 0, 0, $size)
    $picture.Save((Join-Path (Get-Location) $name))
}

# A server that knows nobody yet: whoever takes $invite is the first.
function Start-Server($address) {
    $out = Join-Path $folder "server.out"
    $env:NERVE_GITHUB_REPO = ""
    # Its console would lie over the app.
    $s = Start-Process $Server -PassThru -WindowStyle Hidden -RedirectStandardOutput $out -RedirectStandardError "$out.err" `
        -ArgumentList "--listen", $address, "--data-dir", (Join-Path $folder "data")
    foreach ($try in 1..40) {
        Start-Sleep -Milliseconds 250
        $said = "$(Get-Content $out, "$out.err" -Raw -ErrorAction SilentlyContinue)"
        if ($said -match "invite code\S*\s+(\S+)") { break }
    }
    if (-not $Matches) { Stop-Process $s; throw "the server gave no invite" }
    $s | Add-Member invite ($Matches[1] -replace "\x1b\[[0-9;]*m", "") -PassThru
}

# Someone new on that server, "tester" with "password1". With $config, a folder
# for the app where it's signed in already. Returns the token.
function New-Account($s, $address, $config) {
    $account = @{ invite = $s.invite; username = "tester"; password = "password1" } | ConvertTo-Json
    $session = Invoke-RestMethod "http://$address/api/auth/register" -Method Post `
        -ContentType "application/json" -Body $account
    New-Item -ItemType Directory $config | Out-Null
    @{ server = "http://$address"; username = "tester"; token = $session.token } |
        ConvertTo-Json | Set-Content (Join-Path $config "session.json") -Encoding ascii
    $session.token
}
