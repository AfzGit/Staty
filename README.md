<div align="center">

# STATY

**A lightweight, hospital-themed PC vitals monitor — in one small static binary.**

Staty turns real host telemetry into a calm, minimal bedside-monitor dashboard: a thin
ECG trace driven by CPU load, a pleth wave driven by memory, a respiration trace driven by
network throughput, and clear clinical readouts for temperature, power, storage, disks,
network and processes. Delivered as a compact `scratch` Docker image or a single native
binary for Linux, macOS and Windows, with both a browser dashboard and a terminal UI.

<p align="center">
  <img src="docs/screenshots/dashboard-light.png" alt="Staty dashboard — minimal light clinical theme" width="920">
</p>

</div>

---

## Why "hospital monitor"?

Staty is a real monitoring tool with a restrained clinical bedside-monitor presentation:

- **Minimal light-first design:** off-white canvas, white cards, hairline borders, calm
  teal/blue accents and one compact waveform card; a quiet slate dark theme is one click
  away. No neon glow, scanlines or decorative clutter.
- **No fake numbers.** Real ECG/pleth/respiration traces and tiles are driven by live
  sample history and scale visibly with the driving percentage: low CPU/memory/network
  values stay thin and quiet while high values expand into full waveforms. If the system
  becomes unreachable or telemetry goes stale/acquiring, all traces flatline with a
  `LEADS OFF` overlay and resume automatically once snapshots return. Missing sensors show
  `--` or `NO PROBE`.
- **Trustworthy alarm strip**: temperature probes use their own hardware `high_c` /
  `critical_c` limits when exposed (with 75 / 85 °C fallback and peer-limit inheritance for
  duplicate SoC sensors), 4 s confirmation, hysteresis and 60 s re-arm; CPU ≥ 90 %,
  memory ≥ 90 %, filesystem ≥ 90 % / 95 %, battery ≤ 15 %, stale data older than three
  intervals. Duplicate SoC probes coalesce into one thermal alarm; a 60 s sparkline with
  min/max/avg and an accessible in-flow event log round out the monitor.
- **Patient chart** uses the host's real identity: hostname, OS, kernel, architecture,
  CPU model, cores, load average, uptime, sampling interval and collection time.
- **Customize dialog**: edit thermal/system limits, hysteresis, confirmation/re-arm timing,
  silence duration and waveform mapping live; settings persist per browser (`localStorage`)
  and reset to hardware/default limits with one click.
- **Terminal UI** with the same restrained palette and waveform/vitals layout, suitable for
  an SSH session or a wall display (`80×24` minimum), built on native ANSI with no heavy
  TUI framework. `NO_COLOR` is honored for monochrome terminals.

The web UI is vanilla HTML/CSS/JS with one inline SVG icon sprite and no CDN, fonts,
frameworks or external requests; it works fully offline. The dashboard is responsive across desktop, laptop and mobile widths
and accessible by design (semantic regions, `aria-live` alarm summary, reduced-motion
support, text labels alongside color).

---

## Screens

| Dark theme | Customize limits |
| --- | --- |
| ![Staty dark theme](docs/screenshots/dashboard-dark.png) | ![Customize limits dialog](docs/screenshots/customize-dialog.png) |
| **Alarm state** | **Event log** |
| ![Staty alarm state](docs/screenshots/alarm-state.png) | ![Staty event log](docs/screenshots/event-log.png) |

<p align="center">
  <img src="docs/screenshots/mobile-light.png" alt="Staty mobile layout" width="340">
</p>

---

## Features & metrics

| Area | What Staty reports |
| --- | --- |
| **CPU** | Total usage, breakdown (user, system, iowait, irq, softirq, steal, idle), per-core usage and frequency, average frequency, package/representative temperature |
| **Memory** | Total, used (`MemTotal − MemAvailable`), available, free, buffers, cached (`Cached + SReclaimable − Shmem`), usage %, swap total/used/% |
| **Temperatures** | All hwmon probes and thermal zones with label, chip source and optional high/critical thresholds; duplicate-name chips (e.g. two NVMe drives) stay distinct |
| **Fans & voltages** | hwmon fan RPM and voltage rails when the hardware exposes them |
| **Power** | AC online, battery state/charge, per-battery energy (`energy_*` or `charge_*` × voltage), power, voltage, cycles, health %, time remaining; peripheral `scope=Device` batteries ignored; RAPL and hwmon power sensors; best-available total power draw with its source |
| **Filesystems** | Every real mounted filesystem: mount point, device, type, capacity, used %, read-only flag, read/write throughput & IOPS, utilization %, drive temperature |
| **Disks** | Whole physical block devices: model, size, rotational/SSD, read/write throughput & IOPS, utilization %, temperature |
| **Network** | Physical/logical interfaces with operstate, speed, wireless flag, totals, rates, packets and errors; aggregate rx/tx rates |
| **Processes** | Totals (total, running, sleeping, threads) and top 6 by CPU and top 6 by memory |
| **Host** | Hostname, OS name, kernel, architecture, CPU model, logical CPUs, uptime, boot time, load average |

