# botchini-desktop

Native Windows publisher for Botchini screens. Captures **one window**
(video + that app's audio only) and publishes it to your guild's screens
page over WHIP — no browser tab needed, no OBS, no installer. One portable
`.exe`: copy it anywhere and double-click.

> **Status: spike (steps 1–2).** The WHIP publisher and the synthetic test
> pattern work today; real window capture (`--window`) and per-app audio
> (WASAPI process loopback) land in the next milestones. See
> [Roadmap](#roadmap).

## What it does

```
window ─WGC/D3D11─▶ GPU texture ─Media Foundation HW (NVENC/QSV/AMF)─▶ H.264 ─┐
app+children ─WASAPI process loopback─▶ PCM 48 kHz ─Opus──────────────────────┤
                                                                                ▼
Tray (GPUI) ── pick guild + window ──▶ str0m (WHIP) ──UDP/SRTP──▶ Botchini room
window closed ─▶ DELETE whip ─▶ stream ends automatically
```

- **Audio from the chosen app only** (process loopback, whole process
  tree). The user's Discord is **never** retransmitted — there is no
  system-mix capture path in this app.
- **Idle ~0%**: no background polling. While not publishing, the process
  just sleeps in the tray (icon, no window); capture/audio/encoder only
  exist during the session.
- **Hardware encode**: Media Foundation picks NVENC/QSV/AMF on its own;
  input is the capture's own D3D11 texture (GPU→GPU zero copy).

## Build

Requires Rust ≥ 1.89 (MSVC toolchain on Windows):

```powershell
cargo build --release                        # publisher (pattern) + tray
cargo build --release --features capture     # + real WGC window capture
```

The binary lands at `target\release\botchini-desktop.exe`. No installer,
no admin, no extra runtime.

## Usage (spike)

> **Run it from a terminal, not by double-click.** The exe is a console
> app: double-clicking it launches with no `--whip-url` and no visible
> console, so it exits instantly and silently. Open PowerShell/Terminal
> in the exe's folder and run the commands below. Every run also writes
> `botchini-desktop.log` next to the exe and (by default) ships logs to
> Loki and metrics to Prometheus — see [Observability](#observability).

1. On the server page (`/screens/<guild_id>`), **From OBS** tab, create your
   stream key (it is shown only once).
2. Save it to `stream-key.txt` next to the `.exe` (or use `--stream-key` /
   `BOTCHINI_STREAM_KEY`).
3. Publish the test pattern (shows up on the page as an OBS share):

```powershell
.\botchini-desktop.exe --whip-url https://YOUR_HOST/api/whip
```

4. Capture a real window by title (requires a `--features capture` build):

```powershell
.\botchini-desktop.exe --whip-url https://YOUR_HOST/api/whip --window "Minecraft"
.\botchini-desktop.exe --list-windows   # enumerate capturable windows
```

`--duration-secs N` stops on its own after N seconds; Ctrl-C also issues
the WHIP session `DELETE` on the server.

## Roadmap

- [x] **Spike 1–2**: WHIP publisher (str0m) publishing a synthetic H.264
  pattern with a stream key; WGC enumeration/capture compiling behind
  `--features capture`.
- [ ] **M2**: Media Foundation hardware encoder (frame→Annex B, PLI forces
  keyframe) over real WGC frames.
- [ ] **M3**: per-app audio via WASAPI process loopback → Opus; the window's
  `on_closed` ends the session.
- [ ] **M4**: GPUI tray UI (Discord login via browser + deep link, guild/window
  picker, `Ctrl+Shift+B` shortcut), token in the Credential Manager.

## Notes

- **Exclusive** fullscreen is not captured by Windows Graphics Capture
  (Windows limitation, same as Discord/OBS) — use *borderless*.
- Minimum: Windows 10 1903+ (WGC by handle); per-app audio requires
  Windows 11 (build 20348+) with a system-loopback fallback.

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
