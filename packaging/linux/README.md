# Linux packaging

| Artifact | Contents |
|---|---|
| `mvid-<ver>.mumble_plugin` | `linux/x64/libmvid_plugin.so` and/or `linux/arm64/libmvid_plugin.so` (plus the other OSes) |
| `mvid-app-<ver>-<arch>.AppImage` | The companion app (recommended) |
| `mvid-app_<ver>_<arch>.deb` | Optional, via `cargo deb` |

## Build dependencies (Debian/Ubuntu)

`mvid-app` links the prebuilt libwebrtc from LiveKit's `webrtc-sys`. That needs
clang 21 or newer to build the C++ glue: Ubuntu 24.04 ships clang 18, so use an
LLVM release tarball or apt.llvm.org. It also needs these packages. The list
follows the CI of livekit/rust-sdks:

```sh
sudo apt-get install -y build-essential pkg-config lld libssl-dev libasound2-dev \
  libx11-dev libxext-dev libxfixes-dev libxdamage-dev libxrandr-dev libxcomposite-dev \
  libgl1-mesa-dev libdrm-dev libgbm-dev libglib2.0-dev libva-dev \
  libpipewire-0.3-dev libclang-dev
```

- `libpipewire-0.3-dev` and `libglib2.0-dev` are for Wayland screen capture
  through the xdg-desktop-portal / PipeWire path (`glib-main-loop` feature).
- `libclang-dev` is for `bindgen` in nokhwa's V4L2 bindings (camera). The
  plugin needs no libclang: its bindings are committed.
- Camera capture (`nokhwa`, V4L2 backend) needs no extra development packages.

## Plugin

```sh
scripts/build-plugin.sh                          # host arch -> dist/plugin/linux-<arch>/
scripts/build-plugin.sh --target aarch64-unknown-linux-gnu   # cross, if set up
scripts/package-plugin.sh
```

Users install the bundle from Mumble (Settings > Plugins > Install plugin, or by
opening the `.mumble_plugin` file). Mumble copies the library to
`~/.local/share/Mumble/Mumble/Plugins/`. Distribution builds of Mumble are
usually built against the system Qt but load plugins the same way.

## AppImage (recommended for the app)

1. Build: `cargo build -p mvid-app --release`.
2. Create an AppDir:

   ```
   AppDir/
     AppRun -> usr/bin/mvid-app
     mvid-app.desktop          (packaging/linux/mvid-app.desktop)
     mvid.png                  (256x256 icon)
     usr/bin/mvid-app
     usr/share/applications/mvid-app.desktop
     usr/share/icons/hicolor/256x256/apps/mvid.png
     usr/share/doc/mvid/{LICENSE,THIRD_PARTY_NOTICES.md,LICENSE-libwebrtc.md}
                               (scripts/stage-notices.sh --app AppDir/usr/share/doc/mvid)
   ```

3. Bundle the shared libraries with `linuxdeploy --appdir AppDir --output appimage`.
   Do **not** bundle `libGL`, `libEGL`, `libgbm`, `libdrm`, `libva` or
   `libpipewire`. They must match the host's GPU driver and PipeWire daemon,
   and linuxdeploy's default excludelist already skips most of them.
4. Optional: the AppImage cannot register the `mvid://` scheme by itself. Either use
   `appimaged` / AppImageLauncher, or have `mvid-app --register-url-handler`
   (to be implemented in mvid-app) write
   `~/.local/share/applications/mvid-app.desktop` with `Exec=<path to AppImage> %u`
   and run:

   ```sh
   xdg-mime default mvid-app.desktop x-scheme-handler/mvid
   update-desktop-database ~/.local/share/applications
   ```

Users normally start the app themselves (application menu, or running the
AppImage). Started without arguments, it finds the running plugin through the
plugin's discovery file (`$XDG_RUNTIME_DIR/mvid/<socket name>.url`, else
`~/.cache/mvid/run/`; see `docs/PROTOCOL.md`). The plugin posts no `mvid://`
links (Mumble shows plugin chat-log lines as plain text), so the scheme
handler above is not needed for normal use. Only when Mumble runs with
`MVID_AUTOSTART=1` does the plugin start the app itself: it then
looks for `mvid-app` on `PATH` and in `~/.local/bin/`, and
`MVID_APP=/path/to/mvid-app` in Mumble's environment overrides this. If you
use an AppImage, the simplest setup is a symlink:
`ln -s ~/Applications/mvid-app-x86_64.AppImage ~/.local/bin/mvid-app`.

## .deb / .rpm

`cargo deb -p mvid-app` and `cargo generate-rpm` work once the metadata
(`[package.metadata.deb]`) is added to `crates/mvid-app/Cargo.toml`. Install the
`.desktop` file to `/usr/share/applications/`. The package's postinst triggers
then update the MIME cache, which registers the `x-scheme-handler/mvid` handler
(optional, see above).

## Wayland notes

- Screen sharing goes through the xdg-desktop-portal ScreenCast interface, so
  the compositor shows its own picker. The portal backend must be installed:
  `xdg-desktop-portal-gnome`, `-kde`, `-wlr` or `-hyprland`.
- Under X11, libwebrtc's X11 capturer is used directly.