No missing-sensor placeholders are fabricated: unavailable readings are `null` or empty
lists in the API and shown as `--` / `NO PROBE` in the UI.

---

## Quick start (Docker)

The image is a multi-stage build: compiled on `rust:1.89-alpine` (statically linked musl
binary) and copied into an empty `scratch` runtime containing only `/staty` — no shell,
no libc, no package manager. On `linux/amd64` the resulting image is about 1.2 MB
(1,258,080 bytes, one static PIE binary).

### Build and run with Docker

```sh
docker build -t staty .

docker run -d --name staty --restart unless-stopped \
  -p 8080:8080 \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  -v /:/host:ro \
  staty
```

Open <http://localhost:8080>. Check health with
`curl http://localhost:8080/api/healthz`.

The container runs as `65534:65534` (`nobody`) with:

- `STATY_HOST_ROOT=/host` — host root mounted **read-only** at `/host`, exposing
  `/host/proc`, `/host/sys`, `/host/etc` and the host's mount points.
- `STATY_BIND=0.0.0.0:8080` — dashboard listen address inside the container.

> **Why `-v /:/host:ro` matters:** Staty reads host telemetry through `/host`. Without
> that read-only mount, the `scratch` image has no `/host` directory, so the container
> exits at startup with `cannot access host root '/host'`. You can override
> `-e STATY_HOST_ROOT=/` to read the container's own `/proc`, `/sys` and mounts instead,
> but that shows only a partial container view (container filesystems, network
> interfaces and processes; some `/proc` counters remain host-wide), not the full host.
> The mount is read-only and Staty never writes to it; no privileged mode, host
> networking or Docker socket is required. Staty reads host mounts from
> `/host/proc/1/mounts` and host network counters from `/host/proc/1/net/dev` (PID 1
> of the mounted host procfs), so it reports host filesystems and interfaces even
> though the container has its own mount and network namespaces.

Stop and remove the container with `docker rm -f staty`.

### Build and run with Docker Compose

```sh
docker compose up -d --build
```

The compose file defines service `staty` (container `staty`, image `staty:latest`) with
port `8080:8080`, the read-only `/:/host:ro` mount, `read_only: true`, `cap_drop: [ALL]`,
`no-new-privileges:true`, `restart: unless-stopped` and a 2 s stop grace period.

```sh
docker compose logs -f staty   # follow logs
docker compose down            # stop and remove
```

### Terminal UI

The runtime image has no shell, so invoke the binary directly:

```sh
# TUI attached to the running compose/run container (inherits STATY_HOST_ROOT=/host)
docker exec -it staty /staty --tui

# Terminal-only, ephemeral container
docker run --rm -it -v /:/host:ro staty --tui

# Both surfaces at once (HTTP server in background, TUI in foreground)
docker run --rm -it -p 8080:8080 -v /:/host:ro staty --web --tui
```

`q`, `Esc` or `Ctrl-C` quits the TUI. In `--web --tui` mode, quitting the TUI ends the
process (and with it the HTTP server). Stop the compose stack first if port `8080` is
already in use for the combined-mode command above. The TUI needs an interactive terminal
(`-it`).

---

## Running locally (Cargo)

Requirements: Rust 1.89+ (edition 2021); a C toolchain for `libc` on Unix. Native builds
run on **Linux, macOS and Windows** (Linux has the richest sensor coverage).

```sh
cargo build --release

# Browser dashboard only (default mode), reading the live host at "/"
cargo run --release -- --bind 127.0.0.1:8080

# Terminal UI only
cargo run --release -- --tui

# Both at once
cargo run --release -- --web --tui

# Or run the built binary directly
./target/release/staty --bind 127.0.0.1:8080 --interval-ms 1000
```

