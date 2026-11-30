# Windows packaging

Two things ship for Windows:

| Artifact | What it is | Built by |
|---|---|---|
| `mvid-<ver>.mumble_plugin` | The Mumble plugin (`windows/x64/mvid_plugin.dll` inside a bundle that also covers the other OSes) | `scripts/build-plugin.sh` + `scripts/package-plugin.sh` (Git Bash) |
| `mvid-app-<ver>-setup.exe` | The companion app installer | Inno Setup 6 with `packaging/windows/mvid-app.iss` |

## Building

Prerequisites: the Rust MSVC toolchain (`x86_64-pc-windows-msvc`), Visual Studio
2022 Build Tools (C++ workload), LLVM (set `LIBCLANG_PATH=C:\Program Files\LLVM\bin` if a
`bindgen` build script cannot find libclang), Git for Windows
(provides bash and the other tools the scripts need), and [Inno Setup 6](https://jrsoftware.org/isinfo.php).

```bat
:: plugin
bash scripts/build-plugin.sh
bash scripts/package-plugin.sh

:: app (the first build downloads the prebuilt libwebrtc, ~200 MB)
cargo build -p mvid-app --release
bash scripts/stage-notices.sh --app dist/notices
iscc /DAppVersion=0.1.0 /DSourceDir=..\..\target\release packaging\windows\mvid-app.iss
```

The Mumble plugin's library name is fixed (`mvid_plugin.dll`, no version) so
that a new bundle replaces the old library.

## What the installer does

- Installs per user by default (no admin prompt) to
  `%LOCALAPPDATA%\Programs\mvid\mvid-app.exe`. An all-users install
  (`Program Files`) can be chosen in the privileges dialog.
- Registers the `mvid://` URL scheme:

  ```
  HKCU\Software\Classes\mvid
      (Default)      = "URL:mvid Protocol"
      URL Protocol   = ""
  HKCU\Software\Classes\mvid\shell\open\command
      (Default)      = "C:\...\mvid-app.exe" "%1"
  ```

  `mvid-app` accepts a single `mvid://open?...` / `mvid://watch?...` argument
  (see `docs/PROTOCOL.md`, "Launching the app").
- Writes `HKCU\Software\mvid\AppPath` as an install location hint. The Mumble
  plugin itself checks `%LOCALAPPDATA%\Programs\mvid\mvid-app.exe` and
  `%ProgramFiles%\mvid\mvid-app.exe`, or `MVID_APP` if that is set. Keep the
  default directory name `mvid`.
- Does not autostart anything. The user starts the app from the Start menu,
  and it finds the running plugin through the plugin's discovery file
  (`%LOCALAPPDATA%\mvid\run\<socket name>.url`, see `docs/PROTOCOL.md`). The
  plugin starts the app itself only when Mumble runs with `MVID_AUTOSTART=1`.
  The plugin does not post `mvid://` links (Mumble shows plugin chat-log lines
  as plain text), so the scheme above is only a convenience for scripts and
  shortcuts.

## Updates from inside mvid

The app's updater (Settings → Updates, or the bar in its window) downloads
`mvid-app-<ver>-setup.exe`, checks it against the release's `SHA256SUMS`,
and runs it after mvid has quit:

```
mvid-app-<ver>-setup.exe /SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS
    /CURRENTUSER|/ALLUSERS "/DIR=<current install folder>" /MVIDRELAUNCH=1
```

The privilege mode and folder match the current installation (all-users
when it is under `Program Files`), so Inno upgrades it in place; an
all-users upgrade shows the UAC prompt. `/MVIDRELAUNCH=1` is mvid's own
switch: the `[Run]` entry starts mvid again only when it is given (a normal
or admin silent install does not start the app). `CloseApplications=yes` /
`RestartApplications=no` let Restart Manager close a copy that is still
running without restarting it twice. A copy without `unins000.exe` next to
it (the portable zip) is not updated in place; it gets a link to the release
page. This has to be tried on a real Windows machine before a release that
relies on it.

## Still to do before a public release

- **Code signing.** Unsigned executables trigger SmartScreen warnings. Use an
  OV/EV certificate or Azure Trusted Signing, and set `SignTool=` in the `.iss`
  file to sign both `mvid-app.exe` and the installer.
- **Icon.** Add `SetupIconFile=` and an `.ico` embedded in `mvid-app.exe`
  (for example with `winres` in `mvid-app`'s `build.rs`).
- **MSI.** If an MSI is required (Group Policy deployment), port the same
  registry keys to a WiX v4 `.wxs` file. They map one to one onto
  `<RegistryKey Root="HKCU" Key="Software\Classes\mvid">` elements.
- **Firewall.** WebRTC uses outbound UDP and TCP only. In P2P mode, inbound host
  candidates may make Windows Defender Firewall show a prompt on first use.
  Allowing it on private networks is enough.
