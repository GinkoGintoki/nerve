# Captures a real window that moves all the time: in the open, behind another
# window, and until it's closed. Then looks for the mouse pointer in pictures
# of a window and of the whole screen. For a computer that nobody is using: the
# windows get in the way, and the mouse moves.
#
#   .github/check-window-capture.ps1 -Check capture_check.exe
param([Parameter(Mandatory)] [string] $Check)
$ErrorActionPreference = "Stop"
$failed = @()
Add-Type -Name Mouse -Namespace Real -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern void mouse_event(uint what, int x, int y, uint data, IntPtr extra);
"@

# Opens a window in a process of its own, for so many seconds.
function Open-Window($title, $color, $seconds, $speed = 7) {
    $script = @"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
`$f = New-Object Windows.Forms.Form
`$f.Text = '$title'; `$f.BackColor = '$color'; `$f.StartPosition = 'Manual'
`$f.Location = '40,40'; `$f.ClientSize = '900,600'
`$bar = New-Object Windows.Forms.Panel
`$bar.Size = '60,600'; `$bar.BackColor = 'White'; `$f.Controls.Add(`$bar)
`$move = New-Object Windows.Forms.Timer; `$move.Interval = 15
`$move.add_Tick({ `$bar.Left = (`$bar.Left + $speed) % 840 }); `$move.Start()
`$end = New-Object Windows.Forms.Timer; `$end.Interval = $($seconds * 1000)
`$end.add_Tick({ `$f.Close() }); `$end.Start()
[void]`$f.ShowDialog()
"@
    $code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    $p = Start-Process powershell -PassThru -ArgumentList "-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", $code
    foreach ($try in 1..100) {
        Start-Sleep -Milliseconds 200
        $p.Refresh()
        if ($p.MainWindowTitle -eq $title) { return $p }
    }
    throw "no window '$title'"
}

function Test-Capture($what, $seconds, $mustSay) {
    $said = (& $Check "Nerve check" $seconds) -join "; "
    Write-Host "${what}: $said"
    if ($LASTEXITCODE -ne 0) { $script:failed += "${what}: failed" }
    foreach ($words in $mustSay) {
        if ($said -notmatch $words) { $script:failed += "${what}: not '$words'" }
    }
    $said
}

function Test-Speed($what, $said) {
    $fps = if ($said -match "at ([\d.]+) fps") { [double]$Matches[1] } else { 0 }
    if ($fps -lt 50) { $script:failed += "${what}: only $fps pictures a second" }
}

$window = Open-Window "Nerve check" "DarkBlue" 60
Test-Speed "in the open" (Test-Capture "in the open" 5 "modern way")
$cover = Open-Window "In front" "DarkRed" 60
Test-Speed "covered" (Test-Capture "covered" 5 "modern way")
Stop-Process $cover, $window -ErrorAction SilentlyContinue

# The check runs for longer than the window: it must notice.
[void](Open-Window "Nerve check" "DarkGreen" 6)
[void](Test-Capture "closed" 20 "it was gone after [2-9]\.")

# Nothing but the pointer stands out from the middle of a still window. Moved
# by an event, too: Windows hides the pointer until the first one.
$window = Open-Window "Pointer check" "DarkBlue" 60 0
foreach ($what in @("Pointer check", 460, 260), @("Screen 1", 500, 300)) {
    foreach ($there in $true, $false) {
        $x = if ($there) { 500 } else { 700 }
        [void][Real.Mouse]::SetCursorPos($x, 300)
        [Real.Mouse]::mouse_event(1, 2, 2, 0, [IntPtr]::Zero)
        Start-Sleep -Milliseconds 300
        $said = (& $Check $what[0] 2 $what[1] $what[2]) -join "; "
        Write-Host "pointer there: $there, $($what[0]): $said"
        $pixels = if ($said -match "(\d+) pixels stand out") { [int]$Matches[1] } else { -1 }
        $right = if ($there) { $pixels -gt 30 -and $pixels -lt 1000 } else { $pixels -eq 0 }
        if (-not $right) { $failed += "$($what[0]): pointer there: $there, but $pixels pixels stand out" }
        if ($said -notmatch "modern way") { $failed += "$($what[0]): not the modern way" }
    }
}
Stop-Process $window -ErrorAction SilentlyContinue

if ($failed) { throw ($failed -join "; ") }
"captured in the open, covered, until it was closed, and with the pointer"
