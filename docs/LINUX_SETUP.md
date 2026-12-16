# Linux Setup (Ubuntu + Wayland)

This guide covers running RoALT on Ubuntu (24.04 LTS or newer) on a Wayland desktop, using the
[Sober](https://sober.vinegarhq.org/) Flatpak (`org.vinegarhq.Sober`) to run Roblox. It is written
with Intel laptops in mind (Mesa graphics, GNOME/Wayland), but works on other Ubuntu desktops too.

## 1. Install system packages

RoALT uses Tauri 2 (GTK 3 + WebKitGTK 4.1) and needs the usual Tauri build libraries:

```bash
sudo apt update
sudo apt install -y \
  build-essential pkg-config curl file \
  libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev \
  libssl-dev libxdo-dev patchelf
```

Optional helpers for window tiling and anti-AFK on X11/XWayland sessions:

```bash
# Window management helpers (work on X11 and XWayland)
sudo apt install -y wmctrl xdotool

# Optional: Wayland-native synthetic input (e.g. anti-AFK when XWayland input is not wanted)
sudo apt install -y ydotool
```

On Intel graphics the default Mesa drivers are enough; no proprietary driver is required. If the
WebKitGTK webview renders blank or flickers under Wayland, first try
`WEBKIT_DISABLE_DMABUF_RENDERER=1` (see Troubleshooting).

### Install Flatpak and Sober

```bash
sudo apt install -y flatpak
flatpak remote-add --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak install flathub org.vinegarhq.Sober
```

Run Sober once outside RoALT to make sure it starts and can download Roblox:

```bash
flatpak run org.vinegarhq.Sober
```

On GNOME, the tray icon needs the AppIndicator extension. Ubuntu enables it by default via the
`gnome-shell-extension-appindicator` package; if the tray icon is missing, check that
"AppIndicator and KStatusNotifierItem Support" is enabled in the Extensions app and re-login.

## 2. Build and run RoALT

Install Node 24 and Rust (stable, 1.95 or newer):

```bash
# Rust via rustup (if you don't already have it)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# Node 24 (nvm, nodesource, or your preferred method)
node --version   # v24.x
```

From the repository root:

```bash
npm ci

# Development: starts Vite and the Tauri window
npm run tauri dev
```

Production build:

```bash
npm run build
npm run tauri build
```

`bundle.active` is currently off in `src-tauri/tauri.conf.json`, so the release build produces the
binary at `src-tauri/target/release/roalt` rather than a `.deb`/AppImage. Run it directly:

```bash
./src-tauri/target/release/roalt
```

The same checks CI runs on Linux:

```bash
npm run build
cd src-tauri
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

RoALT stores its data under `$XDG_DATA_HOME/RoALT` (usually `~/.local/share/RoALT`). To use a
separate data directory, set `XDG_DATA_HOME` before starting RoALT.

## 3. Multi-instance Sober profiles

RoALT launches Roblox through the Sober Flatpak rather than a Windows Roblox installation. Each
account is started in its own Sober profile/process, with its own profile data directory, so two
instances do not share cookies, caches, or sign-in state and can run side by side:

- The first time an account is launched on Linux, its Sober window starts signed out. Sign in to
  that Roblox account once inside that window; the profile keeps the session for later launches.
- Launching the same account again reuses its profile; use different accounts for extra instances.
- Each instance shows up in RoALT's instance list with its own PID, window, performance metrics,
  and remote preview/control entry.
- If a launch fails, verify Sober is installed (`flatpak list | grep -i sober`) and starts on its
  own (`flatpak run org.vinegarhq.Sober`).

Keep one RoALT account per Sober profile. Do not point two RoALT accounts at the same profile
directory at the same time, or Sober will refuse or corrupt the shared profile.

## 4. Wayland notes

- **RoALT itself** runs natively on Wayland through GTK. GTK picks Wayland when `WAYLAND_DISPLAY`
  is set and falls back to XWayland otherwise. To force one backend:
  - Native Wayland: `GDK_BACKEND=wayland npm run tauri dev`
  - XWayland: `GDK_BACKEND=x11 npm run tauri dev`
- **Tray icon:** GNOME/Wayland requires the AppIndicator extension (above). Without it the app
  still runs, but the tray icon and its menu are hidden; use the main window instead.
- **Sober windows and tiling:** Wayland compositors do not let apps place windows arbitrarily.
  By default, RoALT lets Sober use its native video backend (Wayland on Wayland sessions,
  clearing any inherited `SDL_VIDEODRIVER` via `--unset-env=SDL_VIDEODRIVER`). Each account is
  isolated by running Flatpak with a per-account outer `HOME` under
  `~/.local/share/RoALT/sober-profiles/user-<id>` while keeping `FLATPAK_USER_DIR` pointed at the
  user's Flatpak installation.

  To opt into XWayland so `wmctrl` / `xdotool` tiling and Anti-AFK see Sober windows, start RoALT
  with `ROALT_SDL_VIDEODRIVER=x11`. RoALT then passes `--socket=x11 --nosocket=wayland` alongside
  `--env=SDL_VIDEODRIVER=x11` to `flatpak run`.

  Do **not** set `SDL_VIDEODRIVER=x11` via `flatpak override --user` alone: Sober's Flatpak manifest
  uses `fallback-x11`, which omits the X11 socket under Wayland and will crash `SDL_INIT_VIDEO`
  unless `--socket=x11 --nosocket=wayland` is also set. If you previously added that override,
  remove it:

  ```bash
  flatpak override --user --unset-env=SDL_VIDEODRIVER org.vinegarhq.Sober
  ```

  `wmctrl` and `xdotool` only see windows on X11/XWayland, so pair them with `ROALT_SDL_VIDEODRIVER=x11`
  (or an X11 session).
- **GNOME tiling:** Super+Left/Right/Up/Down and the Overview's tiling work without extra tools.
  For custom grids, install the GNOME "Tiling Assistant" extension. Fullscreen/edge-tile layouts
  for many Roblox clients are easier on XWayland (or with RoALT's tiling controls when running on
  XWayland).
- **Anti-AFK:** synthetic keyboard/mouse input is restricted on native Wayland. If RoALT's
  anti-AFK has no effect, either run RoALT with `GDK_BACKEND=x11 ROALT_SDL_VIDEODRIVER=x11` so
  `xdotool` can reach XWayland windows, or use `ydotool` on native Wayland.
- **Remote Dashboard:** when Wayland blocks local window management or input, RoALT's Remote
  Dashboard can preview and control instances from a phone/browser. See
  [REMOTE_DASHBOARD.md](REMOTE_DASHBOARD.md). Pairing and relay behavior are the same on Linux;
  capture/input depend on the platform backend and XWayland is the more predictable path.

## 5. Troubleshooting

- **"RoALT couldn't open its WebKitGTK window"** — install `libwebkit2gtk-4.1-dev` and make sure
  the app is started inside a graphical session (`WAYLAND_DISPLAY` or `DISPLAY` set).
- **Blank or black webview on Wayland/Intel** — try disabling WebKitGTK's DMA-BUF renderer:
  `WEBKIT_DISABLE_DMABUF_RENDERER=1 ./src-tauri/target/release/roalt`. As a second fallback try
  `WEBKIT_DISABLE_COMPOSITING_MODE=1`, or run RoALT with `GDK_BACKEND=x11`.
- **No tray icon** — enable the GNOME AppIndicator extension and re-login; check
  `gnome-extensions list | grep -i appindicator`.
- **Sober launch fails** — run `flatpak update org.vinegarhq.Sober` and test
  `flatpak run org.vinegarhq.Sober` manually. Make sure the Flatpak has permission to access the
  display/session (default Flathub permissions are sufficient).
- **No audio in instances** — check `pactl info` / PipeWire and that Flatpak audio access is
  enabled; `flatpak override --user --socket=pulseaudio org.vinegarhq.Sober` is normally inherited
  from the Sober manifest.
- **Clippy/test mismatch with CI** — run the exact CI commands in section 2; `--locked` must pass
  with the committed `src-tauri/Cargo.lock` unchanged.
