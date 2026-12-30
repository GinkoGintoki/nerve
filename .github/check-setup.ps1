# Installs the real app the way people do: somebody downloaded nerve.exe,
# starts it and presses "Install". Then starts it in every way there is, and
# removes it again, as Windows' settings do. For a computer that nobody is
# using, and without a Nerve: it takes the mouse, and installs for real.
#
#   .github/check-setup.ps1 -App nerve.exe
param(
    [Parameter(Mandatory)] [string] $App
)
$ErrorActionPreference = "Stop"

$folder = Join-Path ([IO.Path]::GetTempPath()) "nerve-setup-$PID"
New-Item -ItemType Directory $folder | Out-Null
$failed = @()

. (Join-Path $PSScriptRoot "real-window.ps1")

$place = Join-Path $env:LOCALAPPDATA "Programs\Nerve"
$installed = Join-Path $place "nerve.exe"
$settings = Join-Path $env:APPDATA "Nerve"
$entry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Nerve"
$shortcuts = "Programs", "Desktop" | ForEach-Object {
    Join-Path ([Environment]::GetFolderPath($_)) "Nerve.lnk"
}
if ((Test-Path $place) -or (Test-Path $entry) -or (Test-Path $settings)) { throw "Nerve is on this computer already" }

# Builds that aren't releases only ask because of this.
$env:NERVE_OFFER_INSTALL = "1"
Remove-Item Env:NERVE_CONFIG_DIR -ErrorAction SilentlyContinue
$download = Join-Path $folder "nerve-windows-x64.exe"
Copy-Item $App $download
Set-Content -Path $download -Stream Zone.Identifier -Value "[ZoneTransfer]", "ZoneId=3"
$version = ((& $download --version | Out-String).Trim() -split " ")[-1]

function Test-That($what, $is) {
    Write-Host "${what}: $is"
    if (-not $is) { $script:failed += $what }
}

function Wait-For($seconds, [scriptblock] $what) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt $seconds) {
        $found = & $what
        if ($found) { return $found }
        Start-Sleep -Milliseconds 200
    }
}

function Get-Open($path, $except = 0) {
    Get-Process | Where-Object { $_.Path -eq $path -and $_.Id -ne $except -and $_.MainWindowHandle -ne 0 }
}

function Start-Download {
    # Not through the shell, which would ask about a download first.
    Start-Process $download -PassThru -RedirectStandardError (Join-Path $folder "app.err")
}

