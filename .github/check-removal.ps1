# Version 0.2.7 could install itself on Windows. Puts the app where that one
# did, and removes it as Windows' settings do. For a computer without a Nerve
# that nobody is using: it closes every Nerve there is.
#
#   .github/check-removal.ps1 -App nerve.exe
param(
    [Parameter(Mandatory)] [string] $App
)
$ErrorActionPreference = "Stop"

$place = Join-Path $env:LOCALAPPDATA "Programs\Nerve"
$installed = Join-Path $place "nerve.exe"
$settings = Join-Path $env:APPDATA "Nerve"
$entry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Nerve"
$shortcuts = "Programs", "Desktop" | ForEach-Object {
    Join-Path ([Environment]::GetFolderPath($_)) "Nerve.lnk"
}
if ((Test-Path $place) -or (Test-Path $entry) -or (Test-Path $settings)) { throw "Nerve is on this computer already" }

$failed = @()
function Test-That($what, $is) {
    Write-Host "${what}: $is"
    if (-not $is) { $script:failed += $what }
}

# A download that somebody starts like this has nothing to remove.
$alone = Join-Path ([IO.Path]::GetTempPath()) "nerve-removal-$PID"
New-Item -ItemType Directory $alone, $place, $settings | Out-Null
$download = Join-Path $alone "nerve.exe"
Copy-Item $App $download
Copy-Item $App $installed
Set-Content (Join-Path $settings "voice.json") "{}"
foreach ($at in $shortcuts) {
    $shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($at)
    $shortcut.TargetPath = $installed
    $shortcut.Save()
}
# The list itself may be missing, too, as long as nobody is in it.
New-Item $entry -Force | Out-Null
Set-ItemProperty $entry DisplayName "Nerve"
Set-ItemProperty $entry UninstallString "`"$installed`" --uninstall"

try {
    $p = Start-Process $download "--uninstall" -PassThru -Wait
    Test-That "a download removes nothing" ($p.ExitCode -ne 0 -and (Test-Path $download) -and (Test-Path $installed) -and (Test-Path $entry))

    $open = Start-Process $installed -PassThru
    foreach ($try in 1..60) {
        Start-Sleep -Milliseconds 500
        $open.Refresh()
        if ($open.MainWindowHandle -ne 0) { break }
    }
    Test-That "it's open" ($open.MainWindowHandle -ne 0)
    if ((Get-ItemProperty $entry).UninstallString -notmatch '^"([^"]+)" (.+)$') { throw "strange entry" }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process $Matches[1] $Matches[2] -PassThru -Wait
    Test-That "removing it works while it's open" ($p.ExitCode -eq 0 -and $open.WaitForExit(1000))
    while ((Test-Path $place) -and $watch.Elapsed.TotalSeconds -lt 20) { Start-Sleep -Milliseconds 200 }
    Write-Host ("after {0:N1} s" -f $watch.Elapsed.TotalSeconds)
    Test-That "the program is gone" (-not (Test-Path $place))
    Test-That "its shortcuts are gone" (-not ($shortcuts | Where-Object { Test-Path $_ }))
    Test-That "it's no longer in the list of apps" (-not (Test-Path $entry))
    Test-That "the settings are kept" (Test-Path (Join-Path $settings "voice.json"))
} finally {
    Get-Process nerve* | Stop-Process -Force
}

if ($failed) { throw "removing doesn't do what it should:`n$($failed -join "`n")" }
