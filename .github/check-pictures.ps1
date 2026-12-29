# Pictures in the real app: how much memory and processor a channel full of
# them takes, and whether what other programs copy can be pasted, and the other
# way round. For a computer that nobody is using: it takes the mouse, the
# keyboard and the clipboard.
#
#   .github/check-pictures.ps1 -App nerve.exe -Server nerve-server.exe -Gallery gallery.exe
param(
    [Parameter(Mandatory)] [string] $App,
    [Parameter(Mandatory)] [string] $Server,
    [Parameter(Mandatory)] [string] $Gallery
)
$ErrorActionPreference = "Stop"

$folder = Join-Path ([IO.Path]::GetTempPath()) "nerve-pictures-$PID"
New-Item -ItemType Directory $folder | Out-Null
$failed = @()

. (Join-Path $PSScriptRoot "real-window.ps1")
Add-Type -AssemblyName System.Windows.Forms
$clipboard = [System.Windows.Forms.Clipboard]

# What the processor did for each thread so far. The times that Windows keeps
# for threads leave out most of those that work for less than a tick.
function Get-Cycles($p) {
    $p.Refresh()
    $cycles = @{}
    foreach ($t in $p.Threads) { $cycles[$t.Id] = [Win]::Cycles($t.Id) }
    $cycles
}

# How much of one processor core the app takes, and its own memory. Without a
# graphics card, threads of Windows draw the window; ours all have names.
function Measure-Nerve($p, $what, $seconds) {
    $before = Get-Cycles $p
    $watch = [Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds $seconds
    $after = Get-Cycles $p
    $all = $watch.Elapsed.TotalSeconds * $speed / 100
    $own = $drawing = 0
    foreach ($id in $after.Keys) {
        $did = ($after[$id] - $(if ($before.ContainsKey($id)) { $before[$id] } else { 0 })) / $all
        if ([Win]::ThreadName($id)) { $own += $did } else { $drawing += $did }
    }
    $memory = $p.PrivateMemorySize64 / 1MB
    Write-Host ("{0}: {1:N1} % of a core, and {2:N0} % for drawing without a graphics card; {3:N0} MB" -f $what, $own, $drawing, $memory)
    @{ own = $own; memory = $memory }
}
# In cycles a second.
$speed = 1e6 * (Get-ItemProperty "HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0")."~MHz"

# How often a second a stripe near the end of the chat looks different.
function Measure-Changes($p) {
    $place = Get-Place $p.MainWindowHandle
    $stripe = New-Object System.Drawing.Bitmap 400, 8
    $painter = [System.Drawing.Graphics]::FromImage($stripe)
    $changes = 0
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.ElapsedMilliseconds -lt 2000) {
        $painter.CopyFromScreen($place.L + 370, $place.B - 175, 0, 0, $stripe.Size)
        $file = New-Object IO.MemoryStream
        $stripe.Save($file, [System.Drawing.Imaging.ImageFormat]::Bmp)
        $now = [Convert]::ToBase64String($file.ToArray())
        if ($before -and $now -ne $before) { $changes++ }
        $before = $now
        Start-Sleep -Milliseconds 15
    }
    $changes / 2
}

function Test-That($what, $is) {
    Write-Host "${what}: $is"
    if (-not $is) { $script:failed += $what }
}

function Send-Keys([byte[]] $keys) {
    foreach ($key in $keys) { [Win]::Press($key); Start-Sleep -Milliseconds 40 }
    [array]::Reverse($keys)
    foreach ($key in $keys) { [Win]::Release($key); Start-Sleep -Milliseconds 40 }
}
$Ctrl, $C, $V, $Enter, $Escape = 0x11, 0x43, 0x56, 0x0D, 0x1B

function Get-Newest { (Invoke-RestMethod "$api/channels/$channel/messages?limit=50" -Headers $headers)[-1] }

# Paste, send, and wait until the server has it.
function Send-Pasted($p) {
    $before = (Get-Newest).id
    Send-Keys $Ctrl, $V
    Start-Sleep -Milliseconds 1500
    Send-Keys $Enter
    foreach ($try in 1..40) {
        Start-Sleep -Milliseconds 250
        $newest = Get-Newest
        if ($newest.id -ne $before) { return $newest }
    }
    Save-Window $p "smoke-pictures-not-sent.png"
    throw "nothing was sent"
}

