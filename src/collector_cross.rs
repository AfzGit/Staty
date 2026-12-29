//! Cross-platform collector for macOS, Windows and other non-Linux targets.
//!
//! Built on the `sysinfo` crate (CPU, memory, disks, networks, components,
//! processes and host identity) plus platform probes:
//! - macOS: `/usr/bin/pmset -g batt`
//! - Windows: native `GetSystemTimes`/`NtQuerySystemInformation` CPU sampler,
//!   `kernel32!GetSystemPowerStatus` and the read-only WMI/ATKACPI sensor probe
//!   in `win_sensors.rs` (thermal zones, fans, voltages, battery, disk models).
//!
//! The Linux collector in `collector.rs` stays the richer default on Linux
//! (hwmon fans/voltages, RAPL, host-root Docker mounts, per-process deltas).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sysinfo::{
    Components, CpuRefreshKind, DiskKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind,
    ProcessStatus, ProcessesToUpdate, RefreshKind, System,
};

use crate::model::{
    BatteryStats, CoreStats, CpuStats, DiskStats, FanReading, FilesystemStats, HostInfo,
    MemoryStats, NetworkInterface, NetworkStats, PowerStats, ProcessInfo, ProcessStats, Snapshot,
    TemperatureReading, VoltageReading, SCHEMA_VERSION,
};
use crate::win_sensors::WindowsProbeRunner;

const PROCESS_REFRESH: Duration = Duration::from_secs(5);
const SLOW_REFRESH: Duration = Duration::from_secs(5);

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 { 0.0 } else { r }
}

fn clamp_pct(v: f64) -> f64 {
    if !v.is_finite() { 0.0 } else { round2(v.clamp(0.0, 100.0)) }
}

#[derive(Clone, Copy, Default)]
struct NetSample {
    rx: u64,
    tx: u64,
    rx_packets: u64,
    tx_packets: u64,
    rx_errors: u64,
    tx_errors: u64,
}

pub struct Collector {
    sys: System,
    cpu_sampler: crate::win_cpu::CpuSampler,
    win_probe: Option<WindowsProbeRunner>,
    disks: Disks,
    networks: Networks,
    components: Components,
    prev_net: HashMap<String, NetSample>,
    temperatures: Vec<TemperatureReading>,
    power: PowerStats,
    proc_cache: ProcessStats,
    proc_ready: bool,
    proc_elapsed: Duration,
    slow_elapsed: Duration,
    slow_ready: bool,
}

