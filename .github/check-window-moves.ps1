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

$folder = Join-Path ([IO.Path]::GetTempPath()) "nerve-window-$PID"
New-Item -ItemType Directory $folder | Out-Null
$failed = @()

. (Join-Path $PSScriptRoot "real-window.ps1")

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

(New-Object -ComObject Shell.Application).MinimizeAll()
Start-Sleep -Seconds 1

$p = Start-Nerve (Join-Path $folder "new")
# Beside the form, which reaches up to the top in a small window.
Test-Drag $p "sign-in page" 700 20
Stop-Process $p

$address = "127.0.0.1:7900"
$s = Start-Server $address
try {
    $config = Join-Path $folder "signed-in"
    [void](New-Account $s $address $config)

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

    Save-Window $p "smoke-window.png"
    Stop-Process $p
} finally {
    Stop-Process $s
}

if ($failed) { throw "the window doesn't do what it should:`n$($failed -join "`n")" }
