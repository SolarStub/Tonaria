<p align="center">
  <img src="assets/brand/tonaria-icon-256.png" width="128" height="128" alt="Tonaria icon">
</p>

<h1 align="center">Tonaria</h1>

<p align="center">
  <em>Stay quiet, be loud.</em><br>
  Lightweight Windows desktop presence overlay — feel friends at the desk next door through smooth, low-latency cursor motion, off-screen edge indicators, and subtle liquid-membrane interactions.
</p>

---

## Highlights

- **Native & Featherweight:** Built in pure Rust + Win32 + Direct2D + DirectComposition (~700 KB portable `.exe`, ~0% idle CPU, <= 60 MB RAM).
- **Zero Hooks / Anti-Cheat Safe:** No `WH_MOUSE_LL`, no DLL injection, no swapchain hooks.
- **Mixed-DPI & Multi-Monitor Native:** Per-monitor click-through overlays (`PerMonitorV2`) with spatial coordinate mapping across differing monitor layouts and off-screen edge indicators.
- **End-to-End Sealed Rooms:** ChaCha20-Poly1305 AEAD over UDP; the relay server never holds room keys and never logs cursor telemetry.

## Workspace Layout

- `protocol/` — `tonaria-protocol`: pure wire codec, message types, coordinate normalization, and AEAD sealing contract (see [PROTOCOL.md](PROTOCOL.md)).
- `client/` — Windows desktop overlay client (`Tonaria.exe`).
- `server/` — Lightweight tokio UDP room relay (`tonaria-server`).
- `assets/brand/` — Canonical vector icons and brand lore ([BRAND.md](assets/brand/BRAND.md)).

## Building from Source

Requires Rust (stable) on Windows 10/11 for the client; the relay server builds on Linux, macOS, or Windows.

```bash
# Client (Windows)
cargo build --release -p tonaria-client

# Relay server (Linux / Windows)
cargo build --release -p tonaria-server
```

## License & Brand

Licensed under the **PolyForm Noncommercial License 1.0.0** with an explicit **Additional Grant** permitting monetized video content and streaming (YouTube, Twitch, Boosty, Patreon, etc.). See [LICENSE](LICENSE) for full terms.

The **Tonaria** name and canonical icon assets are reserved and not licensed for rebranding in derivative distributions.
