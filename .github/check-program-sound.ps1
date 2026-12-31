# Two programs play at the same time, a "game" with a window and a "browser".
# Whoever shares the game's window must send the game only; whoever shares the
# screen, both. For a computer that nobody is using: it needs its speakers.
#
#   .github/check-program-sound.ps1 -Check sound_check.exe
param([Parameter(Mandatory)] [string] $Check)
$ErrorActionPreference = "Stop"
$env:RUST_LOG = "info"
$Check = (Resolve-Path $Check).Path
$folder = Join-Path ([IO.Path]::GetTempPath()) "nerve-program-sound"
New-Item -ItemType Directory -Force $folder | Out-Null
Get-ChildItem $folder -File | Remove-Item
$failed = @()

# Starts what it finds in `go-*` files, "child" or "grandchild" by their first
# line: sound often comes from a process of its own, as with every browser.
$game = @"
Add-Type -AssemblyName System.Windows.Forms
`$f = New-Object Windows.Forms.Form
`$f.Text = 'Nerve game'; `$f.StartPosition = 'Manual'; `$f.Location = '40,40'
`$look = New-Object Windows.Forms.Timer; `$look.Interval = 100
`$look.add_Tick({
    foreach (`$go in Get-ChildItem '$folder' -Filter 'go-*') {
        `$how, `$words = Get-Content `$go.FullName
        Remove-Item `$go.FullName
        if (`$how -eq 'child') {
            Start-Process '$Check' -ArgumentList `$words -WindowStyle Hidden
        } else {
            Start-Process cmd -ArgumentList '/c', '$Check', `$words -WindowStyle Hidden
        }
    }
}); `$look.Start()
[void]`$f.ShowDialog()
"@
$code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($game))
$window = Start-Process powershell -PassThru -ArgumentList "-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", $code
foreach ($try in 1..100) {
    Start-Sleep -Milliseconds 200
    $window.Refresh()
    if ($window.MainWindowTitle -eq "Nerve game") { break }
}
if ($window.MainWindowTitle -ne "Nerve game") { throw "no window" }
$id = $window.MainWindowHandle

# Has the game run the check with these words.
function Start-InGame($how, $words) {
    $name = [Guid]::NewGuid()
    Set-Content (Join-Path $folder "$name.tmp") $how, $words -Encoding ascii
    Move-Item (Join-Path $folder "$name.tmp") (Join-Path $folder "go-$name")
}

# Runs the check with these words, in the background.
function Start-Check($name, [string[]] $words) {
    $out = Join-Path $folder $name
    $p = Start-Process $Check -ArgumentList $words -PassThru -NoNewWindow -RedirectStandardOutput "$out.out" -RedirectStandardError "$out.err"
    # Without this, PowerShell forgets how it ended.
    [void]$p.Handle
    $p
}

function Complete-Check($name, $p, $expected) {
    $p.WaitForExit()
    $said = (Get-Content "$folder\$name.out", "$folder\$name.err") -join "; "
    Write-Host "${name}: $said"
    if ($p.ExitCode -ne 0) { $script:failed += "${name}: failed" }
    if ($said -notmatch $expected) { $script:failed += "${name}: not '$expected'" }
    $said
}

$browser = Start-Process $Check -ArgumentList "play", "660", "70" -PassThru -NoNewWindow
Start-Sleep 2

# The game is silent when the sharing begins.
$child = Start-Check "the window, its child" "window", $id, "440", "660"
$grandchild = Start-Check "the window, its grandchild" "window", $id, "550", "660"
Start-Sleep 2
Start-InGame "child" "play 440 60"
Start-InGame "grandchild" "play 550 60"
Start-InGame "child" "beep 2000 60"
Start-InGame "grandchild" "beep 3000 60"
[void](Complete-Check "the window, its child" $child "sound check passed")
[void](Complete-Check "the window, its grandchild" $grandchild "sound check passed")

# One at a time: they play a tone themselves that others would hear.
foreach ($who in ("the game", "440"), ("the browser", "660")) {
    $name = "the screen, $($who[0])"
    [void](Complete-Check $name (Start-Check $name "check", $who[1]) "sound check passed")
}

# The sound of a window may not come later than that of a screen: both are to
# fit the picture.
$delays = [ordered]@{
    "beeps, the screen" = "delay", "2000"
    "beeps, the window" = "delay", "2000", $id
    "beeps, its grandchild" = "delay", "3000", $id
}
$running = foreach ($name in $delays.Keys) { Start-Check $name $delays[$name] }
$late = foreach ($n in 0..2) {
    $said = Complete-Check @($delays.Keys)[$n] $running[$n] "ms late"
    if ($said -match "(\d+) ms late") { [int]$Matches[1] } else { 1000 }
}
if ($late[1] -gt $late[0] + 30) { $failed += "the window's sound is late" }
if ($late[2] -gt $late[0] + 80) { $failed += "the grandchild's sound is late" }

# Nerve started by the program whose window is shared; the desktop's windows.
Start-InGame "grandchild" "refused $id > $folder\refused.txt 2>&1"
foreach ($try in 1..50) {
    Start-Sleep -Milliseconds 200
    if ((Test-Path "$folder\refused.txt") -and (Get-Item "$folder\refused.txt").Length) { break }
}
$refused = (Get-Content "$folder\refused.txt" -ErrorAction SilentlyContinue) -join "; "
Write-Host "started by the game: $refused"
if ($refused -notmatch "refused: .*hear themselves") { $failed += "started by the game: not refused" }

Add-Type -Name Desktop -Namespace Real -MemberDefinition @"
[DllImport("user32.dll")] public static extern IntPtr GetShellWindow();
"@
$desktop = [Real.Desktop]::GetShellWindow()
[void](Complete-Check "the desktop" (Start-Check "the desktop" "refused", $desktop) "refused: ")

# A program from the store: its window belongs to one of Windows' own.
Start-Process "ms-settings:about"
$frame = $null
foreach ($try in 1..50) {
    Start-Sleep -Milliseconds 200
    $frame = Get-Process ApplicationFrameHost -ErrorAction SilentlyContinue | Where-Object MainWindowTitle
    if ($frame) { break }
}
if ($frame) {
    # Its own window comes into the frame a moment later.
    Start-Sleep 2
    $words = "window", $frame.MainWindowHandle, "440", "660"
    $settings = Start-Check "a store program" $words
    $settings.WaitForExit()
    $log = (Get-Content "$folder\a store program.err", "$folder\a store program.out") -join "; "
    $number = if ($log -match "what process (\d+)") { [int]$Matches[1] } else { 0 }
    $program = (Get-Process -Id $number -ErrorAction SilentlyContinue).ProcessName
    Write-Host "a store program: window '$($frame.MainWindowTitle)', process '$program': $log"
    if ($program -ne "SystemSettings") { $failed += "a store program: found '$program'" }
} else {
    Write-Host "no window of a store program here"
}

Get-Process sound_check, SystemSettings -ErrorAction SilentlyContinue | Stop-Process -Force
Stop-Process $window -ErrorAction SilentlyContinue
if ($failed) { throw ($failed -join "; ") }
"a window comes with its program's sound only, a screen with everyone's"