impl Collector {
    /// `host_root` is only meaningful to the Linux collector; accepted here so
    /// the cross-platform API stays identical.
    pub fn new(_host_root: &Path) -> Result<Self, String> {
        let mut sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        );
        sys.refresh_cpu_usage();
        sys.refresh_cpu_frequency();
        sys.refresh_memory();
        // Baseline process CPU counters so the first sample has real usage.
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let disks = Disks::new_with_refreshed_list();
        let networks = Networks::new_with_refreshed_list();
        let components = Components::new_with_refreshed_list();
        let prev_net = networks
            .list()
            .iter()
            .map(|(name, data)| {
                (
                    name.clone(),
                    NetSample {
                        rx: data.total_received(),
                        tx: data.total_transmitted(),
                        rx_packets: data.total_packets_received(),
                        tx_packets: data.total_packets_transmitted(),
                        rx_errors: data.total_errors_on_received(),
                        tx_errors: data.total_errors_on_transmitted(),
                    },
                )
            })
            .collect();
        let mut cpu_sampler = crate::win_cpu::CpuSampler::new();
        // Prime the native Windows CPU baseline during construction so the first
        // collect() after the startup warmup already has a real delta (no-op on
        // targets where the native sampler is unavailable).
        let _ = cpu_sampler.sample();
        let win_probe = WindowsProbeRunner::start();
        Ok(Self {
            sys,
            cpu_sampler,
            win_probe,
            disks,
            networks,
            components,
            prev_net,
            temperatures: Vec::new(),
            power: PowerStats::default(),
            proc_cache: ProcessStats::default(),
            proc_ready: false,
            proc_elapsed: Duration::ZERO,
            slow_elapsed: Duration::ZERO,
            slow_ready: false,
        })
    }

    pub fn collect(&mut self, elapsed: Duration) -> Snapshot {
        let started = Instant::now();
        let secs = elapsed.as_secs_f64();
        let valid_secs = secs.is_finite() && secs > 0.0;
        let interval_ms = (elapsed.as_millis().min(u64::MAX as u128) as u64).max(1);
        // Cheap non-blocking clone of the latest background Windows sensor probe
        // (empty default on macOS/other targets where the runner is absent).
        let win_probe = self
            .win_probe
            .as_ref()
            .map(|runner| runner.latest())
            .unwrap_or_default();

        // ── CPU ──
        // Native Windows CPU sampler (no-op/None on other targets). sysinfo is
        // still refreshed for fallback usage, frequencies and CPU brand metadata.
        let win_cpu_sample = self.cpu_sampler.sample();
        self.sys.refresh_cpu_usage();
        self.sys.refresh_cpu_frequency();
        let cpus = self.sys.cpus();
        let mut per_core: Vec<CoreStats> = cpus
            .iter()
            .enumerate()
            .map(|(id, cpu)| CoreStats {
                id,
                usage_pct: clamp_pct(cpu.cpu_usage() as f64),
                frequency_mhz: if cpu.frequency() > 0 {
                    Some(round2(cpu.frequency() as f64))
                } else {
                    None
                },
            })
            .collect();
        per_core.sort_by_key(|c| c.id);
        let mut usage_pct = clamp_pct(self.sys.global_cpu_usage() as f64);
        let mut user_pct = usage_pct;
        let mut system_pct = 0.0;
        let mut idle_pct = clamp_pct(100.0 - usage_pct);
        if let Some(sample) = win_cpu_sample {
            usage_pct = clamp_pct(sample.total.usage_pct);
            user_pct = clamp_pct(sample.total.user_pct);
            system_pct = clamp_pct(sample.total.system_pct);
            idle_pct = clamp_pct(sample.total.idle_pct);
            if !sample.per_core.is_empty() {
                if sample.per_core.len() == per_core.len() {
                    for (core, usage) in per_core.iter_mut().zip(sample.per_core.iter()) {
                        core.usage_pct = clamp_pct(*usage);
                    }
                } else {
                    let previous = per_core;
                    per_core = sample
                        .per_core
                        .iter()
                        .enumerate()
                        .map(|(id, usage)| CoreStats {
                            id,
                            usage_pct: clamp_pct(*usage),
                            frequency_mhz: previous.get(id).and_then(|c| c.frequency_mhz),
                        })
                        .collect();
                }
            }
        }
        let freqs: Vec<f64> = per_core.iter().filter_map(|c| c.frequency_mhz).collect();
        let frequency_mhz = if freqs.is_empty() {
            None
        } else {
            Some(round2(freqs.iter().sum::<f64>() / freqs.len() as f64))
        };
        let logical_cpus = per_core.len().max(1);
        let cpu_model = cpus
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                cpus.first().map(|c| c.name().to_string()).unwrap_or_default()
            });

        // ── Memory ──
        self.sys.refresh_memory();
        let mem_total = self.sys.total_memory();
        let mem_used = self.sys.used_memory().min(mem_total);
        let mem_available = self.sys.available_memory().min(mem_total);
        let mem_free = self.sys.free_memory().min(mem_total);
        let swap_total = self.sys.total_swap();
        let swap_used = self.sys.used_swap().min(swap_total);
        let memory = MemoryStats {
            total_bytes: mem_total,
            used_bytes: mem_used,
            available_bytes: mem_available,
            free_bytes: mem_free,
            buffers_bytes: 0,
            cached_bytes: 0,
            used_pct: if mem_total > 0 {
                clamp_pct(mem_used as f64 / mem_total as f64 * 100.0)
            } else {
                0.0
            },
            swap_total_bytes: swap_total,
            swap_used_bytes: swap_used,
            swap_pct: if swap_total > 0 {
                clamp_pct(swap_used as f64 / swap_total as f64 * 100.0)
            } else {
                0.0
            },
        };

        // ── Slow domain: components, power, process table ──
        self.slow_elapsed += elapsed;
        if !self.slow_ready || self.slow_elapsed >= SLOW_REFRESH {
            self.components.refresh(true);
            self.temperatures = self
                .components
                .list()
                .iter()
                .filter_map(|comp| {
                    let current = comp.temperature()? as f64;
                    if !current.is_finite() || current <= 0.0 || current > 150.0 {
                        return None;
                    }
                    Some(TemperatureReading {
                        label: comp.label().trim().to_string(),
                        source: "sysinfo".to_string(),
                        current_c: round2(current),
                        high_c: comp.max().map(|v| round2(v as f64)).filter(|v| *v > 0.0),
                        critical_c: comp
                            .critical()
                            .map(|v| round2(v as f64))
                            .filter(|v| *v > 0.0),
                    })
                })
                .collect();
            self.temperatures.sort_by(|a, b| {
                a.source
                    .cmp(&b.source)
                    .then_with(|| a.label.cmp(&b.label))
            });
            self.temperatures.dedup_by(|a, b| a.label == b.label && a.source == b.source);
            self.power = read_platform_power();
            self.slow_elapsed = Duration::ZERO;
            self.slow_ready = true;
        }
        // Merge WMI thermal probes with the sysinfo components fallback.
        let mut temperatures = self.temperatures.clone();
        for reading in &win_probe.temperatures {
            if !temperatures
                .iter()
                .any(|t| t.source == reading.source && t.label.eq_ignore_ascii_case(&reading.label))
            {
                temperatures.push(reading.clone());
            }
        }
        temperatures.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        temperatures.dedup_by(|a, b| a.label == b.label && a.source == b.source);
        let cpu_temperature = select_cpu_temperature(&temperatures);
        let cpu = CpuStats {
            usage_pct,
            user_pct,
            system_pct,
            iowait_pct: 0.0,
            irq_pct: 0.0,
            softirq_pct: 0.0,
            steal_pct: 0.0,
            idle_pct,
            frequency_mhz,
            temperature_c: cpu_temperature,
            per_core,
        };

        // ── Host identity ──
        let load = System::load_average();
        let host = HostInfo {
            hostname: System::host_name().unwrap_or_default(),
            os_name: System::long_os_version()
                .or_else(System::name)
                .unwrap_or_default(),
            kernel_version: System::kernel_version().unwrap_or_default(),
            architecture: System::cpu_arch(),
            cpu_model,
            logical_cpus,
            uptime_secs: System::uptime(),
            boot_time: System::boot_time(),
            load_avg: [
                round2(load.one),
                round2(load.five),
                round2(load.fifteen),
            ],
        };

        // ── Disks / filesystems ──
        self.disks.refresh(true);
        let mut filesystems: Vec<FilesystemStats> = Vec::new();
        let mut disks: Vec<DiskStats> = Vec::new();
        let mut seen_disks: HashSet<String> = HashSet::new();
        for disk in self.disks.list() {
            let mount_point = disk.mount_point().to_string_lossy().into_owned();
            if mount_point.is_empty() {
                continue;
            }
            let fs_type_raw = disk.file_system().to_string_lossy().into_owned();
            if is_virtual_fs(&fs_type_raw.to_ascii_lowercase()) {
                continue;
            }
            let total = disk.total_space();
            if total == 0 {
                continue;
            }
            let available = disk.available_space().min(total);
            let used = total.saturating_sub(available);
            let denom = used.saturating_add(available);
            let used_pct = if denom > 0 {
                clamp_pct(used as f64 / denom as f64 * 100.0)
            } else {
                0.0
            };
            let device = disk.name().to_string_lossy().into_owned();
            let usage = disk.usage();
            let read_bps = if valid_secs {
                round2(usage.read_bytes as f64 / secs)
            } else {
                0.0
            };
            let write_bps = if valid_secs {
                round2(usage.written_bytes as f64 / secs)
            } else {
                0.0
            };
            filesystems.push(FilesystemStats {
                mount_point: mount_point.clone(),
                device: device.clone(),
                fs_type: if fs_type_raw.is_empty() {
                    "unknown".to_string()
                } else {
                    fs_type_raw
                },
                total_bytes: total,
                used_bytes: used,
                available_bytes: available,
                used_pct,
                read_only: disk.is_read_only(),
                disk_name: Some(device.clone()),
                read_bytes_per_s: read_bps,
                write_bytes_per_s: write_bps,
                read_iops: 0.0,
                write_iops: 0.0,
                io_util_pct: None,
                temperature_c: None,
            });
            if seen_disks.insert(device.clone()) {
                let rotational = match disk.kind() {
                    DiskKind::HDD => Some(true),
                    DiskKind::SSD => Some(false),
                    DiskKind::Unknown(_) => None,
                };
                disks.push(DiskStats {
                    name: device,
                    model: lookup_disk_model(&win_probe.disk_models, total),
                    size_bytes: total,
                    rotational,
                    read_bytes_per_s: read_bps,
                    write_bytes_per_s: write_bps,
                    read_iops: 0.0,
                    write_iops: 0.0,
                    io_util_pct: 0.0,
                    temperature_c: None,
                });
            }
        }
        filesystems.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        disks.sort_by(|a, b| a.name.cmp(&b.name));

        // ── Network ──
        self.networks.refresh(true);
        let mut interfaces: Vec<NetworkInterface> = Vec::new();
        let mut new_prev: HashMap<String, NetSample> = HashMap::new();
        for (name, data) in self.networks.list() {
            if !include_interface(name) {
                continue;
            }
            let cur = NetSample {
                rx: data.total_received(),
                tx: data.total_transmitted(),
                rx_packets: data.total_packets_received(),
                tx_packets: data.total_packets_transmitted(),
                rx_errors: data.total_errors_on_received(),
                tx_errors: data.total_errors_on_transmitted(),
            };
            let prev = self.prev_net.get(name).copied().unwrap_or_default();
            let rate = |delta: u64| {
                if valid_secs {
                    round2(delta as f64 / secs)
                } else {
                    0.0
                }
            };
            interfaces.push(NetworkInterface {
                name: name.clone(),
                operstate: "unknown".to_string(),
                speed_mbps: None,
                wireless: guess_wireless(name),
                rx_bytes_total: cur.rx,
                tx_bytes_total: cur.tx,
                rx_bytes_per_s: rate(cur.rx.saturating_sub(prev.rx)),
                tx_bytes_per_s: rate(cur.tx.saturating_sub(prev.tx)),
                rx_packets_total: cur.rx_packets,
                tx_packets_total: cur.tx_packets,
                rx_packets_per_s: rate(cur.rx_packets.saturating_sub(prev.rx_packets)),
                tx_packets_per_s: rate(cur.tx_packets.saturating_sub(prev.tx_packets)),
                rx_errors: cur.rx_errors,
                tx_errors: cur.tx_errors,
            });
            new_prev.insert(name.clone(), cur);
        }
        self.prev_net = new_prev;
        interfaces.sort_by(|a, b| {
            let a_key = a.rx_bytes_per_s.max(a.tx_bytes_per_s);
            let b_key = b.rx_bytes_per_s.max(b.tx_bytes_per_s);
            b_key
                .total_cmp(&a_key)
                .then_with(|| a.name.cmp(&b.name))
        });
        let rx_total: f64 = interfaces.iter().map(|i| i.rx_bytes_per_s).sum();
        let tx_total: f64 = interfaces.iter().map(|i| i.tx_bytes_per_s).sum();
        let network = NetworkStats {
            rx_bytes_per_s: round2(rx_total),
            tx_bytes_per_s: round2(tx_total),
            interfaces,
        };

        // ── Processes (cached; refreshed every ~5 s) ──
        self.proc_elapsed += elapsed;
        let processes = if !self.proc_ready || self.proc_elapsed >= PROCESS_REFRESH {
            self.sys.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing()
                    .with_cpu()
                    .with_memory()
                    .with_tasks(),
            );
            let mut infos: Vec<ProcessInfo> = Vec::new();
            let mut running = 0usize;
            let mut sleeping = 0usize;
            let mut threads = 0usize;
            for process in self.sys.processes().values() {
                let status = process.status();
                if status == ProcessStatus::Run {
                    running += 1;
                } else if matches!(status, ProcessStatus::Sleep | ProcessStatus::Idle) {
                    sleeping += 1;
                }
                threads = threads.saturating_add(process.tasks().map(|t| t.len()).unwrap_or(1));
                let mem_bytes = process.memory();
                infos.push(ProcessInfo {
                    pid: process.pid().as_u32(),
                    name: process.name().to_string_lossy().into_owned(),
                    cpu_pct: round2(process.cpu_usage() as f64),
                    mem_bytes,
                    mem_pct: if mem_total > 0 {
                        clamp_pct(mem_bytes as f64 / mem_total as f64 * 100.0)
                    } else {
                        0.0
                    },
                });
            }
            let total = infos.len();
            let mut top_cpu = infos.clone();
            top_cpu.sort_by(|a, b| {
                b.cpu_pct
                    .total_cmp(&a.cpu_pct)
                    .then_with(|| b.mem_bytes.cmp(&a.mem_bytes))
                    .then_with(|| a.pid.cmp(&b.pid))
            });
            top_cpu.truncate(6);
            let mut top_mem = infos;
            top_mem.sort_by(|a, b| {
                b.mem_bytes
                    .cmp(&a.mem_bytes)
                    .then_with(|| b.cpu_pct.total_cmp(&a.cpu_pct))
                    .then_with(|| a.pid.cmp(&b.pid))
            });
            top_mem.truncate(6);
            let result = ProcessStats {
                total,
                running,
                sleeping,
                threads,
                top_cpu,
                top_mem,
            };
            self.proc_elapsed = Duration::ZERO;
            self.proc_ready = true;
            self.proc_cache = result.clone();
            result
        } else {
            self.proc_cache.clone()
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let power = merge_platform_power(self.power.clone(), win_probe.power.clone());
        let fans: Vec<FanReading> = win_probe.fans;
        let voltages: Vec<VoltageReading> = win_probe.voltages;
        Snapshot {
            schema_version: SCHEMA_VERSION,
            timestamp,
            interval_ms,
            collection_ms: round2(started.elapsed().as_secs_f64() * 1000.0),
            host,
            cpu,
            memory,
            temperatures,
            fans,
            voltages,
            power,
            filesystems,
            disks,
            network,
            processes,
        }
    }
}