# The button that stands out, wherever it is: the only broad thing in this
# color. An edge of the one in the window behind may be in the picture, too.
function Find-Accent($p) {
    $scale = [Win]::GetDpiForWindow($p.MainWindowHandle) / 96
    $button = Wait-For 20 {
        $r = Get-Place $p.MainWindowHandle
        $size = New-Object System.Drawing.Size ($r.R - $r.L), ($r.B - $r.T)
        $picture = New-Object System.Drawing.Bitmap $size.Width, $size.Height
        [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen($r.L, $r.T, 0, 0, $size)
        $rows = foreach ($y in 0..([int] ($size.Height / 6) - 1)) {
            $row = foreach ($x in 0..([int] ($size.Width / 12) - 1)) {
                $c = $picture.GetPixel($x * 6, $y * 6)
                if ([Math]::Abs($c.R - 0x8c) -lt 4 -and [Math]::Abs($c.G - 0xe5) -lt 4 -and [Math]::Abs($c.B - 0xd0) -lt 4) { $x * 6 }
            }
            # Twenty in a row, but for the words on it.
            if (@($row).Count -ge 20) {
                $x = $row | Measure-Object -Minimum -Maximum
                [pscustomobject]@{ X = ($x.Minimum + $x.Maximum) / 2; Y = $y * 6 }
            }
        }
        $picture.Dispose()
        if (@($rows).Count -ge 4) {
            $y = $rows.Y | Measure-Object -Minimum -Maximum
            @{ X = $rows[0].X / $scale; Y = ($y.Minimum + $y.Maximum) / 2 / $scale }
        }
    }
    if (-not $button) {
        Save-Window $p "smoke-setup-failed.png"
        throw "no button to press"
    }
    $button
}

function Show-Window($p) {
    Move-Mouse 5 5
    Start-Sleep -Seconds 2
    $p.Refresh()
    [void][Win]::SetForegroundWindow($p.MainWindowHandle)
    Start-Sleep -Milliseconds 500
}

# Starts what asks something, and waits for its window.
function Open-Question([scriptblock] $start) {
    # A button has another color with the mouse on it, and keeps that if the
    # window opens there and never sees the mouse move.
    Move-Mouse 5 5
    $p = & $start
    if (-not (Wait-For 30 { $p.Refresh(); $p.MainWindowHandle -ne 0 })) { throw "nothing asks" }
    Show-Window $p
    $p
}

# Presses "Install" in the download's window, and returns the Nerve that comes.
function Install-Nerve($picture) {
    $p = Open-Question { Start-Download }
    $button = Find-Accent $p
    if ($picture) { Save-Window $p $picture }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    Invoke-Click $p $button.X $button.Y
    $new = Wait-For 40 { Get-Open $installed }
    if (-not $new) {
        Save-Window $p "smoke-setup-failed.png"
        throw "no installed Nerve opens: $(Get-Content (Join-Path $settings "nerve.log") -Raw)"
    }
    Write-Host ("installed and open after {0:N1} s" -f $watch.Elapsed.TotalSeconds)
    Test-That "the download has ended" ($p.WaitForExit(5000))
    $new
}

function Get-Removal($name) {
    $text = (Get-ItemProperty $entry).$name
    if ($text -notmatch '^"([^"]+)" (.+)$') { throw "strange: $text" }
    @{ FilePath = $Matches[1]; ArgumentList = $Matches[2] }
}

function Test-Gone {
    Test-That "the program is gone" (Wait-For 20 { -not (Test-Path $place) })
    Test-That "its shortcuts are gone" (-not ($shortcuts | Where-Object { Test-Path $_ }))
    Test-That "it's no longer in the list of apps" (-not (Test-Path $entry))
}

Clear-Desktop
try {
    $nerve = Install-Nerve "smoke-setup.png"
    foreach ($shortcut in $shortcuts) {
        $target = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath
        Test-That "$(Split-Path (Split-Path $shortcut) -Leaf) has a shortcut" ($target -eq $installed)
    }
    $said = Get-ItemProperty $entry
    Test-That "the list of apps says Nerve $version" ($said.DisplayName -eq "Nerve" -and $said.DisplayVersion -eq $version)
    Test-That "Windows takes it for no download" (-not (Get-Item $installed -Stream Zone.Identifier -ErrorAction SilentlyContinue))
    Show-Window $nerve
    Save-Window $nerve "smoke-installed.png"

    # Whatever is started now leads to the Nerve that is open.
    foreach ($way in "the download", "the shortcut") {
        [void][Win]::ShowWindow($nerve.MainWindowHandle, 6)
        Start-Sleep -Seconds 1
        if ($way -eq "the download") {
            $again = Start-Download
            Test-That "$way ends by itself" ($again.WaitForExit(15000))
        } else {
            Invoke-Item $shortcuts[1]
        }
        $shown = Wait-For 10 { $r = Get-Place $nerve.MainWindowHandle; $r.L -gt -30000 }
        Start-Sleep -Seconds 1
        Test-That "$way shows the open Nerve" ([bool] $shown)
        Test-That "$way opens no second one" (@(Get-Process nerve*).Count -eq 1)
    }

    # Asked by Windows' settings, and thought better of it.
    $removal = Get-Removal UninstallString
    $asks = Open-Question { Start-Process @removal -PassThru }
    $button = Find-Accent $asks
    Save-Window $asks "smoke-remove.png"
    Invoke-Click $asks $button.X ($button.Y + 62)
    Test-That "'Keep it' closes the question" ($asks.WaitForExit(5000))
    Test-That "'Keep it' keeps it" ((Test-Path $installed) -and (Test-Path $entry) -and -not $nerve.HasExited)

    # Without a question, while it's open.
    Set-Content (Join-Path $settings "voice.json") "{}"
    $removal = Get-Removal QuietUninstallString
    $quiet = Start-Process @removal -PassThru -Wait
    Test-That "removing works while it's open" ($quiet.ExitCode -eq 0 -and $nerve.WaitForExit(5000))
    Test-Gone
    Test-That "the settings are kept" (Test-Path (Join-Path $settings "voice.json"))

    # Once more, and this time everything goes.
    $nerve = Install-Nerve
    $removal = Get-Removal UninstallString
    $notes = Join-Path $folder "remove.err"
    $asks = Open-Question { Start-Process @removal -PassThru -RedirectStandardError $notes }
    $button = Find-Accent $asks
    Invoke-Click $asks $button.X ($button.Y - 64)
    Start-Sleep -Milliseconds 500
    Save-Window $asks "smoke-remove-all.png"
    Invoke-Click $asks $button.X $button.Y
    $closed = $asks.WaitForExit(15000)
    if (-not $closed) {
        Write-Host "$([Win]::Receivers()); it should be process $($asks.Id)"
        Save-Window $asks "smoke-remove-failed.png"
        Get-Content $notes
    }
    Test-That "'Remove' closes both" ($closed -and $nerve.WaitForExit(5000))
    Test-Gone
    Test-That "the settings are gone, too" (-not (Test-Path $settings))
    Test-That "the download is still there" (Test-Path $download)
} finally {
    Get-Process nerve* | Stop-Process -Force
}

if ($failed) { throw "installing doesn't do what it should:`n$($failed -join "`n")" }
