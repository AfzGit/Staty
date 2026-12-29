# Staty — Architecture & Contract

Staty is a small Rust host-vitals monitor with a minimal browser dashboard, a native
terminal UI and a `scratch` Docker image. It tracks CPU, memory, temperature, storage,
disk/network I/O, power, processes and host identity.

## Modules

| Path | Role |
| --- | --- |
| `src/model.rs` | Shared `Snapshot` JSON model (`schema_version = 1`); the API/UI/TUI contract |
| `src/main.rs` | CLI/env parsing, mode selection, sampler thread, snapshot publication |
| `src/collector.rs` | Linux collector: `procfs`, `sysfs`, `hwmon`, `power_supply`, `powercap`, `statvfs` (resolved under `--host-root`) |
| `src/collector_cross.rs` | macOS/Windows collector: `sysinfo` + native power probes (`pmset`, `GetSystemPowerStatus`) |
| `src/server.rs` | Blocking `tiny_http` server, embedded/gzip static assets, JSON API |
| `src/tui.rs` | Native ANSI terminal UI (Unix termios/`poll` or Windows Console VT mode) |
| `web/` | Minimal hospital-monitor dashboard (embedded minified assets + `.gz` siblings for gzip delivery) |

## CLI

```
staty [--web] [--tui] [--bind ADDR] [--host-root PATH] [--interval-ms MS]
```

- No mode flag → web only; `--tui` → terminal only; `--web --tui` → both.
- Env defaults: `STATY_BIND` (`0.0.0.0:8080`), `STATY_HOST_ROOT` (`/`), `STATY_INTERVAL_MS`
  (`1000`, range 250..60000). `--host-root` is Linux-only and ignored by the macOS/Windows
  collector.
- A placeholder snapshot (timestamp 0) is published immediately so the server/TUI starts
  at once; the sampler thread publishes the first real sample after a ~250 ms warm-up
  delta, then at the configured interval.

## Sampling contract

- `Collector::new(&Path) -> Result<Self, String>` captures baselines.
- `Collector::collect(Duration) -> Snapshot` never panics on missing/unreadable/malformed
  sources; missing values become `null`, `0` or empty lists. Floats are rounded to 2
  decimals.
- Linux hot path: static host/CPU identity and hwmon topology are cached at startup;
  the per-process `/proc` scan runs every ~5 s (CPU% averaged over that window); power,
  network-sysfs and slow metadata refresh every ~5 s. Host mounts/network counters come
  from `/proc/1/{mounts,net/dev}` (fallback `self`) so Docker host-root mounts report host
  namespaces.
- macOS/Windows: `sysinfo` provides CPU/memory/disks/networks/components/processes; power
  comes from `pmset -g batt` (macOS) or `GetSystemPowerStatus` (Windows). Fans, voltages
  and RAPL are Linux-only.

## HTTP API

- `GET /` → `web/index.html`; `/style.css`, `/app.js`, `/favicon.svg` → static assets.
- Static assets embed raw + `.gz` versions; if `Accept-Encoding` allows gzip, the `.gz`
  bytes are served with `Content-Encoding: gzip` and `Vary: Accept-Encoding`.
- `GET /api/snapshot` → current `Snapshot` JSON (`Cache-Control: no-store`).
- `GET /api/healthz` → `{"status":"ok","service":"staty","version":"0.1.0"}`.
- `GET/HEAD` only (other methods 405); unknown routes 404; `/favicon.ico` 204.
- Headers: `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; img-src
  'self' data:; connect-src 'self'`.

## UI contract

- Web: polls `/api/snapshot` at the snapshot interval (1 s default), renders all metrics
  with graceful `--`/`NO PROBE` states, alarm thresholds with debounce/hysteresis,
  ACK/silence, event log, 60 s trends, light/dark theme and a persistent customize dialog.
  Waveform amplitude/rate react strongly to the driving percentage; on browser `offline`,
  stalled requests, HTTP failures, stale telemetry or acquiring state all traces hold a
  pure flatline (`LEADS OFF`) and resume automatically when the system is reachable again.
  Icons come from one inline SVG symbol sprite (decorative `aria-hidden="true"`); no
  external assets, no `innerHTML`/`eval` with snapshot data.
- TUI: `q`/`Q`/`Esc`/`Ctrl-C` quit; RAII terminal restore; `NO_COLOR` emits monochrome;
  80×24 minimum with a `TERMINAL TOO SMALL` guard; responsive wide layout.
- `docs/sample_snapshot.json` is a static fixture used by TUI tests and docs.

## Verification

`cargo test` (CLI, parsers, alarm/wave math, TUI), `cargo check --tests --target
x86_64-pc-windows-gnu`, `cargo check --tests --target aarch64-apple-darwin`,
`scripts/smoke-test.sh`, `scripts/bench.py` and the snapshot fixture in
`docs/sample_snapshot.json`.