/// Combine the native platform power reading with the Windows WMI battery/AC
/// probe. WMI supplies richer battery detail (health, cycles, voltage, power);
/// the native `GetSystemPowerStatus` AC flag is preferred when present.
fn merge_platform_power(native: PowerStats, probe: Option<PowerStats>) -> PowerStats {
    let Some(mut wmi) = probe else {
        return native;
    };
    let ac_online = native.ac_online.or(wmi.ac_online);
    if !wmi.batteries.is_empty() {
        wmi.ac_online = ac_online;
        return wmi;
    }
    if native.battery_present {
        let mut merged = native;
        if merged.ac_online.is_none() {
            merged.ac_online = ac_online;
        }
        return merged;
    }
    wmi.ac_online = ac_online;
    wmi
}

/// Match a `Win32_DiskDrive` model to a sysinfo disk: exact size first, then a
/// close match within 1% / 256 MiB for sector-rounding differences.
fn lookup_disk_model(models: &[(u64, String)], size: u64) -> Option<String> {
    if size == 0 || models.is_empty() {
        return None;
    }
    if let Some((_, model)) = models.iter().find(|(bytes, _)| *bytes == size) {
        return Some(model.clone());
    }
    let tolerance = (size / 100).min(256 * 1024 * 1024).max(1024 * 1024);
    models
        .iter()
        .filter(|(bytes, _)| bytes.abs_diff(size) <= tolerance)
        .min_by_key(|(bytes, _)| bytes.abs_diff(size))
        .map(|(_, model)| model.clone())
}

