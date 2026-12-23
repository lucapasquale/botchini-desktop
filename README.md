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
window ─WGC/D3D11─▶ textura GPU ─Media Foundation HW (NVENC/QSV/AMF)─▶ H.264 ─┐
app+filhos ─WASAPI process loopback─▶ PCM 48 kHz ─Opus────────────────────────┤
                                                                              ▼
Tray (GPUI) ── escolhe guild + janela ──▶ str0m (WHIP) ──UDP/SRTP──▶ Botchini room
janela fechou ─▶ DELETE whip ─▶ transmissão encerra sozinha
```

- **Áudio só do app escolhido** (process loopback, árvore de processos
  inteira). O Discord do usuário **nunca** é retransmitido — não há caminho
  de captura do mix do sistema neste app.
- **Idle ~0%**: nada de polling de fundo. Sem transmitir, o processo só
  dorme na bandeja (ícone, sem janela); captura/áudio/encoder só existem
  durante a sessão.
- **Encode hardware**: Media Foundation escolhe NVENC/QSV/AMF sozinho,
  entrada é a própria textura D3D11 da captura (zero-copy GPU→GPU).

## Build

Requer Rust ≥ 1.89 (toolchain MSVC no Windows):

```powershell
cargo build --release            # publisher (pattern) + tray
cargo build --release --features capture   # + real WGC window capture
```

O binário sai em `target\release\botchini-desktop.exe`. Sem instalador,
sem admin, sem runtime extra.

## Uso (spike)

1. Na página do servidor (`/screens/<guild_id>`), aba **From OBS**, crie sua
   stream key (ela aparece uma única vez).
2. Salve-o em `stream-key.txt` ao lado do `.exe` (ou use `--stream-key` /
   `BOTCHINI_STREAM_KEY`).
3. Publique o padrão de teste (aparece na página como share do OBS):

```powershell
.\botchini-desktop.exe --whip-url https://SEU_HOST/api/whip
```

4. Capture uma janela real pelo título (requer build com `--features capture`):

```powershell
.\botchini-desktop.exe --whip-url https://SEU_HOST/api/whip --window "Minecraft"
.\botchini-desktop.exe --list-windows   # enumera janelas capturáveis
```

`--duration-secs N` encerra sozinho depois de N segundos; Ctrl-C também
faz `DELETE` da sessão WHIP no servidor.

## Roadmap

- [x] **Spike 1–2**: publisher WHIP (str0m) publicando padrão sintético H.264
  com stream key; enumeração/captura WGC compilando atrás de `--features capture`.
- [ ] **M2**: encoder Media Foundation hardware (frame→Annex B, PLI força keyframe)
  sobre os frames reais do WGC.
- [ ] **M3**: áudio per-app via WASAPI process loopback → Opus; `on_closed` da
  janela encerra a sessão.
- [ ] **M4**: UI GPUI no tray (login Discord via navegador + deep-link, picker
  de guild/janela, atalho `Ctrl+Shift+B`), token no Credential Manager.

## Notas

- Fullscreen **exclusivo** não é capturado pelo Windows Graphics Capture
  (limitação do Windows, igual no Discord/OBS) — use *borderless*.
- Mínimo: Windows 10 1903+ (WGC por handle); áudio per-app exige Windows 11
  (build 20348+) com fallback p/ loopback do sistema.
