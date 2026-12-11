# AI Song Remaster

A lightweight, **100% standalone Windows & Linux desktop audio mastering studio** written in Rust + WebView2 / WebKitGTK. Designed for mastering AI-generated songs and stereo mixes to commercial loudness with zero external dependencies — **download and run**.

![AI Song Remaster Studio](assets/screenshot.png)

## Features

- **Zero Dependencies (Download & Run):** Single portable `AISongRemaster.exe` (~3.5 MB). No Python, no FFmpeg, no external VSTs, and no installer required.
- **Pure Rust 64-bit / 32-bit Float Mastering Engine:**
  - **RBJ Biquad EQ Chain:** Subsonic High-Pass, Low-Shelf, Low-Mid Mud Cleanup (260 Hz), AI High-Frequency Harshness Control (9.5 kHz), and Air / Brilliance Shelf (13.5 kHz).
  - **Stereo-Linked Bus Compressor:** Smooth attack/release dynamic glue.
  - **True-Peak Lookahead Brickwall Limiter (ISP):** Transparent 5 ms lookahead envelope with iterative **ITU-R BS.1770-4 / EBU R128** LUFS convergence and strict 4x oversampled True Peak ceiling (`-1.0 dBTP`).
  - **Native Export:** 24-bit PCM WAV (`hound`) and 320 kbps MP3 (`mp3lame-encoder`) saved automatically to `Documents\AI Song Remaster\output`.
- **Virtual DJ-Style A/B Comparison Monitor:**
  - Sample-accurate synchronized **Deck A (Original)** vs. **Deck B (Master)** playback (`rodio`).
  - Spinning vinyl platters with audio-reactive neon glow, articulated tonearms, split stereo L/R clickable waveforms, real-time LED VU meters, and an **Aura Clash** twin-beam crossfader.
  - Real-time 7-band FFT spectrum and full loudness telemetry (LUFS, True Peak, Sample Peak, RMS, Crest Factor, Stereo Correlation).
- **Single & Batch Modes:**
  - **Single Mode (default):** Drop a track anywhere to replace the active track cleanly.
  - **Batch Mode:** Drop multiple files, process only `PENDING` tracks, and skip already `DONE ✓` tracks unless manually re-queued.
- **Multi-Language UI:** English (`EN`) by default, with instant switching to `PT-BR` and `ES`.

## Presets

| Preset | Target Loudness | True Peak Ceiling | Best For |
| :--- | :---: | :---: | :--- |
| **Commercial Loud (ISP)** | `-9.0 LUFS` | `-1.0 dBTP` | Pop, Electronic, Rock, YouTube, SoundCloud |
| **Club / Punchy** | `-8.0 LUFS` | `-0.8 dBTP` | EDM, Club, High-energy tracks |
| **Streaming Safe** | `-14.0 LUFS` | `-1.0 dBTP` | Spotify, Apple Music, Tidal (zero loudness penalty) |
| **Smooth / Acoustic** | `-12.0 LUFS` | `-1.0 dBTP` | Acoustic, Lo-Fi, Jazz, Vocal-focused mixes |

## Quick Start

### Windows 10 / 11
1. Download the right binary from the [Releases](https://github.com/piecarlos/aisongremaster/releases) page:
   - **Intel / AMD (64-bit):** `AISongRemaster-windows-x86_64.exe`
   - **ARM64 (Snapdragon / Surface ARM):** `AISongRemaster-windows-arm64.exe`
2. Double-click the `.exe` — no installation required.

### Linux (x86_64)
1. Download `AISongRemaster-linux-x86_64.tar.gz` from [Releases](https://github.com/piecarlos/aisongremaster/releases).
2. Extract and run:
   ```bash
   tar -xzf AISongRemaster-linux-x86_64.tar.gz
   chmod +x AISongRemaster-linux-x86_64
   ./AISongRemaster-linux-x86_64
   ```
   *(Requires system `webkit2gtk-4.1` / `gtk3` — pre-installed on most modern desktop distros.)*

### Workflow
1. Drag and drop an `.mp3`, `.wav`, `.flac`, or `.ogg` track anywhere into the window.
2. Pick a preset (or open **Fine-Tune EQ & Dynamics**) and click **MASTER TRACK**.
3. Compare **Deck A (Before)** vs. **Deck B (After)** live using the crossfader or Play buttons.
4. Click **Open Output** to access your mastered 24-bit WAV and 320 kbps MP3 files in `Documents/AI Song Remaster/output`.

## Build from Source

Requires Rust (`x86_64-pc-windows-msvc` toolchain):

```bash
git clone https://github.com/piecarlos/aisongremaster.git
cd aisongremaster
cargo build --release
```

The standalone executable will be generated at `target/release/ai_song_remaster.exe`.

## License

MIT — see [LICENSE](LICENSE).