fn select_cpu_temperature(temps: &[TemperatureReading]) -> Option<f64> {
    if temps.is_empty() {
        return None;
    }
    let preferred = temps.iter().find(|t| {
        let l = t.label.to_ascii_lowercase();
        l.contains("package") || l.contains("cpu") || l.contains("soc") || l.contains("tctl")
    });
    preferred
        .or_else(|| temps.iter().max_by(|a, b| a.current_c.total_cmp(&b.current_c)))
        .map(|t| round2(t.current_c))
}

fn is_virtual_fs(fs: &str) -> bool {
    matches!(
        fs,
        "" | "devfs"
            | "autofs"
            | "proc"
            | "procfs"
            | "sysfs"
            | "tmpfs"
            | "devtmpfs"
            | "overlay"
            | "squashfs"
            | "nullfs"
            | "lxcfs"
            | "ramfs"
            | "cgroup"
            | "cgroup2"
            | "fuse.portal"
            | "fuse.gvfsd-fuse"
            | "fuse.snapfuse"
            | "fuse.lxcfs"
    )
}

fn include_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "lo" || lower == "lo0" || lower.contains("loopback") {
        return false;
    }
    let excluded_prefixes = [
        "veth", "docker", "br-", "virbr", "lxcbr", "lxdbr", "cni", "flannel", "kube",
        "podman", "vnet", "dummy", "vethernet", "pseudo", "awdl", "llw", "anpi", "gif",
        "stf",
    ];
    if excluded_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return false;
    }
    // Windows filter/pseudo adapters (WFP, LightWeight Filter, QoS, tunnels,
    // Npcap loopback). Real adapters like "Wi-Fi", "Ethernet" and
    // "Local Area Connection* 1" are kept.
    if lower.starts_with("wfp")
        || lower.contains("-wfp")
        || lower.contains(" wfp ")
        || lower.contains("wfp native")
        || lower.contains("lightweight filter")
        || lower.contains("native mac layer")
        || lower.contains("qos packet scheduler")
        || lower.contains("kernel debug")
        || lower.contains("pseudo")
        || lower.contains("teredo")
        || lower.contains("isatap")
        || lower.contains("6to4")
        || lower.contains("npcap")
        || lower.contains("npf loopback")
    {
        return false;
    }
    true
}