Clear-Desktop
$address = "127.0.0.1:7901"
$api = "http://$address/api"
$s = Start-Server $address
try {
    $config = Join-Path $folder "signed-in"
    $headers = @{ Authorization = "Bearer $(New-Account $s $address $config)" }
    # In brackets, or the whole list goes on as one thing.
    $channel = @((Invoke-RestMethod "$api/channels" -Headers $headers) | Where-Object kind -eq "text")[0].id

    $p = Start-Nerve $config
    $empty = Measure-Nerve $p "empty channel" 4
    & $Gallery "http://$address" tester password1 50 10
    if ($LASTEXITCODE) { throw "the pictures weren't sent" }
    Start-Sleep -Seconds 5
    [void][Win]::SetForegroundWindow($p.MainWindowHandle)
    Save-Window $p "smoke-pictures-chat.png"
    $moving = Measure-Nerve $p "10 GIFs in sight" 8
    $changes = Measure-Changes $p
    Test-That "GIFs move ($changes changes a second)" ($changes -gt 3)
    Test-That "10 GIFs take less than half a core" ($moving.own -lt 50)

    # Past all pictures and back, slowly enough to see them.
    Move-MouseIn $p 700 400
    foreach ($by in 120, -120) {
        foreach ($step in 1..60) { [Win]::Wheel($by * 2); Start-Sleep -Milliseconds 100 }
        if ($by -gt 0) { Save-Window $p "smoke-pictures-above.png" }
    }
    $all = Measure-Nerve $p "after 50 pictures" 4
    Test-That "50 pictures take less than 400 MB" ($all.memory - $empty.memory -lt 400)

    [void][Win]::ShowWindow($p.MainWindowHandle, 6)
    Start-Sleep -Seconds 1
    $hidden = Measure-Nerve $p "minimized" 5
    Test-That "GIFs stop in a minimized window" ($hidden.own -lt 3)
    [void][Win]::ShowWindow($p.MainWindowHandle, 9)
    [void][Win]::SetForegroundWindow($p.MainWindowHandle)
    Start-Sleep -Seconds 1

    # As a screenshot: Windows only keeps a bitmap.
    $picture = New-Object System.Drawing.Bitmap 900, 500
    $painter = [System.Drawing.Graphics]::FromImage($picture)
    $painter.Clear([System.Drawing.Color]::FromArgb(200, 40, 90))
    $painter.FillEllipse([System.Drawing.Brushes]::Gold, 300, 100, 300, 300)
    $clipboard::SetImage($picture)
    $sent = @((Send-Pasted $p).pictures)
    Test-That "a copied picture arrives" ($sent.Count -eq 1 -and $sent[0].width -eq 900 -and $sent[0].height -eq 500)

    # The large one, and from there to other programs.
    Start-Sleep -Seconds 1
    Invoke-Click $p 420 -150
    Start-Sleep -Seconds 1
    Save-Window $p "smoke-pictures-large.png"
    $clipboard::Clear()
    Send-Keys $Ctrl, $C
    Start-Sleep -Seconds 2
    $back = $clipboard::GetImage()
    Test-That "it can be copied from Nerve" ($back -and $back.Width -eq 900 -and $back.Height -eq 500)
    if ($back) {
        $color = ([System.Drawing.Bitmap] $back).GetPixel(20, 20)
        Test-That "in the same colors" ($color.R -eq 200 -and $color.G -eq 40 -and $color.B -eq 90)
    }
    Send-Keys $Escape

    # Files, as Explorer copies them.
    $files = New-Object System.Collections.Specialized.StringCollection
    foreach ($name in "a b", "zażółć") {
        $file = Join-Path $folder "$name.gif"
        $picture.Save($file, [System.Drawing.Imaging.ImageFormat]::Gif)
        [void]$files.Add($file)
    }
    $clipboard::SetFileDropList($files)
    $sent = @((Send-Pasted $p).pictures)
    $names = ($sent | ForEach-Object name) -join ", "
    Test-That "copied files arrive ($names)" ($names -eq "a b.gif, zażółć.gif")

    # Text is still text.
    $clipboard::SetText("only words")
    $sent = Send-Pasted $p
    Test-That "text arrives as text" ($sent.content -eq "only words" -and -not $sent.pictures)
    Get-Content (Join-Path $config "nerve.log") | Select-String "WARN|ERROR" | Select-Object -Last 20
    Stop-Process $p
} finally {
    Stop-Process $s
}

if ($failed) { throw "pictures don't work:`n$($failed -join "`n")" }
