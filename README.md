# botchini-desktop

Native Windows app that shares **one window**, with only that app's audio, or a **whole screen** to your
server's screens page on Botchini. No browser tab, no OBS, no installer: a single
portable `.exe`.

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
| `ui.rs` | The app's window |
| `picker.rs`, `grid.rs` | Window previews and their layout |
| `theme.rs` | Colors, fonts and buttons |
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

## Release

Merging to `main` publishes a release, which installed apps pick up by themselves. The patch
version goes up on each one. For a bigger step, set `version` in `Cargo.toml`.

Changes to only `.md` files or `.github/` don't release. To release by hand, run the
**Release** workflow on `main`.

Each pull request builds the `.exe` too: download it from the workflow run to test it.

## Telemetry

Logs always go to `botchini-desktop.log` next to the app. Once logged in, the app also sends
its logs, and its fps, bitrate, resolution, keyframe requests, skipped frames, packet loss and
delays while streaming, to the Botchini server every 15 seconds. The server adds your Discord name and server to them. Pass
`--telemetry-url off`, or set `BOTCHINI_TELEMETRY_URL=off`, to disable it.
