# Installs NurVoice for the current user, without administrator rights:
#   - copies the programs to %LOCALAPPDATA%\Programs\NurVoice
#   - Start menu shortcut NurVoice.lnk with the AppUserModelID NurRobin.NurVoice
#     (notifications show under NurVoice only with it)
#   - starts the service with Windows (HKCU Run value NurVoice)
#   - entry under Settings > Apps, which runs uninstall.ps1
# Run from the unpacked zip:
#   powershell -ExecutionPolicy Bypass -File .\install.ps1
[CmdletBinding()]
param(
    # do not start the service and the app at the end
    [switch]$NoStart
)
$ErrorActionPreference = 'Stop'

$AppId = 'NurRobin.NurVoice'
$Src = $PSScriptRoot
$Dest = Join-Path $env:LOCALAPPDATA 'Programs\NurVoice'
$Shortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\NurVoice.lnk'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\NurVoice'

foreach ($exe in 'nurvoiced.exe', 'nurvoice-asr.exe', 'nurvoice-ui.exe') {
    if (-not (Test-Path (Join-Path $Src $exe))) { throw "$exe is missing next to install.ps1" }
}

# An older version has to stop first, or its files stay locked.
$ctl = Join-Path $Dest 'nurvoicectl.exe'
# Windows PowerShell 5.1 turns stderr of a program into an error, which
# $ErrorActionPreference = 'Stop' makes fatal: a stopped daemon is fine here.
if (Test-Path $ctl) { try { & $ctl shutdown 2>$null | Out-Null } catch {} }
Get-Process -Name 'nurvoiced', 'nurvoice-ui', 'nurvoice-asr', 'nurvoice-asr-vulkan' -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith($Dest, [StringComparison]::OrdinalIgnoreCase) } |
    Stop-Process -Force
Start-Sleep -Milliseconds 500

New-Item -ItemType Directory -Force -Path $Dest | Out-Null
Get-ChildItem -Path $Src -File | Where-Object { $_.Name -ne 'install.ps1' } |
    Copy-Item -Destination $Dest -Force
# The zip came from the internet; the copies need no SmartScreen prompt each start.
Get-ChildItem -Path $Dest -File | Unblock-File

# Start menu shortcut with AppUserModelID: WScript.Shell cannot set the
# property, so IShellLinkW and IPropertyStore are used directly.
if (-not ('NurVoice.Lnk' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace NurVoice {
  [ComImport, Guid("000214F9-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IShellLinkW {
    void GetPath(IntPtr pszFile, int cch, IntPtr pfd, uint fFlags);
    void GetIDList(out IntPtr ppidl);
    void SetIDList(IntPtr pidl);
    void GetDescription(IntPtr pszName, int cch);
    void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string pszName);
    void GetWorkingDirectory(IntPtr pszDir, int cch);
    void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string pszDir);
    void GetArguments(IntPtr pszArgs, int cch);
    void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string pszArgs);
    void GetHotkey(out short pwHotkey);
    void SetHotkey(short wHotkey);
    void GetShowCmd(out int piShowCmd);
    void SetShowCmd(int iShowCmd);
    void GetIconLocation(IntPtr pszIconPath, int cch, out int piIcon);
    void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string pszIconPath, int iIcon);
    void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string pszPathRel, uint dwReserved);
    void Resolve(IntPtr hwnd, uint fFlags);
    void SetPath([MarshalAs(UnmanagedType.LPWStr)] string pszFile);
  }
  [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IPropertyStore {
    void GetCount(out uint cProps);
    void GetAt(uint iProp, out PropertyKey pkey);
    void GetValue(ref PropertyKey key, IntPtr pv);
    void SetValue(ref PropertyKey key, PropVariant pv);
    void Commit();
  }
  [ComImport, Guid("0000010b-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IPersistFile {
    void GetClassID(out Guid pClassID);
    [PreserveSig] int IsDirty();
    void Load([MarshalAs(UnmanagedType.LPWStr)] string pszFileName, uint dwMode);
    void Save([MarshalAs(UnmanagedType.LPWStr)] string pszFileName, bool fRemember);
    void SaveCompleted([MarshalAs(UnmanagedType.LPWStr)] string pszFileName);
    void GetCurFile(out IntPtr ppszFileName);
  }
  [StructLayout(LayoutKind.Sequential, Pack = 4)]
  public struct PropertyKey { public Guid fmtid; public uint pid; }
  [StructLayout(LayoutKind.Sequential)]
  public class PropVariant {
    public ushort vt; ushort r1, r2, r3; public IntPtr p; IntPtr p2;
    public PropVariant(string s) { vt = 31; p = Marshal.StringToCoTaskMemUni(s); }
  }
  [ComImport, Guid("00021401-0000-0000-C000-000000000046")]
  class CShellLink {}
  public static class Lnk {
    public static void Create(string lnk, string target, string workdir, string appId) {
      var link = (IShellLinkW)new CShellLink();
      link.SetPath(target);
      link.SetWorkingDirectory(workdir);
      link.SetIconLocation(target, 0);
      var key = new PropertyKey { fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), pid = 5 };
      var store = (IPropertyStore)link;
      store.SetValue(ref key, new PropVariant(appId));
      store.Commit();
      ((IPersistFile)link).Save(lnk, true);
    }
  }
}
'@
}
New-Item -ItemType Directory -Force -Path (Split-Path $Shortcut) | Out-Null
[NurVoice.Lnk]::Create($Shortcut, (Join-Path $Dest 'nurvoice-ui.exe'), $Dest, $AppId)

# Autostart: the quoted path, as the app's own autostart switch writes it.
$daemon = Join-Path $Dest 'nurvoiced.exe'
Set-ItemProperty -Path $RunKey -Name 'NurVoice' -Value ('"{0}"' -f $daemon)

$versionFile = Join-Path $Src 'VERSION'
$version = if (Test-Path $versionFile) { (Get-Content $versionFile -Raw).Trim() } else { $null }
New-Item -Path $UninstallKey -Force | Out-Null
$uninstall = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f (Join-Path $Dest 'uninstall.ps1')
$props = @{
    DisplayName     = 'NurVoice'
    DisplayIcon     = (Join-Path $Dest 'nurvoice-ui.exe')
    InstallLocation = $Dest
    UninstallString = $uninstall
    Publisher       = 'NurVoice'
    NoModify        = 1
    NoRepair        = 1
}
if ($version) { $props.DisplayVersion = $version }
foreach ($k in $props.Keys) { Set-ItemProperty -Path $UninstallKey -Name $k -Value $props[$k] }

Write-Host "NurVoice installed in $Dest"
if (-not $NoStart) {
    Start-Process -FilePath $daemon
    Start-Process -FilePath (Join-Path $Dest 'nurvoice-ui.exe')
}