fn guess_wireless(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("wl") || lower.contains("wi-fi") || lower.contains("wlan") || lower.contains("wireless")
}

// ───────────────────────────── platform power ───────────────────────────────

#[cfg(target_os = "macos")]
fn read_platform_power() -> PowerStats {
    use std::process::Command;
    match Command::new("/usr/bin/pmset").args(["-g", "batt"]).output() {
        Ok(out) => parse_pmset_batt(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => PowerStats::default(),
    }
}

#[cfg(target_os = "windows")]
fn read_platform_power() -> PowerStats {
    let mut raw: WinPower = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetSystemPowerStatus(&mut raw) } != 0;
    if ok {
        parse_windows_power(raw.ac_line_status, raw.battery_flag, raw.battery_life_percent, raw.battery_life_time)
    } else {
        PowerStats::default()
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn read_platform_power() -> PowerStats {
    PowerStats::default()
}

#[cfg(windows)]
#[repr(C)]
struct WinPower {
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    system_status_flag: u8,
    battery_life_time: u32,
    battery_full_life_time: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemPowerStatus(status: *mut WinPower) -> i32;
}

#[cfg(any(target_os = "macos", test))]
fn parse_pmset_batt(text: &str) -> PowerStats {
    let mut power = PowerStats::default();
    let lower = text.to_ascii_lowercase();
    if lower.contains("ac power") || lower.contains("battery power") {
        power.ac_online = Some(lower.contains("ac power"));
    }
    for line in text.lines() {
        let Some(pct_pos) = line.find('%') else {
            continue;
        };
        let Some(pct) = line[..pct_pos]
            .split_whitespace()
            .last()
            .and_then(|s| s.parse::<f64>().ok())
        else {
            continue;
        };
        let name = line
            .split_whitespace()
            .next()
            .unwrap_or("BAT0")
            .trim_start_matches('-')
            .to_string();
        let after = line[pct_pos + 1..].trim_start_matches(';').trim();
        let status_raw = after.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        let status = match status_raw.as_str() {
            "charging" | "finishing charge" => "Charging",
            "discharging" => "Discharging",
            "charged" | "full" => "Full",
            "ac attached" | "not charging" => "Not charging",
            _ => "Unknown",
        }
        .to_string();
        let time_remaining_secs = after
            .find(" remaining")
            .and_then(|idx| after[..idx].split_whitespace().last())
            .and_then(|tok| {
                let (h, m) = tok.split_once(':')?;
                Some(h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60)
            });
        power.batteries.push(BatteryStats {
            name: name.clone(),
            status,
            capacity_pct: Some(round2(pct.clamp(0.0, 100.0))),
            energy_now_wh: None,
            energy_full_wh: None,
            energy_full_design_wh: None,
            power_w: None,
            voltage_v: None,
            cycle_count: None,
            health_pct: None,
            time_remaining_secs,
        });
    }
    power.battery_present = !power.batteries.is_empty();
    if let Some(first) = power.batteries.first() {
        power.battery_pct = first.capacity_pct;
        power.battery_status = Some(first.status.clone());
    }
    power
}

#[cfg(any(windows, test))]
fn parse_windows_power(ac: u8, battery_flag: u8, pct: u8, life_secs: u32) -> PowerStats {
    let mut power = PowerStats::default();
    power.ac_online = match ac {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    // BatteryFlag == 0 means "capacity unknown", not "no battery"; only 128
    // (no system battery) or an unknown percentage means the pack is absent.
    let no_battery = battery_flag == 128 || battery_flag == 255 || pct == 255;
    if !no_battery {
        let status = if battery_flag & 8 != 0 {
            "Charging"
        } else if pct >= 100 {
            "Full"
        } else if power.ac_online == Some(true) {
            "Not charging"
        } else {
            "Discharging"
        }
        .to_string();
        let capacity = round2(pct.min(100) as f64);
        power.batteries.push(BatteryStats {
            name: "BAT0".to_string(),
            status: status.clone(),
            capacity_pct: Some(capacity),
            energy_now_wh: None,
            energy_full_wh: None,
            energy_full_design_wh: None,
            power_w: None,
            voltage_v: None,
            cycle_count: None,
            health_pct: None,
            time_remaining_secs: (life_secs > 0 && life_secs != u32::MAX)
                .then_some(life_secs as u64),
        });
        power.battery_present = true;
        power.battery_pct = Some(capacity);
        power.battery_status = Some(status);
    }
    power
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_pmset_output() {
        let text = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1234567)\t85%; discharging; 4:12 remaining present: true\n";
        let p = parse_pmset_batt(text);
        assert_eq!(p.ac_online, Some(false));
        assert!(p.battery_present);
        assert_eq!(p.battery_pct, Some(85.0));
        assert_eq!(p.battery_status.as_deref(), Some("Discharging"));
        assert_eq!(p.batteries.len(), 1);
        assert_eq!(p.batteries[0].time_remaining_secs, Some(4 * 3600 + 12 * 60));
    }

    #[test]
    fn parses_macos_pmset_ac_full() {
        let text = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; (no estimate) present: true\n";
        let p = parse_pmset_batt(text);
        assert_eq!(p.ac_online, Some(true));
        assert_eq!(p.battery_pct, Some(100.0));
        assert_eq!(p.battery_status.as_deref(), Some("Full"));
        assert_eq!(p.batteries[0].time_remaining_secs, None);
    }

    #[test]
    fn parses_windows_power_status() {
        let p = parse_windows_power(0, 0, 76, 5400);
        assert_eq!(p.ac_online, Some(false));
        assert_eq!(p.battery_pct, Some(76.0));
        assert_eq!(p.battery_status.as_deref(), Some("Discharging"));
        assert_eq!(p.batteries[0].time_remaining_secs, Some(5400));

        let charging = parse_windows_power(1, 8, 60, u32::MAX);
        assert_eq!(charging.ac_online, Some(true));
        assert_eq!(charging.battery_status.as_deref(), Some("Charging"));
        assert_eq!(charging.batteries[0].time_remaining_secs, None);

        let no_battery = parse_windows_power(1, 128, 255, u32::MAX);
        assert!(!no_battery.battery_present);
        assert!(no_battery.batteries.is_empty());
    }

    #[test]
    fn virtual_fs_and_interface_filters() {
        for fs in ["tmpfs", "devfs", "overlay", "squashfs", "fuse.portal"] {
            assert!(is_virtual_fs(fs), "{fs}");
        }
        for fs in ["apfs", "ext4", "ntfs", "exfat", "zfs"] {
            assert!(!is_virtual_fs(fs), "{fs}");
        }
        for name in ["lo", "lo0", "veth0", "docker0", "en0", "eth0", "enp0s3", "Wi-Fi", "utun0"] {
            let keep = include_interface(name);
            if matches!(name, "lo" | "lo0" | "veth0" | "docker0") {
                assert!(!keep, "{name}");
            } else {
                assert!(keep, "{name}");
            }
        }
    }

    #[test]
    fn windows_pseudo_interfaces_are_filtered() {
        for name in [
            "Wi-Fi-WFP Native MAC Layer LightWeight Filter-0000",
            "Ethernet-WFP Native MAC Layer LightWeight Filter-0001",
            "WFP Native MAC Layer LightWeight Filter-0000",
            "WFP LightWeight Filter",
            "Ethernet-QoS Packet Scheduler-0000",
            "Kernel Debug Network Adapter",
            "Teredo Tunneling Pseudo-Interface",
            "Microsoft ISATAP Adapter",
            "Microsoft 6to4 Adapter",
            "Npcap Loopback Adapter",
            "NPF LoopBack",
            "Local Area Connection* 1-WFP Native MAC Layer LightWeight Filter-0000",
        ] {
            assert!(!include_interface(name), "should filter pseudo adapter {name}");
        }
        for name in [
            "Wi-Fi",
            "Ethernet",
            "Local Area Connection* 1",
            "Hyper-V Virtual Ethernet Adapter",
            "Tailscale",
            "WireGuard Tunnel",
            "en0",
            "eth0",
            "utun0",
        ] {
            assert!(include_interface(name), "should keep real interface {name}");
        }
    }

    #[test]
    fn cpu_temperature_prefers_cpu_label() {
        let probe = |label: &str, c: f64| TemperatureReading {
            label: label.to_string(),
            source: "sysinfo".to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        };
        let temps = vec![probe("NVMe", 70.0), probe("CPU Package", 55.0)];
        assert_eq!(select_cpu_temperature(&temps), Some(55.0));
        assert_eq!(select_cpu_temperature(&[probe("NVMe", 70.0)]), Some(70.0));
        assert_eq!(select_cpu_temperature(&[]), None);
    }

    #[test]
    fn merges_wmi_battery_power_with_native_ac_flag() {
        let native = PowerStats {
            ac_online: Some(true),
            battery_present: false,
            ..PowerStats::default()
        };
        let mut wmi = PowerStats {
            ac_online: Some(false),
            battery_present: true,
            battery_pct: Some(82.0),
            battery_status: Some("Discharging".to_string()),
            ..PowerStats::default()
        };
        wmi.batteries.push(BatteryStats {
            name: "BAT0".to_string(),
            status: "Discharging".to_string(),
            capacity_pct: Some(82.0),
            ..BatteryStats::default()
        });

        let merged = merge_platform_power(native.clone(), Some(wmi.clone()));
        assert_eq!(merged.ac_online, Some(true));
        assert!(merged.battery_present);
        assert_eq!(merged.battery_pct, Some(82.0));
        assert_eq!(merged.batteries.len(), 1);

        // Without WMI probe data the native reading passes through untouched.
        let passthrough = merge_platform_power(native.clone(), None);
        assert_eq!(passthrough.ac_online, Some(true));
        assert!(!passthrough.battery_present);

        // WMI AC-only data on a desktop keeps AC state with no battery.
        let ac_only = PowerStats {
            ac_online: Some(true),
            ..PowerStats::default()
        };
        let desktop = merge_platform_power(PowerStats::default(), Some(ac_only));
        assert_eq!(desktop.ac_online, Some(true));
        assert!(!desktop.battery_present);

        // Native battery data is kept when WMI has only AC info.
        let native_battery = PowerStats {
            ac_online: Some(false),
            battery_present: true,
            battery_pct: Some(64.0),
            batteries: wmi.batteries,
            ..PowerStats::default()
        };
        let keep_native = merge_platform_power(native_battery, Some(PowerStats {
            ac_online: Some(true),
            ..PowerStats::default()
        }));
        assert_eq!(keep_native.ac_online, Some(false));
        assert!(keep_native.battery_present);
        assert_eq!(keep_native.battery_pct, Some(64.0));
    }

    #[test]
    fn matches_disk_models_by_size_or_close_geometry() {
        let models = vec![
            (512_110_190_592u64, "NVMe A".to_string()),
            (240_057_314_304u64, "SATA B".to_string()),
        ];
        assert_eq!(
            lookup_disk_model(&models, 512_110_190_592),
            Some("NVMe A".to_string())
        );
        assert_eq!(
            lookup_disk_model(&models, 240_057_314_304 - 1024),
            Some("SATA B".to_string())
        );
        assert_eq!(lookup_disk_model(&models, 100_000_000_000), None);
        assert_eq!(lookup_disk_model(&[], 512_110_190_592), None);
    }
}
