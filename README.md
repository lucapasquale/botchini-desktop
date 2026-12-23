# botchini-desktop

Native Windows app that shares **one window**, with only that app's audio, to your
server's screens page on Botchini. No browser tab, no OBS, no installer: a single
portable `.exe`.

## Usage

1. Open `botchini-desktop.exe`, press **Log in with Discord** and pick your server in the
   browser. To switch servers, right-click the tray icon, **Log out**, and log in again.
2. Pick a window from the previews and press **Start streaming**.
3. The stream ends when you press **Stop streaming**, quit the app, or close the
   shared window.

The app stays in the tray: click its icon to open the window, right-click it to stop the
stream, start with Windows, log out or quit. Windows puts new icons behind the `^` arrow, drag it to
the taskbar to keep it visible.

The login is kept in `stream-key.txt` next to the app, and logging out deletes it.

The app updates itself from the latest GitHub release when it opens and every 6 hours, and
restarts into the tray once its window is closed and no stream or login is running. The
previous version is kept as `botchini-desktop.old.exe`. Pass `--update-url off` to disable
it.

The app is not signed, so Windows SmartScreen asks the first time: *More info → Run
anyway*.

It also works from a terminal, where every option is listed by `--help`:

```powershell
.\botchini-desktop.exe --list-windows
.\botchini-desktop.exe --window "Minecraft"
.\botchini-desktop.exe --tray   # start without opening the window
.\botchini-desktop.exe --pattern --duration-secs 30   # test picture and beep
```

## League of Legends

Pick the client or the game: the stream moves to the game when a match opens and back to the
client when it ends, sound included. If neither is open for a minute, the stream ends. Set
the game's window mode to **Borderless**.

## Limits

- Windows 10 2004 or newer. The yellow capture border can only be hidden on Windows 11.
- Exclusive fullscreen games can't be captured, use borderless. A minimized window
  freezes on its last picture.
- The video is up to 1080p at 30 fps (`--fps 60` is available), encoded on the CPU. The
  resolution is set when the stream starts, and resizing the window letterboxes it.
- File Explorer windows are shared without sound: apps opened from the desktop belong
  to Explorer's process tree, so its audio would include Discord.

## How it works

```
window ─ Windows.Graphics.Capture ─▶ BGRA ─▶ I420 ─ openh264 ─▶ H.264 ─┐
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
| `league.rs` | Follows League from the client to the game and back |
| `capture.rs`, `loopback.rs` | Window list, window video, app audio |
| `image.rs`, `video.rs`, `audio.rs` | Conversion, H.264 and Opus encoding |
| `publisher.rs`, `whip.rs` | WebRTC connection and WHIP requests |
| `pattern.rs` | Test source |
| `mf.rs` | Media Foundation encoder, experimental (`--media-foundation`) |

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

## Not done yet

- Hardware encoding (NVENC, QuickSync, AMF)

## Observability

On by default (production endpoints baked in; CLI/env still override):

- **Logs**: LoggerJSON on stderr **and** `botchini-desktop.log` next to
  the exe, plus Loki push every 5 s / 100 lines to
  `https://grafana-alloy.luca.codes` (`service="botchini-desktop"`).
  Override with `--loki-endpoint` / `BOTCHINI_LOKI_ENDPOINT`; `off`
  disables shipping (file + stderr only) for local runs.
- **Metrics**: Prometheus remote-write every 15 s to
  `https://prometheus.luca.codes/api/v1/write`
  (`botchini_desktop_streaming`, `frames_sent_total`,
  `keyframe_requests_total`, `fps`, `bitrate_kbps`, `uptime_seconds`).
  Override with `--prom-endpoint` / `BOTCHINI_PROM_ENDPOINT`; `off`
  disables it.
- Cloudflare Access headers come from
  `OTEL_EXPORTER_OTLP_CLIENT_ID` / `OTEL_EXPORTER_OTLP_CLIENT_SECRET`
  in the environment — same credential pair the botchini server uses.
  Without them the pushes are rejected by Cloudflare and only the local
  file/stderr record remains.
