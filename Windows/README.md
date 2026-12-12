# KVM Bridge for Windows

The Windows version of KVM Bridge, for 64-bit Windows 10 and 11. It works
together with the Linux version. What KVM Bridge does and how to use it is described in
the [main README](../README.md).

## Installing

Download `KVM Bridge_<version>_x64-setup.exe` from the
[latest release](https://github.com/ShehryarUsman007/KVMBridge/releases/latest)
and run it. The installer is not code-signed, so Windows may warn about an
unknown publisher; choose **More info → Run anyway** to continue.

The installer:

* installs KVM Bridge for all users (it asks for administrator rights);
* installs Microsoft Edge WebView2 if it is missing;
* adds a Windows Firewall rule that lets KVM Bridge receive connections from
  the local network only (UDP port 47800 for finding computers, TCP port
  47801 for connections). Uninstalling removes the rule again;
* lets KVM Bridge start its keyboard and mouse helper with admin rights,
  without asking, for the user who installs it (a scheduled task). See
  below. Uninstalling removes it again.

To update, run the newer installer. To uninstall, use **Settings → Apps**.

## Getting your keyboard and mouse back

Press **`Ctrl+Alt+Shift+Esc`** on this computer's keyboard. It always frees
the keyboard and mouse here, even while the rest of KVM Bridge is busy, and
on a computer whose keyboard and mouse are paused it switches KVM Bridge off
there. Input is also given back when Windows locks or shows a sign-in or
security screen, when the monitors change, and when KVM Bridge quits.

While another computer controls the screens, this computer's own keyboard
and mouse are paused; no extra setup is needed for that on Windows.

## Things to know

* Dragging files across a screen edge works both ways, whichever computer is
  in control.
* Windows keeps programs without admin rights away from windows of programs
  that run as administrator. So KVM Bridge's keyboard and mouse part runs in
  a small helper with admin rights, and those windows work from another
  computer too. The rest of KVM Bridge runs without them, because Windows
  blocks drag and drop between Explorer and a program with admin rights.
  The helper is set up for the user who installs KVM Bridge, if that user
  is an administrator; for anyone else, and for the plain `kvmbridge.exe`,
  KVM Bridge works without it, except in windows of programs running as
  administrator.
* No program can reach the UAC prompt ("Do you want to allow this app to
  make changes?"). Answer it with that computer's own keyboard and mouse;
  they always work there, also while another computer is in control.
* Settings, pairings and saved configs live in
  `%APPDATA%\kvmbridge\KVMBridge\config` (saved configs in its `configs`
  folder), logs in `%LOCALAPPDATA%\kvmbridge\KVMBridge\cache\logs`.

## Building from source

You need Rust (stable, MSVC), the Visual Studio Build Tools with the
"Desktop development with C++" workload, and Node.js 20 or newer.

The Windows app is built from this folder, but uses the engine and the
interface from the `Linux` folder, so install the packages of both:

```powershell
cd Linux;   npm ci
cd ..\Windows; npm ci
npx tauri dev     # run in development mode
npx tauri build   # installer in target\release\bundle\nsis
```

## Code

| Path                         | What                                                         |
|------------------------------|--------------------------------------------------------------|
| `crates/platform`            | Windows backends: keyboard and mouse hooks (sharing input and pausing it), `SendInput`, the input helper with admin rights, the clipboard, OLE drag and drop, monitors, keeping the computer awake |
| `src-tauri`                  | The desktop app. It reuses the commands, tray, logging, overlay and backup files of `Linux/src-tauri` |
| `src-tauri/windows/hooks.nsh` | The installer's firewall rule and input helper task          |

The engine (`Linux/crates/core`) and the interface (`Linux/ui`) are shared
with Linux, so both versions always speak the same protocol and carry the
same version number.