On Linux, `--host-root` defaults to `/`, so Staty reads the local `/proc`, `/sys` and
`statvfs` directly as your user. Sensors that require privileges simply appear as
unavailable. On macOS and Windows the collector uses `sysinfo` plus native probes
(`pmset -g batt` on macOS; `GetSystemTimes`/`NtQuerySystemInformation` CPU counters,
`GetSystemPowerStatus` and a read-only WMI/ACPI + ASUS ATKACPI sensor probe on Windows);
`--host-root` is ignored. See
[Compatibility with other systems](#compatibility-with-other-systems) for the per-OS
coverage.

---

## CLI reference

```
staty [OPTIONS]
```

| Flag | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--web` | — | on when no mode flag is given | Serve the browser dashboard only |
| `--tui` | — | off | Run the terminal bedside monitor only |
| `--bind <ADDR>` | `STATY_BIND` | `0.0.0.0:8080` | Web listen address (`host:port`) |
| `--host-root <PATH>` | `STATY_HOST_ROOT` | `/` (image sets `/host`) | Root directory containing `proc/`, `sys/`, `etc/` and host mounts |
| `--interval-ms <MS>` | `STATY_INTERVAL_MS` | `1000` | Sampling interval in milliseconds, `250..60000` |
| `-h`, `--help` | — | — | Print help |
| `-V`, `--version` | — | — | Print version (`staty 0.1.1`) |

- CLI flags override environment variables; `--flag=value` syntax is also accepted.
- **Mode rules:** no mode flag → `--web` only; `--web` → browser only; `--tui` → terminal only;
  `--web --tui` → both (HTTP server in a background thread, TUI in the foreground).
- Invalid arguments or out-of-range intervals exit with status `2`; runtime errors exit
  with status `1`.
- Exactly one collector samples on the configured interval. The first snapshot is taken
  after one interval (to establish a delta baseline); subsequent snapshots replace the
  shared in-memory snapshot read by the web server and TUI.
- In the Docker image, `STATY_HOST_ROOT=/host` and `STATY_BIND=0.0.0.0:8080` are baked in
  and can be overridden with `-e` or CLI flags.

---

## HTTP API

The server speaks plain HTTP/1.1 via `tiny_http` and serves `GET` and `HEAD` (other methods
return `405`). Assets are embedded in the binary at compile time. Responses include
`X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, a strict
`Content-Security-Policy`, and `Connection: close`.

| Route | Response |
| --- | --- |
| `GET /` | Dashboard HTML (`text/html; charset=utf-8`) |
| `GET /style.css` | Stylesheet (`text/css; charset=utf-8`) |
| `GET /app.js` | Dashboard script (`text/javascript; charset=utf-8`) |
| `GET /favicon.svg` | Favicon (`image/svg+xml`) |
| `GET /api/snapshot` | Current snapshot as JSON (`application/json`, `Cache-Control: no-store`) |
| `GET /api/healthz` | `{"status":"ok","service":"staty","version":"0.1.1"}` |
| `GET /favicon.ico` | `204 No Content` |
| anything else | `404` (JSON error or plain text) |

On startup the server logs one line to stderr:
`staty: web dashboard listening on http://<bind>`.

### Snapshot model (`schema_version: 1`)

The authoritative schema lives in [`src/model.rs`](src/model.rs); the full build contract
is in [`docs/CONTRACT.md`](docs/CONTRACT.md), with an illustrative fixture in
[`docs/sample_snapshot.json`](docs/sample_snapshot.json) (these live in the repository and
are intentionally excluded from the Docker image).

| Top-level field | Contents |
| --- | --- |
| `schema_version` | `1` |
| `timestamp`, `interval_ms`, `collection_ms` | Snapshot time (Unix seconds), sampling interval, collector wall time |
| `host` | `hostname`, `os_name`, `kernel_version`, `architecture`, `cpu_model`, `logical_cpus`, `uptime_secs`, `boot_time`, `load_avg[3]` |
| `cpu` | `usage_pct`, `user_pct`, `system_pct`, `iowait_pct`, `irq_pct`, `softirq_pct`, `steal_pct`, `idle_pct`, `frequency_mhz?`, `temperature_c?`, `per_core[]` (`id`, `usage_pct`, `frequency_mhz?`) |
| `memory` | `total_bytes`, `used_bytes`, `available_bytes`, `free_bytes`, `buffers_bytes`, `cached_bytes`, `used_pct`, `swap_total_bytes`, `swap_used_bytes`, `swap_pct` |
| `temperatures[]` | `label`, `source`, `current_c`, `high_c?`, `critical_c?` |
| `fans[]`, `voltages[]` | `label`, `source`, `rpm` / `volts` |
| `power` | `ac_online?`, `battery_present`, `battery_pct?`, `battery_status?`, `batteries[]` (energy, power, voltage, cycles, `health_pct?`, `time_remaining_secs?`), `power_draw_w?`, `power_source?`, `sensors[]` |
| `filesystems[]` | `mount_point`, `device`, `fs_type`, capacity bytes, `used_pct`, `read_only`, `disk_name?`, read/write bytes/s, read/write IOPS, `io_util_pct?`, `temperature_c?` |
| `disks[]` | `name`, `model?`, `size_bytes`, `rotational?`, read/write bytes/s, read/write IOPS, `io_util_pct`, `temperature_c?` |
| `network` | `rx_bytes_per_s`, `tx_bytes_per_s`, `interfaces[]` (name, operstate, speed, wireless, totals, rates, packets, errors) |
| `processes` | `total`, `running`, `sleeping`, `threads`, `top_cpu[]`, `top_mem[]` (`pid`, `name`, `cpu_pct`, `mem_bytes`, `mem_pct`) |

`?` marks nullable fields. Floating-point values are rounded to at most two decimals;
lists are ordered deterministically (filesystems root first then by mount point, interfaces
by highest throughput, disks by name, temperatures by source/label, processes by rank).
Process `cpu_pct` follows the `top` convention: `100 %` equals one fully busy logical CPU.

The bundled sample fixture illustrates a 4-core Ubuntu laptop: CPU at `23.4 %` with a
package temperature of `53 °C`, memory at `70.63 %`, a battery at `96 %` (health
`66.94 %`), four real filesystems, three physical disks, three network interfaces and
`312` processes. It is static documentation data, not live telemetry.

---

## Metric sources

Staty only reads standard Linux kernel interfaces — the same sources used by tools such as
Glances, psutil and sysinfo (inspiration for the collection approach). Every path is
resolved beneath `--host-root` (`/` on bare metal, `/host` in the container). Collection
never panics on missing or malformed files; it degrades to `null`, `0` or empty lists.

| Domain | Standard interface(s) |
| --- | --- |
| Host identity | `/etc/os-release` (fallback `/usr/lib/os-release`), `/proc/sys/kernel/osrelease`, `/etc/hostname` (fallback `/proc/sys/kernel/hostname`), `/proc/uptime`, `/proc/stat` `btime` (stable boot time; frozen uptime fallback), `/proc/loadavg`, `/proc/cpuinfo` (`model name` / `Model` / `Hardware` / `Processor`, device-tree model fallback for ARM boards), architecture |
| CPU | `/proc/stat` deltas (total + per-CPU), `/sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq` (fallback `cpuinfo_cur_freq`, kHz → MHz), fallback `/proc/cpuinfo` `cpu MHz` |
| Memory & swap | `/proc/meminfo` (`MemTotal`, `MemAvailable`, `Cached`, `SReclaimable`, `Shmem`, swap fields) |
| Temperatures | `/sys/class/hwmon/hwmon*/temp*_input` (+ `tempN_label`, `tempN_max`, `tempN_crit`), fallback `/sys/class/thermal/thermal_zone*/temp` + `type` |
| Fans & voltages | hwmon `fan*_input` (RPM) and `in*_input` (mV → V) with labels |
| Power & battery | `/sys/class/power_supply/*` (`uevent`/attributes: Mains, system batteries only; `scope=Device` peripherals skipped), RAPL `/sys/class/powercap/intel-rapl*/energy_uj` deltas, hwmon `power*_average` / `power*_input` (µW → W) |
| Filesystems | `/proc/1/mounts` (falls back to `/proc/self/mounts`; describes the host mount namespace when `/proc` is mounted from the host) + `statvfs(3)` via `libc` for each real mount |
| Disk I/O & disks | `/proc/diskstats` deltas (512-byte sectors, IOPS, io ticks), `/sys/block/*`, `/sys/dev/block/<major>:<minor>` symlinks, per-disk hwmon temperature |
| Network | `/proc/1/net/dev` (falls back to `/proc/self/net/dev`; host network namespace when `/proc` is mounted from the host) deltas, `/sys/class/net/<if>/operstate`, `speed` (invalid values → `null`), `wireless` directory |
| Processes | `/proc/<pid>/stat` (utime/stime, state, thread count, start time, RSS pages in one read per process) |

Specifics worth knowing:

- **Battery** percentages aggregate energy-weighted when possible (fallback: simple mean);
  `health_pct = energy_full / energy_full_design × 100`. Drivers exposing only `charge_*`
  (µAh) are converted to energy with `voltage_now`; wireless-peripheral batteries with
  `scope=Device` are ignored.
- **Power draw** prefers the sum of RAPL / hwmon sensor watts, otherwise battery discharge
  power; it is `null` when no real source is available (idle/absent `0 µW` readings are not
  reported as draw).
- **CPU temperature** prefers package/core sensors (`coretemp`, `k10temp`, `zenpower`,
  `cpu_thermal`/`cpu-thermal`, `soc_thermal`, `bcm2835_thermal`, `x86_pkg_temp`), otherwise
  the strongest valid probe. CPU frequency falls back from `scaling_cur_freq` to
  `cpuinfo_cur_freq` and `/proc/cpuinfo` `cpu MHz`, so ARM boards and VMs without cpufreq
  still work.
- **Invalid temperatures** (`≤ 0` or `> 150 000 m°C`) are ignored. Multiple hwmon chips that
  share a driver name (for example two `nvme` drives) get `#2` suffixes so probes are not
  lost; identical probes within one chip are deduplicated.
- **Network** counters come from `/proc/1/net/dev` when host `/proc` is mounted (fallback
  `/proc/self/net/dev`); interfaces enslaved to a bridge/bond/team (`master` link in sysfs)
  are skipped so traffic is counted once at the master.

### Filtering

- **Virtual/pseudo filesystems excluded:** `proc`, `sysfs`, `tmpfs`, `devtmpfs`, `devpts`,
  `cgroup`, `cgroup2`, `securityfs`, `pstore`, `bpf`, `debugfs`, `tracefs`, `configfs`,
  `fusectl`, `mqueue`, `hugetlbfs`, `autofs`, `ramfs`, `squashfs`, `overlay`, `nsfs`,
  `rpc_pipefs`, `efivarfs`, `selinuxfs`, `binfmt_misc`, `fuse.portal`, `fuse.gvfsd-fuse`,
  `fuse.snapfuse`, `fuse.lxcfs`, `lxcfs`, `rootfs`, `devfs`; sources `none`, `udev`, `tmpfs`;
  mount points under `/var/lib/docker/`, `/var/lib/containerd/` or `/var/lib/containers/`;
  unreadable mounts, duplicate mount points, and mounts with zero blocks.
- **Physical disks exclude** `loop*`, `ram*`, `zram*`, `sr*`, `dm-*`, `md*`, `fd*`, `nbd*`,
  `rbd*`, `drbd*`. Device-mapper devices (e.g. `dm-0`) still appear as `disk_name` for their
  filesystems.
- **Network interfaces exclude** `lo` and virtual container/bridge interfaces (`veth*`,
  `br-*`, `docker*`, `virbr*`, `lxcbr*`, `lxdbr*`, `cni*`, `flannel*`, `kube*`, `podman*`,
  `vnet*`, `dummy*`) plus enslaved bridge/bond ports; physical interfaces plus `bond*`,
  `team*`, `tun*`, `tap*`, `wg*`, `tailscale*` and `zt*` are included.

---

## Security & limitations

- **Read-only, least privilege.** The runtime image is `scratch` with a single static
  binary, no shell and no package manager. It runs as `65534:65534`; the compose setup
  additionally uses `read_only: true`, `cap-drop: ALL` and `no-new-privileges`. Staty never
  writes files, opens no listening ports other than `--bind`, and needs no Docker socket,
  host network or privileged mode.
- **The host mount is read-only, but exposes host information.** Mounting `/:/host:ro`
  lets Staty read host `/proc`, `/sys`, `/etc` and filesystem statistics. The HTTP API
  has **no authentication** — expose it only on trusted networks or put it behind an
  authenticating reverse proxy.
- **Kernel permissions still apply.** Some sensors (for example RAPL energy counters or
  certain hwmon/power_supply attributes) may be restricted to root on some systems. As a
  non-root container, those readings then show as unavailable (`null` / `NO PROBE`) rather
  than fabricated.
- **Hardware-dependent sensors.** Temperatures, fans, voltages, batteries and power draw
  only appear when the kernel/drivers expose them. VMs, desktops without hwmon drivers, or
  containers without `/sys` mounted may show few or no probes. Network `speed` and many
  ACPI thermal zones are commonly unavailable or `null`.
- **Mount traversal permissions.** Filesystems are enumerated from the host mount table
  and measured with `statvfs(3)` through the read-only `/host` mount as uid `65534`. A
  mount point below a directory that uid `65534` cannot traverse (for example a `0700`
  parent) is skipped, just as a host `hidepid=` setting can hide processes. Running the
  container as root (`--user 0:0`) with the same read-only mount can see more, at the cost
  of broader read access.
- **Container is Linux; native builds are cross-platform.** The Docker image is Linux and
  reads the **host's** Linux interfaces via `/host`. Native binaries also build and run on
  macOS and Windows; see the compatibility matrix below.
- **Interval and load.** Sampling defaults to `1000 ms` (allowed `250..60000 ms`). Shorter
  intervals update faster but read `/proc` more often; the dashboard refreshes on a
  bounded timer derived from the snapshot's `interval_ms`.
- **No persistence.** All data is in-memory point-in-time snapshots with delta-based rates;
  nothing is stored or logged to disk. Restarting Staty resets rate baselines.

### Compatibility with other systems

Staty targets heterogeneous machines, not just one Linux laptop:

| Platform | Collector | Notes |
| --- | --- | --- |
| **Linux** | Native `procfs`/`sysfs`/`statvfs` (`src/collector.rs`) | Full coverage: hwmon temps/fans/voltages, RAPL/hwmon power, battery `energy_*`/`charge_*`, per-filesystem I/O, Docker host-root mounts (`/:/host:ro`) |
| **macOS** | `sysinfo` + `pmset -g batt` (`src/collector_cross.rs`) | CPU/memory/load, components/temps, disks & APFS volumes, network rates, processes, battery/AC; no fans/voltages |
| **Windows** | `sysinfo` + native Win32 CPU/power + read-only WMI/ATKACPI probe (`src/win_cpu.rs`, `src/win_sensors.rs`, `src/collector_cross.rs`) | CPU usage/breakdown/per-core via `GetSystemTimes` + `NtQuerySystemInformation`, memory, components + ACPI/WMI thermal zones, battery (charge/health/cycles/voltage/power), fans via read-only ASUS ATKACPI (`DSTS`) or `Win32_Fan`, voltage rails via `Win32_VoltageProbe`, disks/filesystems + `Win32_DiskDrive` models, network rates (pseudo WFP/filter adapters excluded), processes; sensor probes refresh in a background thread (~5 s) |

Cross-platform architecture details:

- **Shared everywhere:** data model, HTTP server (tiny_http), gzip static assets, web UI,
  CLI, JSON API and the terminal UI (Unix termios/poll or Windows Console VT mode);
  `NO_COLOR`, UTF-8 and ANSI are honored on both.
- **Linux fleet coverage:** x86_64 and arm64 (Docker multi-arch build from
  `rust:1.89-alpine`), Intel/AMD/ARM CPUs, laptops/desktops/servers/VMs, with or without
  batteries, hwmon sensors, cpufreq, RAPL, multiple NVMe drives, bonds/bridges, etc. Missing
  capabilities degrade to `null` / `NO PROBE` / empty lists; nothing is hardcoded to this
  host's sensor names, core count, mount points or interface names.
- **Cross-platform feature limits:** Windows reports real user/system/idle and per-core CPU
  usage natively (iowait/irq/softirq/steal are Linux-only); macOS keeps the `sysinfo`
  total/user/idle breakdown. Windows thermal/fan/voltage/battery data is best-effort:
  ACPI/WMI thermal zones require firmware support (some systems restrict `MSAcpi` to
  elevated users; the perf-counter fallback is read-only), fan RPM is available on ASUS
  laptops exposing ATKACPI `DSTS` or systems with populated `Win32_Fan`, voltage rails only
  where `Win32_VoltageProbe` exists, and RAPL/hwmon power sensors remain Linux-only.
  Filesystem I/O rates on macOS/Windows come from `sysinfo` disk usage when the OS exposes
  them; optical/virtual filesystems and Windows WFP/QoS pseudo-adapters are filtered by
  name; no sensor data is fabricated — unsupported readings stay `null` / `NO PROBE`.
- **Containers on Linux hosts:** `/:/host:ro` exposes host `/proc`, `/sys`, `/etc` and
  mount paths; host mounts/network counters come from `/proc/1/...` so they are not
  replaced by the container's namespaces. On SELinux-enforcing hosts (Fedora/RHEL), add
  `--security-opt label=disable` to `docker run` (or `security_opt: [no-new-privileges:true, label:disable]`
  in compose) if the bind-mounted host files are denied; avoid `:Z` on `/`, which would
  relabel the host. Rootless Docker/Podman user namespaces may hide root-owned proc/sysfs
  entries; run rootful or with suitable permissions for full coverage.
- **Build verification:** `cargo check --tests --target x86_64-pc-windows-gnu` and
  `cargo check --tests --target aarch64-apple-darwin` both pass, compiling the
  cross-platform collector, Windows Console/Unix TUI paths and their tests; Linux runtime
  behavior is covered by `cargo test` and Docker smoke tests. Native runtime testing on
  macOS/Windows hardware is still recommended before deploying there.
- **Terminal/UI:** the web dashboard is vanilla HTML/CSS/JS with no external assets,
  robust cross-OS system font stacks and responsive layouts from 320 px to wall displays;
  the TUI uses standard ANSI/UTF-8 with `NO_COLOR` support (Windows Terminal/PowerShell
  with VT support for `--tui`). Screen-reader labels, reduced motion and keyboard
  navigation are built in.

---

## Development & testing

```sh
cargo test                         # unit tests (CLI parsing, parsers, TUI helpers)
cargo build --release              # optimized, stripped binary in target/release/staty
cargo run --release -- --help      # CLI help / version check

# Container smoke test: builds staty:smoke, runs on 127.0.0.1:18090, verifies
# /api/healthz, /api/snapshot schema, / (STATY marker) and a 404, then removes its container.
sh -n scripts/smoke-test.sh
scripts/smoke-test.sh

# Overrides: IMAGE, PORT, HOST_IP, HOST_MOUNT, CONTAINER, WAIT_SECONDS, SKIP_BUILD
PORT=18091 IMAGE=staty:dev scripts/smoke-test.sh
SKIP_BUILD=1 scripts/smoke-test.sh

# Compose validation
docker compose config
```

Useful manual checks:

```sh
curl -s http://localhost:8080/api/healthz
curl -s http://localhost:8080/api/snapshot | python3 -m json.tool | less
docker exec -it staty /staty --version
```

The smoke test uses a unique container name (`staty-smoke-$$`) and removes only its own
container via an exit trap; it never touches unrelated containers. `python3` is used for
JSON validation when present and falls back to `grep` checks otherwise.

---

## Performance & footprint

Measured on a 4-core Intel i5-4210U Ubuntu 22.04 host with ~806 host processes / ~2,060
threads (3 trials, median, 6 s steady-state window, 1 s sampling; `scripts/bench.py`):

| Benchmark | Before optimization | Final |
| --- | --- | --- |
| Cold start → `/api/healthz` ready | 1,047.7 ms | **4.4 ms** (~236× faster) |
| Cold start → first real snapshot | 1,048.5 ms | **303 ms** (~3.5× faster) |
| Steady-state CPU | 2.16 % of one core | **0.83 %** of one core |
| Resident memory (RSS, host binary) | 3,348 KiB | **1,392 KiB** (container ~1.3 MiB) |
| `collection_ms` wall time | 27.05 ms median | **9.66 ms** median (max ~26 ms) |
| Container image | 1,626,784 B | **1,258,080 B** (~1.20 MiB) |
| Static binary | ~1.4–1.5 MiB | **1,258,080 B** static musl PIE |
| Web assets (raw / gzip transfer) | 253.8 KB / 55.3 KB pre-minify | **144.0 KB / 38.0 KB** |
| Snapshot JSON payload | 6.3 KB / poll | **6.3 KB** / poll (1 s) |
| TUI idle (debug build) | ~1.2–2.4 % of one core | **0 bytes / 0.0 %** over 2.5 s idle |
| Source lines (repo / app+web) | 14,587 / 13,557 | **7,352 / 5,785** (−49.6 % / −57.3 %) |

Optimizations behind the numbers: immediate server/TUI startup with a 250 ms warm-up
first sample; cached static host/CPU info and hwmon topology; 5 s cadence for the expensive
process scan, power-supply and network-sysfs metadata (rates stay per-sample); native ANSI
TUI replacing ratatui/crossterm; minified and gzip-precompressed embedded web assets; zero
external network calls. Cold-start latency improved by >200× while keeping full 1 s
sampling and all features; steady-state CPU/RSS and image size also dropped substantially
(literal 100× on every steady-state dimension is not physically achievable while still
sampling hundreds of processes on a 1 s cadence).

---

## Architecture

- **One small static binary.** Rust 2021 with `std` threads only — no async runtime, no
  JavaScript framework, no TUI framework, no external assets. Linux dependencies are just
  `serde`/`serde_json`, `tiny_http` and `libc`; macOS/Windows additionally use `sysinfo`
  (target-specific dependency, not compiled into the Linux/Docker binary).
- **Instant-start pipeline.** `main` parses CLI flags and environment defaults, preflights
  `--host-root`, publishes a placeholder snapshot and starts the HTTP server or TUI
  immediately. A sampler thread captures collector baselines and publishes the first real
  snapshot after a short ~150 ms warm-up delta, then continues at the configured interval.
  The HTTP server and TUI are pure readers of the shared `Arc<RwLock<Snapshot>>`.
- **Collector** (`src/collector.rs`). Resolves all `/proc`, `/sys`, `/etc` reads and
  `statvfs(3)` calls relative to `--host-root`; keeps delta bookkeeping between samples and
  parses kernel text formats defensively. Hot-path optimizations: static host/CPU identity
  and hwmon topology are cached at startup; the expensive per-process `/proc` scan runs every
  ~5 s with process CPU% averaged over that window; power-supply, network-sysfs and RAPL
  metadata are refreshed on a slower cadence; hwmon reads only dynamic input files per tick.
- **HTTP server** (`src/server.rs`). One blocking `tiny_http` server thread; clones the
  snapshot quickly and releases the lock before serializing/writing. Serves embedded
  `web/` files and JSON API routes with security headers, gzip-negotiated static assets
  (pre-compressed `.gz` embedded alongside the raw fallback) and `Vary: Accept-Encoding`.
- **Web dashboard** (`web/`). Minified, embedded static assets with 60 s trends, live canvas
  waveforms, alarm engine, accessible event log and customize dialog; polls `/api/snapshot`.
- **Terminal UI** (`src/tui.rs`). Compact native ANSI implementation (~1000 lines, no
  TUI framework): Unix termios/`poll(2)` and Windows Console VT processing/`_kbhit`
  backends, raw-mode/alternate-screen RAII guard, truecolor SGR (monochrome with
  `NO_COLOR`), auto-ranged braille waveforms, responsive 80×24 and wide layouts, local
  history ring, keyboard quit (`q`, `Esc`, `Ctrl-C`).
- **Container.** Multi-stage build: compile `--release --locked` on `rust:1.89-alpine`
  (static musl binary) → copy `/build/target/release/staty` into `scratch` as `/staty`,
  run as `65534:65534`.

---

## Project structure

```
.
├── Cargo.toml / Cargo.lock     Pinned dependencies; release profile optimizes for size
├── Dockerfile                  Multi-stage rust:1.89-alpine → scratch image
├── docker-compose.yml          Hardened service (read-only host mount, dropped caps, …)
├── .dockerignore               Minimal build context (Cargo files, src/, web/)
├── scripts/
│   ├── smoke-test.sh           Container build + HTTP smoke test with cleanup trap
│   └── bench.py                Cold-start / CPU / RSS / collection benchmark helper
├── src/
│   ├── main.rs                 CLI/env parsing, mode selection, sampler thread
│   ├── model.rs                Shared Snapshot/JSON data model (schema_version = 1)
│   ├── collector.rs            Linux procfs/sysfs/statvfs collector with cached topology
│   ├── collector_cross.rs      macOS/Windows sysinfo + native power collector
│   ├── server.rs               tiny_http server + gzip-negotiated embedded assets + JSON API
│   └── tui.rs                  native ANSI terminal UI (Unix termios / Windows Console)
├── web/
│   ├── index.html              Minified embedded dashboard markup
│   ├── style.css               Minified minimal clinical monitor theme
│   ├── app.js                  Minified live charts, tiles, alarms, customize dialog
│   ├── *.gz                    Pre-compressed copies served when Accept-Encoding allows gzip
│   └── favicon.svg             Calm teal pulse mark
├── docs/
│   ├── CONTRACT.md             Architecture, data/API contract and platform notes
│   ├── sample_snapshot.json    Illustrative snapshot fixture (used by tests/docs)
│   └── screenshots/            Final UI screenshots used in this README
├── LICENSE                     MIT license
└── README.md
```

The binary embeds `web/` (raw and pre-compressed) at compile time with `include_str!` /
`include_bytes!`, which is why the runtime image needs only `/staty`. `docs/`, `scripts/`
and this README stay in the repository and are excluded from the Docker build context.

---

## License

MIT
