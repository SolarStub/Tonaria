# tonaria-client

Windows overlay client (stage 1). Per-monitor click-through overlay windows
with a DirectComposition scene renderer (peer cursors), tray icon with quit
menu, single-instance guard, and an adaptive interpolation pipeline. Net mode
(`--server/--room/--nick/--secret`) joins a relay room and renders room peers;
dev builds (`--features dev`) add the fake-peer simulation. Since stage 4:
1-minute AFK detection (GetLastInputInfo, zero hooks) with zZz emanating from
a sleeping peer's cursor, hover-to-show idle time, deterministic per-session
nick colors and nick badges. Since stage 5.1 (cursor toys, user pivot
2026-12-22 — no hotkeys): the membrane (invisible boundary built from the
monitor topology; manifests only as the partial knock wave — live-demo
decision 2026-12-22), direct-cursor knocks on the membrane edges/seams with a
finite hybrid-radius arc wave (independent additive impulses, no cooldown) +
intensity-gated impact sparks,
a room ball toy pushed by cursor
proximity (locally simulated from relayed impulses), and two interaction
modes toggled from the tray — hollow (default, click-through) and active
(overlay captures clicks). Dev builds additionally carry the virtual 4:3
neighbor sandbox (`--sandbox`): a debug stand for the cross-layout work — a
simulated 1280x960 neighbor screen centered on the primary monitor (dashed
frame), a wall-bumping bot inside it, and a damped projection marker showing
where the bot sees the local cursor once it leaves the 4:3 view (diagonal
exits pin to the corner). Boundary transitions render as delicate "liquid
membrane" effects (no sparks): a soft rupture ripple along seams / the 4:3
edge, a glowing droplet ejected on seam crossings, and — while the cursor is
out of view — a game-style off-screen indicator (a glowing circle inset inside
the 4:3 edge with a cursor icon and a directional arrow that sharpens with the
cursor's distance) that pops in on exit and retracts into the cursor on
re-entry. Telemetry on stderr: `[LOCAL_WALL]` /
`[LOCAL_SEAM]` (topology transitions), `[BOT_4_3_WALL]` (bot strikes with the
frame highlight), `[BOT_VIEWPORT_ENTER]` / `[BOT_VIEWPORT_EXIT]` (cursor
visibility transitions, no wall strikes) and throttled
`[BOT_VIEWPORT_DISTANCE]` samples (px from the 4:3 boundary to the cursor).

## Commands

```
cargo build -p tonaria-client                            # debug build (console kept)
cargo build --release -p tonaria-client                  # release build (lto, stripped)
cargo build --release -p tonaria-client --features dev   # dev build (fake peers)
cargo test -p tonaria-client --features dev
cargo clippy -p tonaria-client --all-targets --features dev -- -D warnings
```

Run the built exe; a second launch exits silently (single instance). Quit via
the tray menu ("Выход"); the tray also toggles «Перехват кликов» (click
capture: hollow = click-through, active = the overlay swallows clicks — stage
5). Net mode joins a relay room and renders its peers; `--secret` is the
64-hex room secret from the out-of-band invite (never sent on the wire —
`PROTOCOL.md` "AEAD & room secret"):

```
tonaria-client.exe --server 127.0.0.1:9000 --room ABCDEF --nick me --secret <64-hex>
```

Dev builds accept `--fake-peers` to simulate three animated cursors (runtime
probe / visual checks), `--sandbox` for the virtual 4:3 neighbor debug stand
(pure local mode — no relay needed; runtime gate: `tools/scripts/sandbox-probe.ps1`),
and `--net-debug` for the netcode diagnostic & live A/B overlay (white real
hardware cursor trajectory vs green-cyan/orange mirror trajectory, red
spatial-deviation whiskers connecting mirror points to the nearest point on
the real path, red snap/teleport flashes, live `F9` switch between `NEW` and
`OLD` legacy netcode, `F10` stats reset, and a throttled primary-monitor HUD
with side-by-side A/B `avg/p95/max` path accuracy, lag, prediction %, and
snap counts). Release builds compile all dev flags out entirely (project-boundaries
rule 3). Dev builds also honor
`TONARIA_FPS_LOG=1`:
the render loop prints committed frames/s, ticks/s and average tick/DwmFlush
cost to stderr every 2 s (issue-005 profiling aid; compiled out of release),
`TONARIA_RESYNC_LOG=1`: the sleep/resume resync path prints buffer-clear and
session-reissue events (runtime-gate aid for `tools/scripts/resume-probe.ps1`),
`TONARIA_RECONNECT_LOG=1`: the transport lifecycle prints death detection,
backoff re-HELLOs, refusals and rejoins (aid for
`tools/scripts/reconnect-probe.ps1`), and `TONARIA_STALE_LOG=1`: the
stale-peer lifecycle prints stale/fresh/removed transitions, and
`TONARIA_AFK_LOG=1`: the AFK machine prints sleep/wake transitions and the
idle-time source (dev aid). `TONARIA_TOY_LOG=1`: the stage-5 toy lifecycle
prints local knocks (segment, impulse) and ball pushes (dev aid). All
telemetry is compiled out of release builds.

## Architecture (stage 1)

- `src/main.rs` — entry: single-instance mutex, COM init, app bootstrap,
  wait-based render loop: messages are drained, `App::tick` runs when the
  frame deadline is due (interval derived from the fastest monitor's refresh
  rate), committed frames are paced with `DwmFlush`, and the loop sleeps in
  `MsgWaitForMultipleObjectsEx` until the next deadline or message.
- `src/app.rs` — application state: overlay dispatch, frame pacing
  (`frame_interval_from_hz`, 4-25 ms from the monitor Hz), demand-driven
  rendering (no frame when nothing moves), sleep/resume resync
  (`RESUME_PENDING` flag from the overlay wproc: reset interpolation
  buffers + dedup ring + POS gate, repaint empty, re-HELLO the relay).
  Stale-peer indicator (issue 006 / PROTOCOL.md "Reliability"): the age
  of the last sample drives a 300 ms bad-link glyph (breathing X, alpha
  0.6..0.9, ~3 s cycle — the cursor itself is deliberately NOT dimmed,
  user decision 2026-12-22) and a 5 s removal safety net; `slots_dirty`
  forces one frame per slot churn so a removed cursor leaves no ghost;
  JOINED hardening clears
  the dedup ring and resets motion buffers (the server reuses session ids
  and a rejoined peer restarts seq at 1 — stale state would false-drop the
  first samples). Peers arrive from the net thread
  (core) and from dev fake peers through the same interpolation pipeline;
  the local cursor is polled per tick and sent via `PosSender` (adaptive
  60/45/30 Hz by room size, slow-drift throttle, sharp turn/brake flush,
  20 ms stop-confirmation flush, >= 150 ms keepalive while still). AFK wiring (stage 4): the local `AfkMachine` is polled per tick;
  on a sleep/wake edge the AFK frame is sent (and re-announced on
  PeerJoin/Joined so joiners see existing sleepers); per sleeping peer the
  app tracks the asleep-onset tick, renders the zZz phase and, when the
  local cursor comes within 40 px of the peer's rendered cursor, the idle
  duration (threshold + elapsed). Session-keyed AFK state is pruned on
  PeerLeave/stale-removal/join (the server reuses session ids).
  Stage 5.1 (cursor toys): the membrane topology is rebuilt with the
  display set; a fast cursor path crossing a seam (or real contact <= 2 px
  with an outer wall, hysteresis-managed; no cooldown) sends a reliable
  KNOCK frame (impulse = round(intensity * 255)) and starts a local flash;
  peer knocks (deduped by `(session, seq)`) map onto the receiver topology
  and flash the nearest segment (per-segment Dijkstra perimeter distances,
  additive waves). The ball integrates
  fixed-step (chunk-rate independent) against the virtual-screen bounds and
  seams; the local cursor within 34 px pushes it (>= 120 px/s cursor speed,
  120 ms cooldown) and relays the impulse (unreliable single send; the
  relay excludes the sender, so no echo). Tray `MODE_DIRTY` flips the
  capture mode; JOINED/resume reset the ball to spawn and drop flashes.
- `src/membrane.rs` — pure membrane topology (stage 5.1): segments from
  monitor rects (shared edges within 2 px become seams, interval
  subtraction handles T-junctions, steps keep per-monitor edges), Dijkstra
  perimeter distances (wave arcs), nearest-segment queries, and the knock
  detector (seam path-crossing + outer-wall contact with hysteresis; a mean
  perpendicular-speed gate).
- `src/offscreen.rs` — pure off-screen peer indicator and liquid-membrane
  mechanics (production, shared with `--sandbox`): single-rect and
  multi-monitor projection (`project_to_monitors`), Schmitt-trigger exit
  hysteresis (`classify_peer_offscreen`, 8 px exit margin suppressing edge-hit
  micro-overshoot pop/retract), damped `inner_rect` clamping (`indicator_position`, `smooth_anchor`), distance-sharpened compact
  triangular arrow (`arrow_shape`) + depth cue (`indicator_depth`), elastic
  pop-in (`appearance_scale`), edge rupture ripples (`edge_ripples`), and
  analytic flying/retracting droplets (`Droplet::fly` / `Droplet::retract`).
- `src/toy.rs` — pure room ball (stage 5.1 / issue 008): fixed-step (8 ms)
  integrator with dt stall clamp (100 ms), drag, rest threshold, wall bounce,
  seam reflection, smooth authoritative spatial reconciliation, and
  primary-relative topology remap across display mode switches.
- `src/interp.rs` — pure cursor netcode (core): `PosSender` (adaptive
  60/45/30 Hz by room size, sharp turn/brake bypass, 20 ms stop-confirmation
  flush) + `PeerMotion` (unwrapped sender `ts_ms` timeline, transit-delta
  jitter EWMA immune to 150 ms keepalives, 36-150 ms adaptive playback delay,
  Fritsch-Carlson monotone Hermite spline with zero overshoot, exponentially
  damped dead reckoning capped at 80 ms with 35 ms tau then frozen, visual
  discontinuity error blending via `ErrorBlender`, wrap-aware seq dedup, and
  pure stale helpers `STALE_MS` 300 ms / `STALE_REMOVE_MS` 5 s /
  `breathing_alpha`). Fake and network peers share the same buffered playback
  (zero-delay playback extrapolates along chords and snaps per sample —
  visibly jerky; see issue 005).
- `src/net/mod.rs` — `NetEvent`/`NetCommand` enums + `--server/--room/--nick/
  --secret` parsing (all-or-nothing, English machine contract; secret is
  64 hex chars -> 32 bytes).
- `src/net/udp.rs` — connected-UDP transport thread (HELLO + 5 s heartbeat +
  receive -> events, commands -> frames over mpsc channels; only relay
  packets accepted; outgoing frames stamped with the session learned from
  JOINED, which the server binds to the source address). A `Resync` command
  re-sends the original HELLO bytes (sleep/resume resync; the server
  replaces the member and reissues the session). Member-relay
  payloads are AEAD-sealed end-to-end (`protocol::aead::FrameSealer`);
  received sealed payloads open via `open_member_frame` with bounded epoch
  resync; undecryptable packets drop silently. Control frames stay plaintext.
  Transport resilience (issue 006): any recv/send error other than
  WouldBlock marks the transport dead -> rebind + re-HELLO on the backoff
  schedule (the 5 s HB doubles as the route probe); a re-HELLO that gets no
  JOINED within 3 s is re-sent (silent relay / firewall DROP produces no
  error); a REFUSED with a transient reason (nick taken / room full — a
  re-HELLO from a NEW source address collides with the client's own old
  binding until the server sweeps it) is retried up to 6 times, while bad
  room / version mismatch stay terminal. Reliable AFK sends follow the
  PROTOCOL.md contract: sealed once, sent immediately, then re-sent ~300 ms
  later with the SAME sealed bytes (same seq). KNOCK follows the same
  reliable contract (the pending-duplicate slot is a small queue — AFK and
  KNOCK duplicate windows can overlap); toy pushes are unreliable single
  sends (like POS). The `NetEvent` surface is unchanged for the UI thread.
- `src/net/p2p.rs` — pure P2P direct-UDP routing & hole-punching state machine
  (todo 005): tracks per-peer external + LAN candidates, authenticated
  `PING`/`PONG` hole-punching & keepalive probes, RTT measurement, 3.5 s
  timeout fallback to relay, and live `relay_only` override.
- `src/netstats.rs` — pure per-peer network statistics tracker (todo 004):
  rolling 2 s received Hz, EWMA RTT, active-path probe loss %, jitter, and
  P2P/Relay route, formatted for the opt-in top-left HUD (zero cost when hidden).
- `src/net/reconnect.rs` — pure reconnect policy: exponential backoff
  schedule (1 s doubling to a 30 s cap, reset on JOINED, no jitter) and the
  refused-reason retry predicate.
- `src/net/session.rs` — pure session logic: roster, sender-side spatial
  primary-relative encoding (`spatial_relative`) + monitor-local normalization,
  receiver-side spatial reconstruction (`map_peer_spatial`) with monitor-local
  clamp fallback (`map_peer_position`), 64-entry `(session, seq)` dedup ring.
- `src/win/input.rs` — zero-hook cursor/button polling (`GetCursorPos` +
  `GetAsyncKeyState`) plus idle detection for AFK (`GetLastInputInfo` +
  `GetTickCount64`, mod-2^32 tick-wrap safe); WinAPI isolated here.
- `src/activity.rs` — pure room "Activities" ("Дела") framework (`Idle ->
  Lobby (dwell-to-join) -> Active -> Results/Rematch -> Cleanup`) and
  authoritative Ping-Pong mini-game (normalized 16:9 court, virtual rail
  paddles without `ClipCursor`, host fixed-step physics, guest hit-confirmation
  lag compensation).
- `src/billiards.rs` — pure Billiards (9-ball mini-pool) physics, turn/scratch
  rules, full-primary-monitor aim + LMB click-only shot, and 55 B wire snapshots.
- `src/afk.rs` — pure AFK state machine: 60 s threshold on the idle ms,
  edge-only transitions (Slept/Woke), unit-tested boundaries.
- `src/game.rs` — pure game / cursor-capture state machine (issue 012):
  hysteresis filter turning zero-hook Win32 foreground/cursor signals into
  `in_game` + `captured` `POS.flags` bits, plus bottom-right primary-monitor
  parking slot layout.
- `src/config.rs` — `%LOCALAPPDATA%\SolarStub\Tonaria\config.toml` flat TOML
  persistence (path-traversal guarded) + `tonaria://<host:port>/<ROOM>/<hex-secret>`
  invite generator/parser (256-bit CSPRNG secret). CLI flags take precedence
  over `config.toml`.
- `src/updater.rs` — background self-updater for `SolarStub/Tonaria` GitHub
  Releases (`stable`/`beta` channels, `latest.json`, SHA-256 verification,
  streaming download progress + bottom-right overlay toast, atomic
  `.old.exe`/`.new.exe` swap + immediate restart, silent offline degradation
  on startup).
- `installer/tonaria.iss` — per-user Inno Setup installer (`TonariaSetup.exe`,
  no UAC, installs to `%LOCALAPPDATA%\SolarStub\Tonaria` with Start Menu
  shortcut and Windows Apps uninstall entry).
- `src/color.rs` — pure deterministic session -> nick color (golden-angle
  hue, HSL 0.62/0.60, in-gamut and legible-luma tested).
- `src/fakepeers.rs` — dev-only deterministic fake-peer simulation: human-like
  wanderers (brake-limited speed profile, micro-pauses between targets,
  occasional clicks) emitting ~30 Hz samples on a shared monotonic clock.
- `src/netdebug.rs` — dev-only netcode diagnostic & A/B overlay state
  (`--net-debug`, pure): tracks the local real hardware cursor polyline,
  peer/mirror playback-mode trail, nearest-point spatial path error & red
  deviation whiskers, snap/teleport detection, `F9`/`F10` live `NEW` vs `OLD`
  (legacy) A/B switching with side-by-side `avg/p95/max` accuracy HUD
  (compiled out of release builds).
- `src/sandbox.rs` — dev-only virtual 4:3 neighbor debug stand (pure): the
  4:3 view rect (largest 4:3 fitting the primary, strictly centered),
  seam-crossing classification (strict path crossings) vs wall-contact
  classification (contact <= 2 px with per-wall hysteresis mirroring the
  product knock), the deterministic wall-bumping bot (interior wander +
  periodic edge strikes with a press-and-recoil pause), and the hit-highlight
  segment geometry. Reuses `src/offscreen.rs` for boundary projection,
  off-screen indicator, rupture ripples, and droplets. The app layer wires it
  into the tick (`--sandbox`), the hybrid debug render (dashed frame + bot
  marker under dev gates; indicator/ripples/droplets via the shared production
  `Scene` vectors), topology rebuild/resume resets, and stderr transition
  telemetry.
- `src/win/monitors.rs` — `EnumDisplayMonitors` + `GetMonitorInfoW`:
  physical-pixel monitor rects (virtual-screen coordinates);
  `max_refresh_hz()` queries the current refresh rate of every monitor
  (`EnumDisplaySettingsExW`) for render pacing.
- `src/win/overlay.rs` — per-monitor window: `WS_POPUP` with
  `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW |
  WS_EX_NOACTIVATE`, plus `WS_EX_TRANSPARENT` in hollow mode (stage 5:
  `create(capture)` omits it in active mode so the overlay captures clicks;
  `set_capture` flips an existing window with `SWP_FRAMECHANGED`, geometry
  untouched). The LAYERED|TRANSPARENT pair gives click-through while
  DComp content still composites; `WM_NCHITTEST` pass-through is ignored for
  these windows on the dev machine. `WM_SIZE` resizes the renderer;
  `WM_POWERBROADCAST` (resume family) and `WM_DISPLAYCHANGE`/`WM_DPICHANGED`
  set thin atomic flags consumed by the app tick;
  render pacing lives in the main loop (no WM_TIMER), so the wproc carries
  no app back-pointer; renderer state lives in `GWLP_USERDATA`.
- `src/win/dwm.rs` — `DwmFlush` wrapper: blocks until DWM has composited
  pending updates (vsync-ish pacing after committed frames).
- `src/win/timing.rs` — `timeBeginPeriod(1)`: 1 ms system timer resolution so
  the loop's short waits are not rounded up to the default ~15.6 ms
  granularity (which capped the loop at ~37 Hz on a 165 Hz display).
- `src/win/tray.rs` — tray-icon 0.28 with canonical 32x32 Tonaria icon
  running on a dedicated lightweight thread (`tonaria-tray`, issue 010) so
  opening the modal context menu never stalls the main overlay loop; live
  status line, «Копировать инвайт», «Комната / ник…», «Перехват кликов»,
  «Статистика сети», «Только через сервер», «Бета-обновления»,
  «Проверить обновления», and «Выход».
- `src/win/dialog.rs` — compact native Win32 modal dialog for nick, server,
  creating a room (saves config + copies invite), or joining via `tonaria://`
  invite.
- `src/win/clipboard.rs` — Win32 UTF-16 clipboard text copy.
- `src/win/http.rs` — WinHTTP HTTPS GET client (zero external TLS crates) for
  the self-updater.
- `src/win/single_instance.rs` — `Local\` mutex (per session) with
  `--wait-restart` retry for clean self-update handoff.
- `src/win/com.rs` — STA COM init for D2D/D3D.
- `src/render/mod.rs` — `OverlayRenderer` trait, `Scene`/`SceneCursor`
  (cursor entries carry the optional nick, zZz phase and hover idle time),
  production `SceneIndicator`/`SceneRipple`/`SceneDroplet`, stage-5
  `SceneSegment`/`SceneFlash`/`SceneSpark`/`SceneBall`, `DirtyRect`.
- `src/render/dcomp.rs` — R2 pipeline: D3D11 -> DXGI -> D2D ->
  DirectComposition; per-monitor premultiplied surface; arrow-outline peer
  cursors (windows-rs 0.101 exposes no polygon-fill sink: DrawLine stroke
  with a glow + core pass) plus an expanding/fading click-ring pulse. The
  stale state strokes a breathing bad-link X beside the cursor (alpha
  0.6..0.9, ~3 s cycle; the arrow itself is never dimmed, user decision
  2026-12-22). Stage 4 adds stroke-only zZz glyphs drifting from a
  sleeping peer's cursor and text rendering for nick badges / AFK idle
  tooltips: GDI-mask rasterization (`src/render/text.rs`) uploaded as D2D
  bitmaps, cached per (text, color) to keep the frame budget. Stage 5.1
  adds the knock-flash glow passes (per-segment culling against the monitor;
  the membrane itself is invisible by default — live-demo decision
  2026-12-22) and the ball (16-segment stroke circle, glow + core). Production
  off-screen peer indicators, membrane rupture ripples, and glowing droplets
  render in each peer's profile color using a factory-lifetime round-cap stroke
  style (`GpuContext::round_cap`). The R1 UpdateLayeredWindow path was removed:
  ULW content does not composite on the dev machine (Windows 10 22H2).
- `build.rs` — winres embeds the PerMonitorV2 DPI manifest.

## Dependencies

- `tray-icon` 0.28 — tray icon + menu (events via global handlers).
- `windows` 0.101 — WinAPI/COM (D2D, D3D11, DirectComposition, styles,
  mutex, DwmFlush pacing). Window creation is raw Win32: winit adds no value
  for DComp overlays.
- `windows-numerics` 0.101 — `Vector2` for D2D draw calls.
- `winres` (build) — manifest embedding. No tokio by design (RAM budget).
- `tonaria-protocol` (path) — frame codec + normalization; the shared wire
  contract with the relay.

## Inputs / outputs

- Inputs: monitor topology from `EnumDisplayMonitors`; net flags
  `--server/--room/--nick/--secret` (or `%LOCALAPPDATA%\SolarStub\Tonaria\config.toml`);
  `--fake-peers`, `--sandbox`, and `--net-debug` (dev builds only).
- Outputs: one overlay window per monitor rendering peer cursors; tray icon.

## Known gaps (later increments)

- Stage 5.2: room-shared draggable shelf, paint strokes (STROKE_* frames,
  profile color), grab/release toy events (reliable), LMB charge-wave.
- Reduced-motion option: static zZz label instead of the drifting
  animation (deferred by the user, 2026-12-21).
- System-state hardening: desktop switch, screensaver, cloaked,
  tray retry after explorer restart (stage 6).
- Release icon (stage 8).
