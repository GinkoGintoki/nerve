# Looks into nerve.exe for what Windows reads out of it: the icon in all its
# sizes, and the manifest. Reads the file, starts nothing.
#
#   .github/check-icon.ps1 -App nerve.exe
param([Parameter(Mandatory)] [string] $App)
$ErrorActionPreference = "Stop"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Resource {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr LoadLibraryExW(string path, IntPtr none, uint flags);
    [DllImport("kernel32.dll")] static extern IntPtr FindResourceW(IntPtr file, IntPtr name, IntPtr type);
    [DllImport("kernel32.dll")] static extern IntPtr LoadResource(IntPtr file, IntPtr found);
    [DllImport("kernel32.dll")] static extern IntPtr LockResource(IntPtr loaded);
    [DllImport("kernel32.dll")] static extern int SizeofResource(IntPtr file, IntPtr found);
    public static byte[] Read(string path, int name, int type) {
        var file = LoadLibraryExW(path, IntPtr.Zero, 2); // as data
        if (file == IntPtr.Zero) throw new Exception("can't open " + path);
        var found = FindResourceW(file, (IntPtr)name, (IntPtr)type);
        if (found == IntPtr.Zero) return new byte[0];
        var bytes = new byte[SizeofResource(file, found)];
        Marshal.Copy(LockResource(LoadResource(file, found)), bytes, 0, bytes.Length);
        return bytes;
    }
}
"@
$path = (Resolve-Path $App).Path
$failed = @()

# A list of the icon's pictures, 14 bytes each, after 6 bytes.
$group = [Resource]::Read($path, 1, 14)
$sizes = for ($at = 6; $at -lt $group.Length; $at += 14) { if ($group[$at]) { $group[$at] } else { 256 } }
"icon: $sizes"
foreach ($size in 16, 20, 24, 32, 40, 48, 64, 256) {
    if ($size -notin $sizes) { $failed += "no icon of $size pixels" }
}

$manifest = [Text.Encoding]::UTF8.GetString([Resource]::Read($path, 1, 24))
# Windows 10 and 11: decides how screens are captured. Per monitor: sharp text.
foreach ($words in "8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a", "PerMonitorV2") {
    if ($manifest -notmatch $words) { $failed += "the manifest lacks $words" }
}

if ($failed) { throw ($failed -join "; ") }
"icon and manifest are in $App"
