# botchini-desktop

Native app for Windows, macOS and Linux that shares **one window**, with only that app's audio, or a
**whole screen** to your server's screens page on Botchini. No browser tab, no OBS, no installer:

- [Windows](https://github.com/lucapasquale/botchini-desktop/releases/latest/download/botchini-desktop.exe)
- [macOS](https://github.com/lucapasquale/botchini-desktop/releases/latest/download/botchini-desktop-macos.zip)
- [Linux](https://github.com/lucapasquale/botchini-desktop/releases/latest/download/botchini-desktop.AppImage)

Everything below is about Windows, except where it says otherwise. See [macOS](#macos) and
[Linux](#linux) for how they differ.

## Usage

1. Open `botchini-desktop.exe`, press **Log in with Discord** and pick your server in the
   browser. To switch servers, right-click the tray icon, **Log out**, and log in again.
2. Pick a window or a screen from the previews, a resolution (720p, 1080p or source) and a frame rate
   (15, 30 or 60 fps), and press **Start streaming**. It starts at 1080p and 60 fps, and
   remembers your choice in `settings.json` next to the app.
3. The stream ends when you press **Stop streaming**, quit the app, or close the
   shared window.

The stream is named after the game or app, like *Counter-Strike 2* or *Google Chrome*, never
after the window's title, which may be private.

When the server restarts, the app reconnects by itself for up to two minutes.

The app stays in the tray: click its icon to open the window, right-click it to stop the
stream, start with Windows, check for updates, log out or quit. Windows puts new icons behind the `^` arrow, drag it to
the taskbar to keep it visible.

The login is kept in `stream-key.txt` next to the app, and logging out deletes it.

The app updates itself from the latest GitHub release when it opens and every 6 hours, and
restarts into the tray once its window is closed and no stream or login is running. To
update right away, right-click the tray icon, **Check for updates**. The
previous version is kept as `botchini-desktop.old.exe`. Pass `--update-url off` to disable
it.

The app is not signed, so Windows SmartScreen asks the first time: *More info → Run
anyway*.

It also works from a terminal, where every option is listed by `--help`:

```powershell
.\botchini-desktop.exe --list-windows
.\botchini-desktop.exe --window "Minecraft" --resolution source --fps 30
.\botchini-desktop.exe --tray   # start without opening the window
.\botchini-desktop.exe --pattern --duration-secs 30   # test picture and beep
```

## Whole screen

The **Screens** tab shares a monitor, with the sound of every app except the Discord app, so
people in the call don't hear themselves. Discord in a browser isn't left out, and with two
Discord apps open there is no sound. The app's own window stays out of the picture.

## League of Legends

Pick the client or the game: the stream moves to the game when a match opens and back to the
client when it ends, sound included. If neither is open for a minute, the stream ends. Set
the game's window mode to **Borderless**. With **Source**, the stream has the monitor's
resolution.

## macOS

- macOS 13 or newer, Apple silicon or Intel. Window previews need macOS 14.
- Unzip it and move **Botchini Desktop** to **Applications**, or it can't update itself.
- The app isn't notarized, so macOS blocks it the first time: **System Settings → Privacy &
  Security → Open Anyway**.
- Allow it under **Privacy & Security → Screen Recording** when macOS asks, and reopen it.
- A shared window has its app's sound. A shared screen has every app's except Discord's.

## Linux

- x86-64 with glibc 2.39 or newer: Ubuntu 24.04, Debian 13, Fedora 40.
- PipeWire, and a desktop with a ScreenCast portal: GNOME, KDE Plasma, Hyprland, Sway.
- Run `chmod +x botchini-desktop.AppImage` once.
- The desktop asks which window or screen to share, so the app has no previews and can't tell
  which app it is. Pick the sound in the app: every app except Discord, one app, or none.

## macOS and Linux

- The video is encoded on the CPU, which may not reach 60 fps.
- There is no tray icon, no start at login and no League switching. Closing the window ends the
  stream.
- The app updates itself when it opens and every 6 hours, and asks to restart.
- The login, settings and log are in `~/Library/Application Support/Botchini Desktop` on macOS and
  `~/.config/botchini-desktop` on Linux.

## Limits

- Windows 10 2004 or newer. Windows 10 draws a yellow border around a captured window, so there
  the app captures the screen where the window is instead. Notifications, overlays and the
  Alt+Tab switcher show in the stream when they are on top of it, and the picture pauses while
  the window is minimized or behind another one. `--hide-border` does the same on Windows 11.
- Exclusive fullscreen games can't be captured, use borderless. A minimized window
  freezes on its last picture.
- The video is encoded on the GPU (NVIDIA, AMD or Intel), or on the CPU when that fails, which
  may not reach 60 fps. The window says which one is in use, and `--cpu` skips the GPU.
  Source is up to 4K.
  The resolution is set when the stream starts, and resizing the window letterboxes it.
- File Explorer windows are shared without sound: apps opened from the desktop belong
  to Explorer's process tree, so its audio would include Discord.

## How it works

```
window ─ Windows.Graphics.Capture ─▶ BGRA ─▶ I420 ─   GPU    ─▶ H.264 ─┐
app + children ─ WASAPI process loopback ─▶ PCM 48 kHz ─▶ Opus ────────┤
                                                                       ▼
                                            str0m ── WHIP + SRTP ──▶ Botchini room
```

| File | Role |
|---|---|
| `main.rs` | Command line, stream key storage |
| `ui.rs` | The app's window on Windows |
| `app.rs`, `app/` | The app's window on macOS and Linux |
| `macos.rs`, `linux.rs` | Window, screen and sound capture on macOS and Linux |
| `frames.rs` | Hands the newest picture to the encoder |
| `picker.rs`, `grid.rs` | Window previews and their layout |
| `colors.rs`, `theme.rs` | Colors, and fonts and buttons on Windows |
| `login.rs` | Discord login through the browser |
| `tray.rs` | Tray icon and menu, single instance, start with Windows |
| `update.rs` | Self-update |
| `session.rs` | Starts and stops the threads of one stream |
| `quality.rs` | Resolution, frame rate and highest bitrate |
| `bitrate.rs` | Lowers the bitrate when the upload can't keep up, and raises it back |
| `discord.rs` | Finds the Discord app, to leave its sound out of a shared screen |
| `league.rs` | Follows League from the client to the game and back |
| `capture.rs`, `loopback.rs` | Window list, window and screen video, app audio |
| `screen.rs` | Screen list and previews, and capture without the yellow border for Windows 10 |
| `image.rs`, `video.rs`, `audio.rs` | Conversion, H.264 and Opus encoding |
| `publisher.rs`, `whip.rs` | WebRTC connection and WHIP requests |
| `logger.rs`, `telemetry.rs` | Log file, logs and metrics sent to the server |
| `pattern.rs` | Test source |
| `mf.rs` | GPU encoding, through Media Foundation |

There is no fallback to the system's audio mix: if the app's audio can't be captured the
stream goes on without sound, and the window says so.

## Build

From macOS or Linux, with `cargo`, `cmake`, `nasm` and
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw/releases) on the `PATH`:

```sh
scripts/build-windows.sh   # writes dist/botchini-desktop.exe
cargo test
```

On macOS, with `cmake` and `nasm`, `scripts/build-macos.sh` writes `dist/botchini-desktop-macos.zip`. On
Linux, with `cmake`, `nasm`, `clang`, `libpipewire-0.3-dev` and `squashfs-tools`,
`scripts/build-linux.sh` writes `dist/botchini-desktop.AppImage`.

## Release

Merging to `main` publishes a release, which installed apps pick up by themselves. The patch
version goes up on each one. For a bigger step, set `version` in `Cargo.toml`.

Changes to only `.md` files or `.github/` don't release. To release by hand, run the
**Release** workflow on `main`.

Each release has the Windows, macOS and Linux files. Each pull request builds them too: download
them from the workflow run to test them.

## Telemetry

Logs always go to `botchini-desktop.log` next to the app. Once logged in, the app also sends
its logs, and its fps, bitrate, resolution, keyframe requests, skipped frames, packet loss and
delays while streaming, to the Botchini server every 15 seconds. The server adds your Discord name and server to them. Pass
`--telemetry-url off`, or set `BOTCHINI_TELEMETRY_URL=off`, to disable it.
