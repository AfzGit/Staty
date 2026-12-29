//! Linux host collector for Staty. See `docs/CONTRACT.md`.
//!
//! All data comes from standard Linux interfaces resolved under `host_root`:
//! procfs, sysfs (hwmon, thermal, power_supply, powercap, cpufreq, block, net),
//! `/etc/os-release`, `/etc/hostname`, and `statvfs(3)`. Missing, unreadable or
//! malformed sources degrade to `None` / empty vectors / zero — nothing is
//! invented and no input file is assumed to be well-formed.
//!
//! `Collector` is stateful: `new()` captures a baseline of cumulative counters
//! (CPU jiffies, diskstats, network byte/packet counters, per-process CPU ticks
//! and RAPL energy) and each `collect(elapsed)` computes rates from the delta
//! against that baseline, then stores the new baseline.

#[cfg(not(target_os = "linux"))]
compile_error!("Staty's collector currently supports Linux only (procfs, sysfs, statvfs).");

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::model::{
    BatteryStats, CoreStats, CpuStats, DiskStats, FanReading, FilesystemStats, HostInfo,
    MemoryStats, NetworkInterface, NetworkStats, PowerSensorReading, PowerStats, ProcessInfo,
    ProcessStats, Snapshot, TemperatureReading, VoltageReading, SCHEMA_VERSION,
};

const SECTOR_BYTES: f64 = 512.0;
/// Linux `/proc/stat` and `/proc/<pid>/stat` jiffy frequency (USER_HZ).
const USER_HZ: f64 = 100.0;
/// Highest plausible hardware temperature reading in millidegrees Celsius.
const MAX_TEMP_MC: f64 = 150_000.0;
const DEFAULT_PAGE_SIZE: u64 = 4096;

const EXCLUDED_FS_TYPES: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "securityfs",
    "pstore",
    "bpf",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "ramfs",
    "squashfs",
    "overlay",
    "nsfs",
    "rpc_pipefs",
    "efivarfs",
    "selinuxfs",
    "binfmt_misc",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "fuse.snapfuse",
    "fuse.lxcfs",
    "lxcfs",
    "rootfs",
    "devfs",
];

const EXCLUDED_DISK_PREFIXES: &[&str] = &[
    "loop", "ram", "zram", "sr", "dm-", "md", "fd", "nbd", "rbd", "drbd",
];

// ───────────────────────────── generic helpers ─────────────────────────────

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn clamp_pct(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        round2(v.clamp(0.0, 100.0))
    }
}

fn read_text_at(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn read_trim_at(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_text_rel(root: &Path, rel: &str) -> Option<String> {
    fs::read_to_string(root.join(rel)).ok()
}

fn read_trim_rel(root: &Path, rel: &str) -> Option<String> {
    read_trim_at(&root.join(rel))
}

/// Read a namespace-bearing `/proc` file from the host init process first.
///
/// `/proc/mounts` and `/proc/net/dev` are symlinks into `/proc/self`, so when a
/// container reads them through a bind mount of the host root (`--host-root
/// /host`) they resolve to the *container's* mount and network namespaces, not
/// the host's. `/proc/1/mounts` and `/proc/1/net/dev` belong to the host init
/// process (PID 1 in the mounted host procfs), so they describe the host. On
/// bare metal, or with `--host-root /`, PID 1 is in the same namespaces as the
/// reader anyway. Falls back to self/mounts if PID 1 is unreadable (hidepid).
fn read_proc_ns_file(root: &Path, rel_after_proc: &str) -> Option<String> {
    read_text_rel(root, &format!("proc/1/{rel_after_proc}"))
        .or_else(|| read_text_rel(root, &format!("proc/self/{rel_after_proc}")))
        .or_else(|| read_text_rel(root, &format!("proc/{rel_after_proc}")))
}

fn read_u64_at(path: &Path) -> Option<u64> {
    read_trim_at(path)?.parse::<u64>().ok()
}

/// Linux `dev_t` major/minor split (matches glibc `gnu_dev_major`/`gnu_dev_minor`).
fn dev_major(dev: u64) -> u32 {
    (((dev >> 8) & 0x0fff) as u32) | (((dev >> 32) & 0xffff_f000) as u32)
}

fn dev_minor(dev: u64) -> u32 {
    ((dev & 0xff) as u32) | (((dev >> 12) & 0xffff_ff00) as u32)
}

/// Sorted directory listing as `(file_name, path)`. Never fails; unreadable
/// directories simply yield an empty list.
fn sorted_dir_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf)> = rd
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Some((name, entry.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn parse_temp_mc(value: &str) -> Option<f64> {
    let raw = value.trim().parse::<f64>().ok()?;
    if raw.is_finite() && raw > 0.0 && raw <= MAX_TEMP_MC {
        Some(round2(raw / 1000.0))
    } else {
        None
    }
}

// ─────────────────────────────── CPU / proc/stat ────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuTimes {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}

impl CpuTimes {
    fn total(&self) -> u64 {
        self.user
            .saturating_add(self.nice)
            .saturating_add(self.system)
            .saturating_add(self.idle)
            .saturating_add(self.iowait)
            .saturating_add(self.irq)
            .saturating_add(self.softirq)
            .saturating_add(self.steal)
    }
}

#[derive(Debug, Default)]
struct ProcStatParsed {
    total: Option<CpuTimes>,
    cores: BTreeMap<usize, CpuTimes>,
    /// Kernel boot time (Unix seconds) from the `btime` line.
    btime: Option<u64>,
}

fn parse_cpu_times_fields(fields: &[&str]) -> Option<CpuTimes> {
    if fields.len() < 4 {
        return None;
    }
    let at = |idx: usize| fields.get(idx).and_then(|s| s.parse::<u64>().ok());
    let user = at(0)?;
    let nice = at(1)?;
    let system = at(2)?;
    let idle = at(3)?;
    Some(CpuTimes {
        user,
        nice,
        system,
        idle,
        iowait: at(4).unwrap_or(0),
        irq: at(5).unwrap_or(0),
        softirq: at(6).unwrap_or(0),
        steal: at(7).unwrap_or(0),
    })
}

fn parse_proc_stat(text: &str) -> ProcStatParsed {
    let mut parsed = ProcStatParsed::default();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(label) = tokens.first().copied() else {
            continue;
        };
        if label == "cpu" {
            if parsed.total.is_none() {
                if let Some(times) = parse_cpu_times_fields(&tokens[1..]) {
                    parsed.total = Some(times);
                }
            }
        } else if label == "btime" {
            parsed.btime = tokens.get(1).and_then(|v| v.parse::<u64>().ok());
        } else if let Some(num) = label.strip_prefix("cpu") {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(id) = num.parse::<usize>() {
                    if let Some(times) = parse_cpu_times_fields(&tokens[1..]) {
                        parsed.cores.entry(id).or_insert(times);
                    }
                }
            }
        }
    }
    parsed
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CpuUsage {
    usage_pct: f64,
    user_pct: f64,
    system_pct: f64,
    iowait_pct: f64,
    irq_pct: f64,
    softirq_pct: f64,
    steal_pct: f64,
    idle_pct: f64,
    /// Sum of all non-guest jiffy deltas across the line.
    total_delta: u64,
}

/// Deltas between two cumulative `/proc/stat` snapshots. `nice` is folded into
/// `user`; guest time is intentionally ignored because the kernel already
/// accounts it inside user/nice. `usage_pct` is `(total - idle) / total`, so
/// `usage_pct + idle_pct == 100` and iowait counts as non-idle (matching the
/// sample snapshot in `docs/sample_snapshot.json`). A counter going backwards
/// (CPU hotplug / reset) yields all-zero usage rather than a bogus spike.
fn compute_cpu_usage(prev: &CpuTimes, cur: &CpuTimes) -> CpuUsage {
    if cur.total() < prev.total() {
        return CpuUsage::default();
    }
    let diff = |p: u64, c: u64| c.saturating_sub(p);
    let user = diff(prev.user, cur.user).saturating_add(diff(prev.nice, cur.nice));
    let system = diff(prev.system, cur.system);
    let idle = diff(prev.idle, cur.idle);
    let iowait = diff(prev.iowait, cur.iowait);
    let irq = diff(prev.irq, cur.irq);
    let softirq = diff(prev.softirq, cur.softirq);
    let steal = diff(prev.steal, cur.steal);
    let total = user
        .saturating_add(system)
        .saturating_add(idle)
        .saturating_add(iowait)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    if total == 0 {
        return CpuUsage::default();
    }
    let pct = |v: u64| clamp_pct(v as f64 / total as f64 * 100.0);
    CpuUsage {
        usage_pct: clamp_pct(100.0 - idle as f64 / total as f64 * 100.0),
        user_pct: pct(user),
        system_pct: pct(system),
        iowait_pct: pct(iowait),
        irq_pct: pct(irq),
        softirq_pct: pct(softirq),
        steal_pct: pct(steal),
        idle_pct: pct(idle),
        total_delta: total,
    }
}

#[derive(Debug, Default)]
struct CpuInfoParsed {
    model: String,
    count: usize,
    mhz: BTreeMap<usize, f64>,
}

fn parse_cpuinfo(text: &str) -> CpuInfoParsed {
    let mut info = CpuInfoParsed::default();
    let mut current: Option<usize> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "processor" {
            info.count += 1;
            current = value.parse::<usize>().ok().or(Some(info.count - 1));
        } else if matches!(key, "model name" | "Model" | "Hardware" | "Processor" | "cpu model")
            && info.model.is_empty()
            && !value.is_empty()
        {
            info.model = value.to_string();
        } else if key == "cpu MHz" {
            if let Ok(mhz) = value.parse::<f64>() {
                if mhz.is_finite() && mhz > 0.0 {
                    info.mhz.insert(current.unwrap_or(0), mhz);
                }
            }
        }
    }
    info
}

fn read_cpufreq_mhz(root: &Path, cpu_id: usize) -> Option<f64> {
    let base = root.join(format!("sys/devices/system/cpu/cpu{cpu_id}/cpufreq"));
    // scaling_cur_freq is the requested clock (most common); cpuinfo_cur_freq is
    // the hardware-reported clock (available on some drivers). Fall back across both.
    let khz = read_u64_at(&base.join("scaling_cur_freq"))
        .or_else(|| read_u64_at(&base.join("cpuinfo_cur_freq")))?;
    if khz == 0 {
        return None;
    }
    Some(khz as f64 / 1000.0)
}

// ──────────────────────────────── memory ────────────────────────────────────

#[derive(Clone, Copy, Debug, Default)]
struct MemRaw {
    total: u64,
    free: u64,
    available: Option<u64>,
    buffers: u64,
    cached: u64,
    sreclaimable: u64,
    shmem: u64,
    swap_total: u64,
    swap_free: u64,
}

fn parse_meminfo(text: &str) -> MemRaw {
    let mut raw = MemRaw::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(value) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let unit = parts.next().unwrap_or("");
        let bytes = if unit.eq_ignore_ascii_case("kB") {
            value.saturating_mul(1024)
        } else {
            value
        };
        match key.trim() {
            "MemTotal" => raw.total = bytes,
            "MemFree" => raw.free = bytes,
            "MemAvailable" => raw.available = Some(bytes),
            "Buffers" => raw.buffers = bytes,
            "Cached" => raw.cached = bytes,
            "SReclaimable" => raw.sreclaimable = bytes,
            "Shmem" => raw.shmem = bytes,
            "SwapTotal" => raw.swap_total = bytes,
            "SwapFree" => raw.swap_free = bytes,
            _ => {}
        }
    }
    raw
}

fn build_memory_stats(raw: &MemRaw) -> MemoryStats {
    let total = raw.total;
    let available = raw
        .available
        .unwrap_or_else(|| {
            raw.free
                .saturating_add(raw.buffers)
                .saturating_add(raw.cached)
                .saturating_add(raw.sreclaimable)
        })
        .min(total);
    let used = total.saturating_sub(available);
    let cached = raw
        .cached
        .saturating_add(raw.sreclaimable)
        .saturating_sub(raw.shmem);
    let swap_used = raw.swap_total.saturating_sub(raw.swap_free);
    MemoryStats {
        total_bytes: total,
        used_bytes: used,
        available_bytes: available,
        free_bytes: raw.free,
        buffers_bytes: raw.buffers,
        cached_bytes: cached,
        used_pct: if total > 0 {
            clamp_pct(used as f64 / total as f64 * 100.0)
        } else {
            0.0
        },
        swap_total_bytes: raw.swap_total,
        swap_used_bytes: swap_used,
        swap_pct: if raw.swap_total > 0 {
            clamp_pct(swap_used as f64 / raw.swap_total as f64 * 100.0)
        } else {
            0.0
        },
    }
}

// ─────────────────────────────── host identity ──────────────────────────────

fn parse_os_release_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[trimmed.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            let inner = &trimmed[1..trimmed.len() - 1];
            if first == b'"' {
                let mut out = String::with_capacity(inner.len());
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            out.push(next);
                        } else {
                            out.push('\\');
                        }
                    } else {
                        out.push(c);
                    }
                }
                return out;
            }
            return inner.to_string();
        }
    }
    trimmed.to_string()
}

fn parse_os_release(text: &str) -> Option<String> {
    let mut pretty: Option<String> = None;
    let mut name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = parse_os_release_value(value);
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => pretty = Some(value),
            "NAME" => name = Some(value),
            _ => {}
        }
    }
    pretty.or(name)
}

fn parse_uptime_secs(text: &str) -> Option<u64> {
    let first = text.split_whitespace().next()?;
    let value = first.parse::<f64>().ok()?;
    if value.is_finite() && value >= 0.0 {
        Some(value as u64)
    } else {
        None
    }
}

#[derive(Debug, Default)]
struct LoadAvgParsed {
    loads: [f64; 3],
    /// Denominator of the `running/total` task field in `/proc/loadavg`.
    tasks_total: Option<u64>,
}

fn parse_loadavg(text: &str) -> LoadAvgParsed {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut parsed = LoadAvgParsed::default();
    for (idx, slot) in parsed.loads.iter_mut().enumerate() {
        if let Some(value) = tokens
            .get(idx)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            *slot = round2(value);
        }
    }
    if let Some((_, total)) = tokens.get(3).and_then(|s| s.split_once('/')) {
        if let Ok(value) = total.parse::<u64>() {
            parsed.tasks_total = Some(value);
        }
    }
    parsed
}

// ───────────────────────────── hwmon / thermal ──────────────────────────────

#[derive(Debug, Default)]
struct HwmonData {
    temperatures: Vec<TemperatureReading>,
    fans: Vec<FanReading>,
    voltages: Vec<VoltageReading>,
    power_sensors: Vec<PowerSensorReading>,
}

/// Match sysfs attributes like `temp1_input`, `fan2_input`, `in0_input`,
/// `power1_average`; returns the numeric index as a string.
fn attr_index<'a>(file_name: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = file_name.strip_prefix(prefix)?;
    let num = rest.strip_suffix(suffix)?;
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some(num)
    } else {
        None
    }
}

fn attr_base(prefix: &str, index: &str, suffix: &str) -> String {
    format!("{prefix}{index}{suffix}")
}

#[derive(Debug, Clone)]
struct TempSpec {
    input: PathBuf,
    label: String,
    source: String,
    high_c: Option<f64>,
    critical_c: Option<f64>,
}

#[derive(Debug, Clone)]
struct SensorSpec {
    input: PathBuf,
    label: String,
    source: String,
}

#[derive(Debug, Clone)]
struct PowerSpec {
    average: Option<PathBuf>,
    input: Option<PathBuf>,
    label: String,
    source: String,
}

/// Static hwmon/thermal topology (chips, labels, thresholds, input paths).
/// Scanned once at startup; each sample only reads the dynamic input files.
#[derive(Debug, Default, Clone)]
struct HwmonTopology {
    temps: Vec<TempSpec>,
    fans: Vec<SensorSpec>,
    voltages: Vec<SensorSpec>,
    powers: Vec<PowerSpec>,
}

impl HwmonTopology {
    fn scan(root: &Path) -> Self {
        let mut topo = Self::default();
        let mut seen_temps: HashSet<(String, String)> = HashSet::new();
        // Several chips can share a driver name (e.g. two NVMe drives both
        // reporting hwmon name "nvme"). Suffix repeats to keep probes distinct.
        let mut chip_instances: BTreeMap<String, usize> = BTreeMap::new();

        for (dir_name, dir) in sorted_dir_entries(&root.join("sys/class/hwmon")) {
            if !dir_name.starts_with("hwmon") || !dir.is_dir() {
                continue;
            }
            let chip_base = read_trim_at(&dir.join("name")).unwrap_or(dir_name);
            let count = chip_instances.entry(chip_base.clone()).or_insert(0);
            *count += 1;
            let chip = if *count > 1 {
                format!("{chip_base} #{}", *count)
            } else {
                chip_base
            };
            let file_names: Vec<String> = sorted_dir_entries(&dir)
                .into_iter()
                .map(|(n, _)| n)
                .collect();
            let mut power_avg: BTreeMap<String, PathBuf> = BTreeMap::new();
            let mut power_input: BTreeMap<String, PathBuf> = BTreeMap::new();

            for fname in &file_names {
                if let Some(idx) = attr_index(fname, "temp", "_input") {
                    let label = read_trim_at(&dir.join(attr_base("temp", idx, "_label")))
                        .unwrap_or_else(|| format!("{chip} temp{idx}"));
                    if seen_temps.insert((chip.clone(), label.clone())) {
                        let high_c = read_trim_at(&dir.join(attr_base("temp", idx, "_max")))
                            .and_then(|s| parse_temp_mc(&s));
                        let critical_c = read_trim_at(&dir.join(attr_base("temp", idx, "_crit")))
                            .and_then(|s| parse_temp_mc(&s));
                        topo.temps.push(TempSpec {
                            input: dir.join(fname),
                            label,
                            source: chip.clone(),
                            high_c,
                            critical_c,
                        });
                    }
                } else if let Some(idx) = attr_index(fname, "fan", "_input") {
                    let label = read_trim_at(&dir.join(attr_base("fan", idx, "_label")))
                        .unwrap_or_else(|| format!("fan{idx}"));
                    topo.fans.push(SensorSpec {
                        input: dir.join(fname),
                        label,
                        source: chip.clone(),
                    });
                } else if let Some(idx) = attr_index(fname, "in", "_input") {
                    let label = read_trim_at(&dir.join(attr_base("in", idx, "_label")))
                        .unwrap_or_else(|| format!("in{idx}"));
                    topo.voltages.push(SensorSpec {
                        input: dir.join(fname),
                        label,
                        source: chip.clone(),
                    });
                } else if let Some(idx) = attr_index(fname, "power", "_average") {
                    power_avg.insert(idx.to_string(), dir.join(fname));
                } else if let Some(idx) = attr_index(fname, "power", "_input") {
                    power_input.insert(idx.to_string(), dir.join(fname));
                }
            }

            let mut power_idxs: BTreeSet<String> = BTreeSet::new();
            power_idxs.extend(power_avg.keys().cloned());
            power_idxs.extend(power_input.keys().cloned());
            for idx in power_idxs {
                let label = read_trim_at(&dir.join(attr_base("power", &idx, "_label")))
                    .unwrap_or_else(|| format!("power{idx}"));
                topo.powers.push(PowerSpec {
                    average: power_avg.get(&idx).cloned(),
                    input: power_input.get(&idx).cloned(),
                    label,
                    source: chip.clone(),
                });
            }
        }

        // Thermal zones are a secondary source. Skip a zone whose type is already
        // represented by a hwmon chip (e.g. acpitz) or an exact duplicate label.
        let hwmon_temp_sources: HashSet<String> = topo
            .temps
            .iter()
            .map(|t| t.source.to_ascii_lowercase())
            .collect();
        for (zone_name, zone_dir) in sorted_dir_entries(&root.join("sys/class/thermal")) {
            if !zone_name.starts_with("thermal_zone") || !zone_dir.is_dir() {
                continue;
            }
            let zone_type = read_trim_at(&zone_dir.join("type"))
                .unwrap_or_else(|| "thermal_zone".to_string());
            if hwmon_temp_sources.contains(&zone_type.to_ascii_lowercase()) {
                continue;
            }
            if seen_temps.insert(("thermal_zone".to_string(), zone_type.clone())) {
                topo.temps.push(TempSpec {
                    input: zone_dir.join("temp"),
                    label: zone_type,
                    source: "thermal_zone".to_string(),
                    high_c: None,
                    critical_c: None,
                });
            }
        }
        topo
    }

    fn read(&self) -> HwmonData {
        let mut data = HwmonData::default();
        for spec in &self.temps {
            if let Some(current_c) =
                read_trim_at(&spec.input).and_then(|s| parse_temp_mc(&s))
            {
                data.temperatures.push(TemperatureReading {
                    label: spec.label.clone(),
                    source: spec.source.clone(),
                    current_c,
                    high_c: spec.high_c,
                    critical_c: spec.critical_c,
                });
            }
        }
        for spec in &self.fans {
            if let Some(rpm) = read_trim_at(&spec.input).and_then(|s| s.parse::<u64>().ok()) {
                data.fans.push(FanReading {
                    label: spec.label.clone(),
                    source: spec.source.clone(),
                    rpm: rpm.min(u32::MAX as u64) as u32,
                });
            }
        }
        for spec in &self.voltages {
            if let Some(mv) = read_trim_at(&spec.input).and_then(|s| s.parse::<i64>().ok()) {
                if mv > 0 {
                    data.voltages.push(VoltageReading {
                        label: spec.label.clone(),
                        source: spec.source.clone(),
                        volts: round2(mv as f64 / 1000.0),
                    });
                }
            }
        }
        for spec in &self.powers {
            let avg = spec
                .average
                .as_ref()
                .and_then(|p| read_trim_at(p))
                .and_then(|s| s.parse::<u64>().ok());
            let input = spec
                .input
                .as_ref()
                .and_then(|p| read_trim_at(p))
                .and_then(|s| s.parse::<u64>().ok());
            let uw = match (avg, input) {
                (Some(v), _) if v > 0 => Some(v),
                (_, Some(v)) if v > 0 => Some(v),
                _ => None,
            };
            if let Some(uw) = uw {
                data.power_sensors.push(PowerSensorReading {
                    label: spec.label.clone(),
                    source: spec.source.clone(),
                    watts: round2(uw as f64 / 1_000_000.0),
                });
            }
        }
        data.temperatures.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        data.fans.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        data.voltages.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        data.power_sensors.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        data
    }
}

#[cfg(test)]
fn collect_hwmon(root: &Path) -> HwmonData {
    HwmonTopology::scan(root).read()
}

fn cpu_temp_rank(temp: &TemperatureReading) -> Option<u8> {
    let src = temp.source.to_ascii_lowercase();
    let label = temp.label.to_ascii_lowercase();
    // x86 (Intel/AMD), ARM SoC, and generic thermal-zone CPU sensor names across distros.
    let preferred_src = matches!(
        src.as_str(),
        "coretemp"
            | "k10temp"
            | "zenpower"
            | "cpu_thermal"
            | "cpu-thermal"
            | "soc_thermal"
            | "soc-thermal"
            | "bcm2835_thermal"
            | "bcm2835-thermal"
    );
    let cpu_zone_label = label.contains("x86_pkg_temp")
        || label.contains("cpu-thermal")
        || label.contains("cpu_thermal")
        || label.contains("soc_thermal")
        || label.contains("soc-thermal")
        || label.contains("bcm2835_thermal")
        || label.contains("bcm2835-thermal");
    let package_label =
        label.contains("package") || label.contains("tctl") || label.contains("tdie");
    if preferred_src && package_label {
        Some(0)
    } else if cpu_zone_label {
        Some(1)
    } else if preferred_src {
        Some(2)
    } else {
        None
    }
}

/// Representative CPU temperature: prefer package readings from known CPU
/// sensor chips / x86_pkg_temp, otherwise the hottest valid probe.
fn select_cpu_temperature(temps: &[TemperatureReading]) -> Option<f64> {
    if temps.is_empty() {
        return None;
    }
    let mut best: Option<(u8, f64)> = None;
    for temp in temps {
        let Some(rank) = cpu_temp_rank(temp) else {
            continue;
        };
        match best {
            Some((best_rank, _)) if best_rank <= rank => {}
            _ => best = Some((rank, temp.current_c)),
        }
    }
    if let Some((_, value)) = best {
        return Some(round2(value));
    }
    temps
        .iter()
        .map(|t| t.current_c)
        .fold(None, |acc: Option<f64>, v| {
            Some(match acc {
                Some(a) => a.max(v),
                None => v,
            })
        })
        .map(round2)
}

// ───────────────────────────── power supplies ───────────────────────────────

fn parse_uevent(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

fn parse_opt_i64(get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<i64> {
    get(key)?.trim().parse::<i64>().ok()
}

fn parse_opt_u64(get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<u64> {
    get(key)?.trim().parse::<u64>().ok()
}

/// Convert battery charge (µAh) to energy (µWh) using voltage (µV):
/// µAh × µV = 10^-12 Wh = 10^-6 µWh.
fn charge_uah_to_uwh(charge_uah: u64, voltage_uv: u64) -> Option<u64> {
    if voltage_uv == 0 {
        return None;
    }
    let uwh = (charge_uah as u128).checked_mul(voltage_uv as u128)? / 1_000_000u128;
    u64::try_from(uwh).ok()
}

/// Build one `BatteryStats` from an attribute accessor (sysfs files or uevent).
/// Returns `None` for batteries marked absent or for empty phantom battery
/// slots that expose no capacity/energy/voltage data at all.
fn battery_from_get(name: &str, get: &dyn Fn(&str) -> Option<String>) -> Option<BatteryStats> {
    let present = get("present").map(|v| v.trim() != "0").unwrap_or(true);
    if !present {
        return None;
    }
    let status = get("status")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown".to_string());
    let capacity_raw = get("capacity")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0));
    let mut energy_now_raw = parse_opt_u64(get, "energy_now");
    let mut energy_full_raw = parse_opt_u64(get, "energy_full");
    let mut energy_design_raw = parse_opt_u64(get, "energy_full_design");
    let voltage_raw = parse_opt_u64(get, "voltage_now");
    // Some drivers (e.g. many ThinkPads/older laptops) expose charge_* in µAh
    // instead of energy_* in µWh. Convert with voltage when energy is absent.
    if let Some(volt) = voltage_raw {
        if energy_now_raw.is_none() {
            energy_now_raw = parse_opt_u64(get, "charge_now")
                .and_then(|c| charge_uah_to_uwh(c, volt));
        }
        if energy_full_raw.is_none() {
            energy_full_raw = parse_opt_u64(get, "charge_full")
                .and_then(|c| charge_uah_to_uwh(c, volt));
        }
        if energy_design_raw.is_none() {
            energy_design_raw = parse_opt_u64(get, "charge_full_design")
                .and_then(|c| charge_uah_to_uwh(c, volt));
        }
    }
    let current_raw = parse_opt_i64(get, "current_now");
    let power_now_raw = parse_opt_i64(get, "power_now");
    let cycle_raw = parse_opt_u64(get, "cycle_count");

    let has_data = capacity_raw.is_some()
        || energy_full_raw.is_some()
        || energy_now_raw.map(|v| v > 0).unwrap_or(false)
        || voltage_raw.map(|v| v > 0).unwrap_or(false);
    if !has_data {
        return None;
    }

    // Keep the kernel sign convention for `power_now` (positive = discharging,
    // negative = charging). Zero readings are treated as "no measurement".
    let power_w_raw: Option<f64> = match power_now_raw {
        Some(p) if p != 0 => Some(p as f64 / 1_000_000.0),
        _ => match (current_raw, voltage_raw) {
            (Some(c), Some(v)) if c != 0 && v != 0 => {
                let watts = (c as f64) * (v as f64) / 1e12;
                if watts.is_finite() && watts != 0.0 {
                    Some(watts)
                } else {
                    None
                }
            }
            _ => None,
        },
    };

    let capacity_pct = capacity_raw
        .or_else(|| match (energy_now_raw, energy_full_raw) {
            (Some(now), Some(full)) if full > 0 => {
                Some((now as f64 / full as f64 * 100.0).clamp(0.0, 100.0))
            }
            _ => None,
        })
        .map(round2);

    let health_pct = match (energy_full_raw, energy_design_raw) {
        (Some(full), Some(design)) if design > 0 => {
            Some(round2(full as f64 / design as f64 * 100.0))
        }
        _ => None,
    };

    let seconds = |v: f64| -> Option<u64> {
        if v.is_finite() && v >= 0.0 && v <= u64::MAX as f64 {
            Some(v.round() as u64)
        } else {
            None
        }
    };
    let time_remaining_secs = match status.to_ascii_lowercase().as_str() {
        "discharging" => match (energy_now_raw, power_w_raw) {
            (Some(now_uw), Some(w)) if w > 0.0 => {
                seconds((now_uw as f64 / 1_000_000.0) / w * 3600.0)
            }
            _ => None,
        },
        "charging" => match (energy_now_raw, energy_full_raw, power_w_raw) {
            (Some(now_uw), Some(full_uw), Some(w)) if w != 0.0 && full_uw > now_uw => {
                seconds(((full_uw - now_uw) as f64 / 1_000_000.0) / w.abs() * 3600.0)
            }
            _ => None,
        },
        _ => None,
    };

    Some(BatteryStats {
        name: name.to_string(),
        status,
        capacity_pct,
        energy_now_wh: energy_now_raw.map(|v| round2(v as f64 / 1_000_000.0)),
        energy_full_wh: energy_full_raw.map(|v| round2(v as f64 / 1_000_000.0)),
        energy_full_design_wh: energy_design_raw.map(|v| round2(v as f64 / 1_000_000.0)),
        power_w: power_w_raw.map(round2),
        voltage_v: voltage_raw
            .filter(|v| *v > 0)
            .map(|v| round2(v as f64 / 1_000_000.0)),
        cycle_count: cycle_raw,
        health_pct,
        time_remaining_secs,
    })
}

#[derive(Debug, Default, Clone)]
struct PowerSupplyInfo {
    ac_online: Option<bool>,
    batteries: Vec<BatteryStats>,
}

fn collect_power_supply(root: &Path) -> PowerSupplyInfo {
    let mut info = PowerSupplyInfo::default();
    let mut mains_seen = false;
    let mut mains_online = false;

    for (name, dir) in sorted_dir_entries(&root.join("sys/class/power_supply")) {
        if !dir.is_dir() {
            continue;
        }
        let uevent = read_text_at(&dir.join("uevent"))
            .map(|t| parse_uevent(&t))
            .unwrap_or_default();
        let get = |attr: &str| -> Option<String> {
            if let Some(v) = read_trim_at(&dir.join(attr)) {
                return Some(v);
            }
            let key = format!("POWER_SUPPLY_{}", attr.to_ascii_uppercase());
            uevent.get(&key).cloned().filter(|s| !s.trim().is_empty())
        };
        let Some(kind) = get("type") else {
            continue;
        };
        match kind.to_ascii_lowercase().as_str() {
            "mains" => {
                if let Some(online) = parse_opt_i64(&get, "online") {
                    mains_seen = true;
                    if online != 0 {
                        mains_online = true;
                    }
                }
            }
            "battery" => {
                // Skip peripheral batteries (wireless mice/keyboards/headsets)
                // which expose scope=Device on many Linux desktops/laptops.
                let is_device = get("scope")
                    .map(|s| s.trim().eq_ignore_ascii_case("Device"))
                    .unwrap_or(false);
                if !is_device {
                    if let Some(battery) = battery_from_get(&name, &get) {
                        info.batteries.push(battery);
                    }
                }
            }
            _ => {}
        }
    }

    info.batteries.sort_by(|a, b| a.name.cmp(&b.name));
    if mains_seen {
        info.ac_online = Some(mains_online);
    }
    info
}

/// Aggregate battery charge (energy-capacity weighted average of capacities,
/// falling back to a simple mean) and a single aggregate status string.
fn aggregate_batteries(batteries: &[BatteryStats]) -> (Option<f64>, Option<String>) {
    let mut weight_sum = 0.0;
    let mut value_sum = 0.0;
    for battery in batteries {
        if let (Some(cap), Some(full)) = (battery.capacity_pct, battery.energy_full_wh) {
            if full > 0.0 {
                weight_sum += full;
                value_sum += cap * full;
            }
        }
    }
    let pct = if weight_sum > 0.0 {
        Some(clamp_pct(value_sum / weight_sum))
    } else {
        let caps: Vec<f64> = batteries.iter().filter_map(|b| b.capacity_pct).collect();
        if caps.is_empty() {
            None
        } else {
            Some(clamp_pct(caps.iter().sum::<f64>() / caps.len() as f64))
        }
    };

    let status = if batteries.is_empty() {
        None
    } else {
        let any = |s: &str| batteries.iter().any(|b| b.status.eq_ignore_ascii_case(s));
        let all = |s: &str| batteries.iter().all(|b| b.status.eq_ignore_ascii_case(s));
        let value = if any("Discharging") {
            "Discharging"
        } else if any("Charging") {
            "Charging"
        } else if all("Full") {
            "Full"
        } else if any("Not charging") {
            "Not charging"
        } else if any("Full") {
            "Full"
        } else {
            "Unknown"
        };
        Some(value.to_string())
    };
    (pct, status)
}

// ─────────────────────────────── powercap/RAPL ──────────────────────────────

fn rapl_delta_watts(prev_uj: u64, cur_uj: u64, max_range_uj: u64, elapsed_secs: f64) -> f64 {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
        return 0.0;
    }
    let delta_uj = if cur_uj >= prev_uj {
        cur_uj - prev_uj
    } else if max_range_uj > 0 {
        max_range_uj
            .saturating_sub(prev_uj)
            .saturating_add(cur_uj)
    } else {
        0
    };
    round2(delta_uj as f64 / 1_000_000.0 / elapsed_secs)
}

fn read_rapl_baseline(root: &Path) -> HashMap<String, (u64, u64)> {
    let mut map = HashMap::new();
    for (name, dir) in sorted_dir_entries(&root.join("sys/class/powercap")) {
        if !name.starts_with("intel-rapl") || !dir.is_dir() {
            continue;
        }
        let Some(energy) = read_u64_at(&dir.join("energy_uj")) else {
            continue;
        };
        let max_range = read_u64_at(&dir.join("max_energy_range_uj")).unwrap_or(0);
        map.insert(name, (energy, max_range));
    }
    map
}

// ──────────────────────────── filesystems / mounts ───────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountEntry {
    source: String,
    mount_point: String,
    fs_type: String,
    options: String,
}

fn unescape_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let (a, b, c) = (bytes[i + 1], bytes[i + 2], bytes[i + 3]);
            if (b'0'..=b'7').contains(&a)
                && (b'0'..=b'7').contains(&b)
                && (b'0'..=b'7').contains(&c)
            {
                let value = ((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0');
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mounts(text: &str) -> Vec<MountEntry> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        mounts.push(MountEntry {
            source: unescape_mount_field(fields[0]),
            mount_point: unescape_mount_field(fields[1]),
            fs_type: unescape_mount_field(fields[2]),
            options: unescape_mount_field(fields[3]),
        });
    }
    mounts
}

fn is_excluded_mount(mount: &MountEntry) -> bool {
    if EXCLUDED_FS_TYPES.iter().any(|fs| *fs == mount.fs_type) {
        return true;
    }
    if matches!(mount.source.as_str(), "none" | "udev" | "tmpfs") {
        return true;
    }
    if mount.mount_point == "/var/lib/docker"
        || mount.mount_point.starts_with("/var/lib/docker/")
        || mount.mount_point == "/var/lib/containerd"
        || mount.mount_point.starts_with("/var/lib/containerd/")
        || mount.mount_point == "/var/lib/containers"
        || mount.mount_point.starts_with("/var/lib/containers/")
    {
        return true;
    }
    false
}

fn select_mounts(mounts: Vec<MountEntry>) -> Vec<MountEntry> {
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for mount in mounts {
        if is_excluded_mount(&mount) {
            continue;
        }
        if seen.insert(mount.mount_point.clone()) {
            selected.push(mount);
        }
    }
    selected
}

#[derive(Clone, Copy, Debug)]
struct StatVfsInfo {
    blocks: u64,
    bfree: u64,
    bavail: u64,
    frsize: u64,
    read_only_flag: bool,
}

fn statvfs_path(path: &Path) -> Option<StatVfsInfo> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = if st.f_frsize != 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let flags = st.f_flag as u64;
    Some(StatVfsInfo {
        blocks: st.f_blocks as u64,
        bfree: st.f_bfree as u64,
        bavail: st.f_bavail as u64,
        frsize,
        read_only_flag: (flags & (libc::ST_RDONLY as u64)) != 0,
    })
}

fn block_name_from_sysfs(root: &Path, major: u32, minor: u32) -> Option<String> {
    let link_path = root.join(format!("sys/dev/block/{major}:{minor}"));
    if let Ok(target) = fs::read_link(&link_path) {
        if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    if let Some(uevent) = read_text_at(&link_path.join("uevent")) {
        for line in uevent.lines() {
            if let Some(value) = line.strip_prefix("DEVNAME=") {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn resolve_fs_disk_name(
    root: &Path,
    host_mount_path: &Path,
    source: &str,
    known_disks: &HashSet<String>,
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(meta) = fs::metadata(host_mount_path) {
        let dev = meta.dev();
        if let Some(name) = block_name_from_sysfs(root, dev_major(dev), dev_minor(dev)) {
            candidates.push(name);
        }
    }
    if let Some(rest) = source.strip_prefix("/dev/mapper/") {
        let link_path = root.join("dev/mapper").join(rest);
        if let Ok(target) = fs::read_link(&link_path) {
            if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
                if !name.is_empty() {
                    candidates.push(name.to_string());
                }
            }
        }
    }
    if let Some(base) = Path::new(source).file_name().and_then(|s| s.to_str()) {
        if !base.is_empty() {
            candidates.push(base.to_string());
        }
    }
    candidates
        .into_iter()
        .find(|candidate| known_disks.contains(candidate))
}

/// Read the drive temperature exposed by a block device's hwmon, if any.
/// Tries `/sys/class/block/<name>/device/hwmon/hwmon*/temp*_input` first and
/// `/sys/block/<name>/device/hwmon/...` as an alternate path.
fn block_hwmon_temp(root: &Path, block_name: &str) -> Option<f64> {
    let bases = [
        root.join("sys/class/block")
            .join(block_name)
            .join("device/hwmon"),
        root.join("sys/block").join(block_name).join("device/hwmon"),
    ];
    for base in bases {
        for (hw_name, hw_dir) in sorted_dir_entries(&base) {
            if !hw_name.starts_with("hwmon") || !hw_dir.is_dir() {
                continue;
            }
            let files: Vec<String> = sorted_dir_entries(&hw_dir)
                .into_iter()
                .map(|(n, _)| n)
                .collect();
            // Prefer temp1_input, then any other tempN_input.
            let mut ordered: Vec<&String> = files
                .iter()
                .filter(|n| n.as_str() == "temp1_input")
                .collect();
            ordered.extend(
                files
                    .iter()
                    .filter(|n| n.as_str() != "temp1_input" && attr_index(n, "temp", "_input").is_some()),
            );
            for fname in ordered {
                if let Some(temp) = read_trim_at(&hw_dir.join(fname)).and_then(|s| parse_temp_mc(&s)) {
                    return Some(temp);
                }
            }
        }
    }
    None
}

/// Derive the whole-disk name from the `/sys/class/block/<name>` symlink target
/// (e.g. `.../block/sdd/sdd3` → `sdd`, `.../block/dm-0` → `dm-0`).
fn parent_whole_disk_name(root: &Path, block_name: &str) -> Option<String> {
    let link = root.join("sys/class/block").join(block_name);
    let target = fs::read_link(&link)
        .or_else(|_| fs::read_link(root.join("sys/block").join(block_name)))
        .ok()?;
    let components: Vec<String> = target
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let pos = components.iter().rposition(|c| c == "block")?;
    components.get(pos + 1).cloned()
}

fn backing_disk_temperature(root: &Path, block_name: &str) -> Option<f64> {
    if let Some(temp) = block_hwmon_temp(root, block_name) {
        return Some(temp);
    }
    if let Some(parent) = parent_whole_disk_name(root, block_name) {
        if parent != block_name {
            return block_hwmon_temp(root, &parent);
        }
    }
    None
}

/// Determine read-only status from the host's mount options first. The
/// `statvfs` flag is only a fallback: when the host root is bind-mounted
/// read-only into the container (`/:/host:ro`), `statvfs` on `/host/<mount>`
/// reports ST_RDONLY even though the host filesystem itself is mounted `rw`.
fn mount_is_read_only(options: &str, statvfs_ro: bool) -> bool {
    let mut saw_rw = false;
    for opt in options.split(',') {
        match opt {
            "ro" => return true,
            "rw" => saw_rw = true,
            _ => {}
        }
    }
    if saw_rw {
        false
    } else {
        statvfs_ro
    }
}

fn collect_filesystems(
    root: &Path,
    diskstats: &HashMap<String, DiskCounters>,
    disk_rates: &HashMap<String, DiskRates>,
) -> Vec<FilesystemStats> {
    let Some(mounts_text) = read_proc_ns_file(root, "mounts") else {
        return Vec::new();
    };
    let mounts = select_mounts(parse_mounts(&mounts_text));
    let known_disks: HashSet<String> = diskstats.keys().cloned().collect();
    let mut filesystems = Vec::new();

    for mount in mounts {
        let host_path = root.join(mount.mount_point.trim_start_matches('/'));
        let Some(vfs) = statvfs_path(&host_path) else {
            continue;
        };
        if vfs.blocks == 0 {
            continue;
        }
        let total = vfs.blocks.saturating_mul(vfs.frsize);
        let available = vfs.bavail.saturating_mul(vfs.frsize);
        let free = vfs.bfree.saturating_mul(vfs.frsize);
        let used = total.saturating_sub(free);
        let denom = used.saturating_add(available);
        let used_pct = if denom > 0 {
            clamp_pct(used as f64 / denom as f64 * 100.0)
        } else {
            0.0
        };
        let read_only = mount_is_read_only(&mount.options, vfs.read_only_flag);

        let disk_name = resolve_fs_disk_name(root, &host_path, &mount.source, &known_disks);
        let rates = disk_name.as_ref().and_then(|name| disk_rates.get(name));
        let temperature_c = disk_name
            .as_ref()
            .and_then(|name| backing_disk_temperature(root, name));

        filesystems.push(FilesystemStats {
            mount_point: mount.mount_point,
            device: mount.source,
            fs_type: mount.fs_type,
            total_bytes: total,
            used_bytes: used,
            available_bytes: available,
            used_pct,
            read_only,
            disk_name,
            read_bytes_per_s: rates.map(|r| r.read_bytes_per_s).unwrap_or(0.0),
            write_bytes_per_s: rates.map(|r| r.write_bytes_per_s).unwrap_or(0.0),
            read_iops: rates.map(|r| r.read_iops).unwrap_or(0.0),
            write_iops: rates.map(|r| r.write_iops).unwrap_or(0.0),
            io_util_pct: rates.map(|r| r.io_util_pct),
            temperature_c,
        });
    }

    // Root first, then lexicographic mount point.
    filesystems.sort_by(|a, b| {
        let a_non_root = a.mount_point != "/";
        let b_non_root = b.mount_point != "/";
        a_non_root
            .cmp(&b_non_root)
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });
    filesystems
}

// ──────────────────────────────── disk I/O ──────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiskCounters {
    reads: u64,
    sectors_read: u64,
    writes: u64,
    sectors_written: u64,
    io_ticks_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DiskRates {
    read_bytes_per_s: f64,
    write_bytes_per_s: f64,
    read_iops: f64,
    write_iops: f64,
    io_util_pct: f64,
}

/// Parse `/proc/diskstats` (major minor name reads reads_merged sectors_read
/// ms_reading writes writes_merged sectors_written ms_writing ios_in_progress
/// ms_io weighted_ms_io ...). Fields 4/6/8/10/13 (1-based including major/minor/
/// name) are read IOPS, sectors read, write IOPS, sectors written, IO ticks ms.
fn parse_diskstats(text: &str) -> HashMap<String, DiskCounters> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 14 {
            continue;
        }
        let name = fields[2].to_string();
        let at = |idx: usize| fields.get(idx).and_then(|s| s.parse::<u64>().ok());
        let (Some(reads), Some(sectors_read), Some(writes), Some(sectors_written), Some(io_ticks_ms)) =
            (at(3), at(5), at(7), at(9), at(12))
        else {
            continue;
        };
        out.insert(
            name,
            DiskCounters {
                reads,
                sectors_read,
                writes,
                sectors_written,
                io_ticks_ms,
            },
        );
    }
    out
}

fn compute_disk_rates(
    current: &HashMap<String, DiskCounters>,
    previous: &HashMap<String, DiskCounters>,
    elapsed: Duration,
) -> HashMap<String, DiskRates> {
    let secs = elapsed.as_secs_f64();
    let elapsed_ms = secs * 1000.0;
    let valid = secs.is_finite() && secs > 0.0;
    let mut out = HashMap::new();

    for (name, cur) in current {
        let (d_reads, d_sectors_read, d_writes, d_sectors_written, d_ticks) =
            match previous.get(name) {
                Some(prev) => (
                    cur.reads.saturating_sub(prev.reads),
                    cur.sectors_read.saturating_sub(prev.sectors_read),
                    cur.writes.saturating_sub(prev.writes),
                    cur.sectors_written.saturating_sub(prev.sectors_written),
                    cur.io_ticks_ms.saturating_sub(prev.io_ticks_ms),
                ),
                // First sighting of a device: no delta yet.
                None => (0, 0, 0, 0, 0),
            };
        let rates = if valid {
            DiskRates {
                read_bytes_per_s: round2(d_sectors_read as f64 * SECTOR_BYTES / secs),
                write_bytes_per_s: round2(d_sectors_written as f64 * SECTOR_BYTES / secs),
                read_iops: round2(d_reads as f64 / secs),
                write_iops: round2(d_writes as f64 / secs),
                io_util_pct: if elapsed_ms > 0.0 {
                    round2((d_ticks as f64 / elapsed_ms * 100.0).clamp(0.0, 100.0))
                } else {
                    0.0
                },
            }
        } else {
            DiskRates::default()
        };
        out.insert(name.clone(), rates);
    }
    out
}

fn is_excluded_disk(name: &str) -> bool {
    EXCLUDED_DISK_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn collect_disks(root: &Path, disk_rates: &HashMap<String, DiskRates>) -> Vec<DiskStats> {
    let mut disks = Vec::new();
    for (name, path) in sorted_dir_entries(&root.join("sys/block")) {
        if is_excluded_disk(&name) || !path.is_dir() {
            continue;
        }
        let model = read_trim_at(&path.join("device/model")).filter(|s| !s.is_empty());
        let size_bytes = read_u64_at(&path.join("size"))
            .map(|sectors| sectors.saturating_mul(512))
            .unwrap_or(0);
        let rotational = read_trim_at(&path.join("queue/rotational")).and_then(|v| match v.as_str() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        });
        let rates = disk_rates.get(&name).copied().unwrap_or_default();
        let temperature_c = backing_disk_temperature(root, &name);
        disks.push(DiskStats {
            name,
            model,
            size_bytes,
            rotational,
            read_bytes_per_s: rates.read_bytes_per_s,
            write_bytes_per_s: rates.write_bytes_per_s,
            read_iops: rates.read_iops,
            write_iops: rates.write_iops,
            io_util_pct: rates.io_util_pct,
            temperature_c,
        });
    }
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    disks
}

// ───────────────────────────────── network ──────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NetCounters {
    rx_bytes: u64,
    rx_packets: u64,
    rx_errors: u64,
    tx_bytes: u64,
    tx_packets: u64,
    tx_errors: u64,
}

fn parse_net_dev(text: &str) -> HashMap<String, NetCounters> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let Some((name_part, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name_part.trim();
        if name.is_empty() || name.contains('|') || name.chars().any(|c| c.is_whitespace()) {
            continue;
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 11 {
            continue;
        }
        let at = |idx: usize| fields.get(idx).and_then(|s| s.parse::<u64>().ok());
        let (Some(rx_bytes), Some(rx_packets), Some(rx_errors)) = (at(0), at(1), at(2)) else {
            continue;
        };
        let (Some(tx_bytes), Some(tx_packets), Some(tx_errors)) = (at(8), at(9), at(10)) else {
            continue;
        };
        out.insert(
            name.to_string(),
            NetCounters {
                rx_bytes,
                rx_packets,
                rx_errors,
                tx_bytes,
                tx_packets,
                tx_errors,
            },
        );
    }
    out
}

/// Exclude loopback and virtual container/bridge interfaces. Physical NICs,
/// bond/team/tun/tap/wg/tailscale/zt interfaces are kept.
fn include_interface(name: &str) -> bool {
    if name == "lo" {
        return false;
    }
    let excluded_prefixes = [
        "veth", "br-", "docker", "virbr", "lxcbr", "lxdbr", "cni", "flannel", "kube",
        "podman", "vnet", "dummy",
    ];
    !excluded_prefixes
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn rate_per_sec(delta: u64, elapsed_secs: f64) -> f64 {
    if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        round2(delta as f64 / elapsed_secs)
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Default)]
struct NetMeta {
    operstate: String,
    speed_mbps: Option<u64>,
    wireless: bool,
    enslaved: bool,
}

/// Cached sysfs metadata for network interfaces (refreshed every 5 s).
#[derive(Debug, Default)]
struct NetTopology {
    metas: HashMap<String, NetMeta>,
    elapsed: Duration,
}

impl NetTopology {
    fn refresh(&mut self, root: &Path, current: &HashMap<String, NetCounters>) {
        self.metas.clear();
        for name in current.keys().filter(|name| include_interface(name)) {
            let sysfs = root.join("sys/class/net").join(name);
            let operstate = read_trim_at(&sysfs.join("operstate"))
                .unwrap_or_else(|| "unknown".to_string());
            let speed_mbps = read_trim_at(&sysfs.join("speed"))
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|speed| *speed > 0)
                .map(|speed| speed as u64);
            self.metas.insert(
                name.clone(),
                NetMeta {
                    operstate,
                    speed_mbps,
                    wireless: sysfs.join("wireless").exists(),
                    enslaved: sysfs.join("master").exists(),
                },
            );
        }
        self.elapsed = Duration::ZERO;
    }
}

fn collect_network(
    root: &Path,
    previous: &mut HashMap<String, NetCounters>,
    topology: &mut NetTopology,
    elapsed: Duration,
) -> NetworkStats {
    let Some(text) = read_proc_ns_file(root, "net/dev") else {
        return NetworkStats::default();
    };
    let current = parse_net_dev(&text);
    topology.elapsed += elapsed;
    let missing_meta = current
        .keys()
        .any(|name| include_interface(name) && !topology.metas.contains_key(name));
    if topology.metas.is_empty() || missing_meta || topology.elapsed >= Duration::from_secs(5) {
        topology.refresh(root, &current);
    }
    let elapsed_secs = elapsed.as_secs_f64();
    let valid_elapsed = elapsed_secs.is_finite() && elapsed_secs > 0.0;
    let mut interfaces = Vec::new();

    for (name, cur) in &current {
        if !include_interface(name) {
            continue;
        }
        let meta = topology.metas.get(name).cloned().unwrap_or_default();
        // Skip bridge/bond/team ports: traffic is counted once at their master.
        if meta.enslaved {
            continue;
        }
        let prev = previous.get(name);
        let diff = |get: fn(&NetCounters) -> u64| -> u64 {
            match prev {
                Some(p) => get(cur).saturating_sub(get(p)),
                None => 0,
            }
        };
        let rates = |delta: u64| {
            if valid_elapsed {
                rate_per_sec(delta, elapsed_secs)
            } else {
                0.0
            }
        };
        interfaces.push(NetworkInterface {
            name: name.clone(),
            operstate: if meta.operstate.is_empty() {
                "unknown".to_string()
            } else {
                meta.operstate
            },
            speed_mbps: meta.speed_mbps,
            wireless: meta.wireless,
            rx_bytes_total: cur.rx_bytes,
            tx_bytes_total: cur.tx_bytes,
            rx_bytes_per_s: rates(diff(|c| c.rx_bytes)),
            tx_bytes_per_s: rates(diff(|c| c.tx_bytes)),
            rx_packets_total: cur.rx_packets,
            tx_packets_total: cur.tx_packets,
            rx_packets_per_s: rates(diff(|c| c.rx_packets)),
            tx_packets_per_s: rates(diff(|c| c.tx_packets)),
            rx_errors: cur.rx_errors,
            tx_errors: cur.tx_errors,
        });
    }

    *previous = current
        .into_iter()
        .filter(|(name, _)| include_interface(name))
        .collect();

    interfaces.sort_by(|a, b| {
        let a_key = a.rx_bytes_per_s.max(a.tx_bytes_per_s);
        let b_key = b.rx_bytes_per_s.max(b.tx_bytes_per_s);
        b_key
            .total_cmp(&a_key)
            .then_with(|| a.name.cmp(&b.name))
    });

    let rx_total: f64 = interfaces.iter().map(|i| i.rx_bytes_per_s).sum();
    let tx_total: f64 = interfaces.iter().map(|i| i.tx_bytes_per_s).sum();
    NetworkStats {
        rx_bytes_per_s: round2(rx_total),
        tx_bytes_per_s: round2(tx_total),
        interfaces,
    }
}

// ──────────────────────────────── processes ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcStatLine {
    pid: u32,
    comm: String,
    state: char,
    utime: u64,
    stime: u64,
    num_threads: u64,
    starttime: u64,
    rss_pages: u64,
}

/// Parse a `/proc/<pid>/stat` line. The comm field is enclosed in parentheses
/// and may itself contain spaces or parentheses, so locate the last `)`.
fn parse_proc_stat_line(line: &str) -> Option<ProcStatLine> {
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = line[..open].trim().parse::<u32>().ok()?;
    let comm = line[open + 1..close].to_string();
    let rest: Vec<&str> = line[close + 1..].split_whitespace().collect();
    // Need through field 24 (rss), which is index 21 after comm.
    if rest.len() < 22 {
        return None;
    }
    let state = rest[0].chars().next()?;
    let utime = rest[11].parse::<u64>().ok()?;
    let stime = rest[12].parse::<u64>().ok()?;
    let num_threads = rest[17].parse::<u64>().unwrap_or(1);
    let starttime = rest[19].parse::<u64>().unwrap_or(0);
    let rss_pages = rest[21]
        .parse::<i64>()
        .unwrap_or(0)
        .max(0) as u64;
    Some(ProcStatLine {
        pid,
        comm,
        state,
        utime,
        stime,
        num_threads,
        starttime,
        rss_pages,
    })
}

fn scan_proc_ticks(root: &Path) -> HashMap<u32, (u64, u64)> {
    let mut map = HashMap::new();
    for (name, path) in sorted_dir_entries(&root.join("proc")) {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(text) = read_text_at(&path.join("stat")) else {
            continue;
        };
        let Some(info) = parse_proc_stat_line(&text) else {
            continue;
        };
        map.insert(
            info.pid,
            (info.starttime, info.utime.saturating_add(info.stime)),
        );
    }
    map
}

fn page_size() -> u64 {
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as u64
    } else {
        DEFAULT_PAGE_SIZE
    }
}

/// Scan `/proc/[0-9]+/stat` (RSS comes from field 24 of the same file, so one
/// read per process is enough — no extra `statm` open).
///
/// CPU% follows the top-style convention where 100% = one fully busy logical
/// CPU:
///   `cpu_pct = delta_proc_ticks / elapsed_ticks * 100`
/// where `elapsed_ticks` is the CPU-jiffy time elapsed on ONE logical CPU:
///   `elapsed_ticks = delta_total_jiffies_across_all_cpus / logical_cpus`
/// which equals `wall_elapsed * USER_HZ`. Equivalently:
///   `delta_proc / delta_total_jiffies * logical_cpus * 100`.
/// If `/proc/stat` deltas are unavailable we fall back to `wall * USER_HZ`.
/// Processes first seen without a baseline use their cumulative ticks (a new
/// process could only have accrued CPU time during this interval).
fn collect_processes(
    root: &Path,
    previous: &mut HashMap<u32, (u64, u64)>,
    total_cpu_delta_ticks: u64,
    logical_cpus: usize,
    elapsed: Duration,
    mem_total: u64,
    threads_fallback: Option<u64>,
) -> ProcessStats {
    let pages_to_bytes = page_size();
    let elapsed_secs = elapsed.as_secs_f64();
    let ticks_per_cpu = if total_cpu_delta_ticks > 0 && logical_cpus > 0 {
        total_cpu_delta_ticks as f64 / logical_cpus as f64
    } else if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs * USER_HZ
    } else {
        0.0
    };
    let cpu_cap = logical_cpus.max(1) as f64 * 100.0;

    let mut infos: Vec<ProcessInfo> = Vec::new();
    let mut new_prev: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut running = 0usize;
    let mut sleeping = 0usize;
    let mut threads_sum = 0u64;

    for (name, path) in sorted_dir_entries(&root.join("proc")) {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(text) = read_text_at(&path.join("stat")) else {
            continue;
        };
        let Some(stat) = parse_proc_stat_line(&text) else {
            continue;
        };
        let ticks = stat.utime.saturating_add(stat.stime);
        let delta_ticks = match previous.get(&stat.pid) {
            Some(&(prev_start, prev_ticks)) if prev_start == stat.starttime => {
                ticks.saturating_sub(prev_ticks)
            }
            // New process (or reused PID with a new start time).
            _ => ticks,
        };
        new_prev.insert(stat.pid, (stat.starttime, ticks));

        let cpu_pct = if ticks_per_cpu > 0.0 {
            // top-style: 100% = one full logical CPU, so a multithreaded
            // process may exceed 100% up to logical_cpus * 100%.
            round2((delta_ticks as f64 / ticks_per_cpu * 100.0).clamp(0.0, cpu_cap))
        } else {
            0.0
        };

        let mem_bytes = stat.rss_pages.saturating_mul(pages_to_bytes);
        let mem_pct = if mem_total > 0 {
            clamp_pct(mem_bytes as f64 / mem_total as f64 * 100.0)
        } else {
            0.0
        };

        let mut comm = stat.comm.trim().to_string();
        if comm.is_empty() {
            comm = read_trim_at(&path.join("comm")).unwrap_or_else(|| "unknown".to_string());
        }

        match stat.state {
            'R' => running += 1,
            'S' | 'D' => sleeping += 1,
            _ => {}
        }
        threads_sum = threads_sum.saturating_add(stat.num_threads);

        infos.push(ProcessInfo {
            pid: stat.pid,
            name: comm,
            cpu_pct,
            mem_bytes,
            mem_pct,
        });
    }
    *previous = new_prev;

    let total = infos.len();
    let threads = if threads_sum > 0 {
        usize::try_from(threads_sum).unwrap_or(usize::MAX)
    } else {
        threads_fallback
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0)
    };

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

    ProcessStats {
        total,
        running,
        sleeping,
        threads,
        top_cpu,
        top_mem,
    }
}

// ──────────────────────────────── collector ─────────────────────────────────

pub struct Collector {
    host_root: PathBuf,
    prev_cpu: Option<CpuTimes>,
    prev_cores: BTreeMap<usize, CpuTimes>,
    prev_diskstats: HashMap<String, DiskCounters>,
    prev_net: HashMap<String, NetCounters>,
    prev_proc_ticks: HashMap<u32, (u64, u64)>,
    prev_rapl: HashMap<String, (u64, u64)>,
    /// Stable kernel boot time (from `/proc/stat` btime, frozen fallback).
    boot_time_secs: Option<u64>,
    // Static host/CPU identity, read once at startup instead of every sample.
    cpu_info: CpuInfoParsed,
    host_os_name: String,
    host_hostname: String,
    host_kernel: String,
    host_cpu_model: String,
    hwmon: HwmonTopology,
    // Expensive /proc process scan runs on a slower cadence and is cached.
    proc_elapsed: Duration,
    proc_cpu_ticks: u64,
    proc_cache: ProcessStats,
    proc_ready: bool,
    // Power-supply and network sysfs metadata refresh on a slower cadence.
    power_elapsed: Duration,
    power_cache: Option<PowerSupplyInfo>,
    net_topology: NetTopology,
}

impl Collector {
    /// `host_root` is "/" on bare metal or "/host" inside the container when the
    /// host root filesystem is mounted read-only there. All `/proc`, `/sys`,
    /// `/etc` reads and `statvfs` calls are resolved relative to this root.
    /// Captures baselines so the next `collect` can compute rates.
    pub fn new(host_root: &Path) -> Result<Self, String> {
        let meta = fs::metadata(host_root).map_err(|err| {
            format!(
                "cannot access host root '{}': {err}",
                host_root.display()
            )
        })?;
        if !meta.is_dir() {
            return Err(format!(
                "host root '{}' is not a directory",
                host_root.display()
            ));
        }
        let cpu_info = read_text_rel(host_root, "proc/cpuinfo")
            .map(|t| parse_cpuinfo(&t))
            .unwrap_or_default();
        let host_os_name = read_text_rel(host_root, "etc/os-release")
            .or_else(|| read_text_rel(host_root, "usr/lib/os-release"))
            .and_then(|t| parse_os_release(&t))
            .unwrap_or_default();
        let host_hostname = read_trim_rel(host_root, "etc/hostname")
            .or_else(|| read_trim_rel(host_root, "proc/sys/kernel/hostname"))
            .unwrap_or_default();
        let host_kernel =
            read_trim_rel(host_root, "proc/sys/kernel/osrelease").unwrap_or_default();
        let host_cpu_model = if cpu_info.model.is_empty() {
            read_trim_rel(host_root, "sys/firmware/devicetree/base/model")
                .or_else(|| read_trim_rel(host_root, "proc/device-tree/model"))
                .map(|s| s.trim_matches('\0').trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default()
        } else {
            cpu_info.model.clone()
        };
        let mut collector = Self {
            host_root: host_root.to_path_buf(),
            prev_cpu: None,
            prev_cores: BTreeMap::new(),
            prev_diskstats: HashMap::new(),
            prev_net: HashMap::new(),
            prev_proc_ticks: HashMap::new(),
            prev_rapl: HashMap::new(),
            boot_time_secs: None,
            cpu_info,
            host_os_name,
            host_hostname,
            host_kernel,
            host_cpu_model,
            hwmon: HwmonTopology::scan(host_root),
            proc_elapsed: Duration::ZERO,
            proc_cpu_ticks: 0,
            proc_cache: ProcessStats::default(),
            proc_ready: false,
            power_elapsed: Duration::ZERO,
            power_cache: None,
            net_topology: NetTopology::default(),
        };
        collector.capture_baselines();
        Ok(collector)
    }

    fn capture_baselines(&mut self) {
        let root = self.host_root.clone();
        if let Some(text) = read_text_rel(&root, "proc/stat") {
            let parsed = parse_proc_stat(&text);
            self.prev_cpu = parsed.total;
            self.prev_cores = parsed.cores;
            self.boot_time_secs = parsed.btime;
        }
        // Fallback when btime is missing: freeze boot_time once from uptime.
        if self.boot_time_secs.is_none() {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let uptime = read_text_rel(&root, "proc/uptime")
                .and_then(|t| parse_uptime_secs(&t))
                .unwrap_or(0);
            self.boot_time_secs = Some(now.saturating_sub(uptime));
        }
        if let Some(text) = read_text_rel(&root, "proc/diskstats") {
            self.prev_diskstats = parse_diskstats(&text);
        }
        if let Some(text) = read_proc_ns_file(&root, "net/dev") {
            self.prev_net = parse_net_dev(&text)
                .into_iter()
                .filter(|(name, _)| include_interface(name))
                .collect();
        }
        self.prev_proc_ticks = scan_proc_ticks(&root);
        self.prev_rapl = read_rapl_baseline(&root);
    }

    fn collect_rapl(
        &mut self,
        root: &Path,
        elapsed_secs: f64,
    ) -> (Vec<PowerSensorReading>, Option<f64>) {
        let mut sensors: Vec<PowerSensorReading> = Vec::new();
        let mut new_prev: HashMap<String, (u64, u64)> = HashMap::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut total_top = 0.0;
        let mut total_all = 0.0;
        let mut top_any = false;

        for (entry_name, dir) in sorted_dir_entries(&root.join("sys/class/powercap")) {
            if !entry_name.starts_with("intel-rapl") || !dir.is_dir() {
                continue;
            }
            let Some(energy) = read_u64_at(&dir.join("energy_uj")) else {
                continue;
            };
            let prev = self.prev_rapl.get(&entry_name).copied();
            let raw_max = read_u64_at(&dir.join("max_energy_range_uj")).unwrap_or(0);
            let max_range = if raw_max > 0 {
                raw_max
            } else {
                prev.map(|(_, m)| m).unwrap_or(0)
            };
            new_prev.insert(entry_name.clone(), (energy, max_range));
            let Some((prev_energy, prev_max)) = prev else {
                // No baseline for this domain yet; don't fabricate a reading.
                continue;
            };
            let max = if max_range > 0 { max_range } else { prev_max };
            let watts = rapl_delta_watts(prev_energy, energy, max, elapsed_secs);
            let label_attr = read_trim_at(&dir.join("name"));
            let mut label = label_attr.clone().unwrap_or_else(|| entry_name.clone());
            if !seen.insert(("rapl".to_string(), label.clone())) {
                label = format!("{label} ({entry_name})");
                if !seen.insert(("rapl".to_string(), label.clone())) {
                    continue;
                }
            }
            let is_top_level = label_attr
                .as_deref()
                .map(|l| l.to_ascii_lowercase().starts_with("package"))
                .unwrap_or(false)
                || entry_name.matches(':').count() <= 1;
            total_all += watts;
            if is_top_level {
                total_top += watts;
                top_any = true;
            }
            sensors.push(PowerSensorReading {
                label,
                source: "rapl".to_string(),
                watts,
            });
        }
        self.prev_rapl = new_prev;

        let total = if top_any {
            Some(round2(total_top))
        } else if !sensors.is_empty() {
            Some(round2(total_all))
        } else {
            None
        };
        (sensors, total)
    }

    /// Produce a full snapshot. `elapsed` is wall time since the previous
    /// baseline or collect call. Never panics on missing/unreadable/malformed
    /// files and performs no sleeps.
    pub fn collect(&mut self, elapsed: Duration) -> Snapshot {
        let started = Instant::now();
        let root = self.host_root.clone();
        let elapsed_secs = elapsed.as_secs_f64();
        let interval_ms = (elapsed.as_millis().min(u64::MAX as u128) as u64).max(1);

        // ── CPU ──
        let mut cpu_stats = CpuStats::default();
        let mut per_core: Vec<CoreStats> = Vec::new();
        let mut total_cpu_delta_ticks = 0u64;

        if let Some(text) = read_text_rel(&root, "proc/stat") {
            let parsed = parse_proc_stat(&text);
            if let Some(btime) = parsed.btime {
                self.boot_time_secs = Some(btime);
            }
            if let Some(cur_total) = parsed.total {
                if let Some(prev) = self.prev_cpu {
                    let usage = compute_cpu_usage(&prev, &cur_total);
                    cpu_stats.usage_pct = usage.usage_pct;
                    cpu_stats.user_pct = usage.user_pct;
                    cpu_stats.system_pct = usage.system_pct;
                    cpu_stats.iowait_pct = usage.iowait_pct;
                    cpu_stats.irq_pct = usage.irq_pct;
                    cpu_stats.softirq_pct = usage.softirq_pct;
                    cpu_stats.steal_pct = usage.steal_pct;
                    cpu_stats.idle_pct = usage.idle_pct;
                    total_cpu_delta_ticks = usage.total_delta;
                }
                self.prev_cpu = Some(cur_total);
            }
            for (id, cur) in &parsed.cores {
                let usage_pct = self
                    .prev_cores
                    .get(id)
                    .map(|prev| compute_cpu_usage(prev, cur).usage_pct)
                    .unwrap_or(0.0);
                let frequency_mhz = read_cpufreq_mhz(&root, *id)
                    .or_else(|| self.cpu_info.mhz.get(id).copied())
                    .map(round2);
                per_core.push(CoreStats {
                    id: *id,
                    usage_pct,
                    frequency_mhz,
                });
            }
            self.prev_cores = parsed.cores;
        }
        per_core.sort_by_key(|core| core.id);
        let logical_cpus = if !per_core.is_empty() {
            per_core.len()
        } else {
            self.cpu_info.count
        };
        let freqs: Vec<f64> = per_core
            .iter()
            .filter_map(|core| core.frequency_mhz)
            .collect();
        cpu_stats.frequency_mhz = if !freqs.is_empty() {
            Some(round2(freqs.iter().sum::<f64>() / freqs.len() as f64))
        } else if !self.cpu_info.mhz.is_empty() {
            Some(round2(
                self.cpu_info.mhz.values().sum::<f64>() / self.cpu_info.mhz.len() as f64,
            ))
        } else {
            None
        };
        cpu_stats.per_core = per_core;

        // ── Memory ──
        let memory = read_text_rel(&root, "proc/meminfo")
            .map(|text| build_memory_stats(&parse_meminfo(&text)))
            .unwrap_or_default();

        // ── Host identity (static fields cached at startup) ──
        let uptime_secs = read_text_rel(&root, "proc/uptime")
            .and_then(|t| parse_uptime_secs(&t))
            .unwrap_or(0);
        let load = read_text_rel(&root, "proc/loadavg")
            .map(|t| parse_loadavg(&t))
            .unwrap_or_default();
        let mut host = HostInfo {
            hostname: self.host_hostname.clone(),
            os_name: self.host_os_name.clone(),
            kernel_version: self.host_kernel.clone(),
            architecture: std::env::consts::ARCH.to_string(),
            cpu_model: self.host_cpu_model.clone(),
            logical_cpus,
            uptime_secs,
            boot_time: 0,
            load_avg: load.loads,
        };

        // ── Temperatures / fans / voltages / hwmon power ──
        let HwmonData {
            temperatures,
            fans,
            voltages,
            power_sensors: hwmon_power_sensors,
        } = self.hwmon.read();
        cpu_stats.temperature_c = select_cpu_temperature(&temperatures);

        // ── Power (AC/battery, RAPL, hwmon power, battery discharge) ──
        self.power_elapsed += elapsed;
        let power_supply = if self.power_cache.is_none()
            || self.power_elapsed >= Duration::from_secs(5)
        {
            let info = collect_power_supply(&root);
            self.power_elapsed = Duration::ZERO;
            self.power_cache = Some(info.clone());
            info
        } else {
            self.power_cache.clone().unwrap_or_default()
        };
        let (mut power_sensors, rapl_draw) = self.collect_rapl(&root, elapsed_secs);
        let hwmon_power_any = !hwmon_power_sensors.is_empty();
        let hwmon_power_sum: f64 = hwmon_power_sensors.iter().map(|s| s.watts).sum();
        power_sensors.extend(hwmon_power_sensors);
        power_sensors.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| a.label.cmp(&b.label))
        });
        power_sensors.dedup_by(|a, b| a.source == b.source && a.label == b.label);

        let (battery_pct, battery_status) = aggregate_batteries(&power_supply.batteries);
        let battery_draw = {
            let sum: f64 = power_supply
                .batteries
                .iter()
                .filter(|b| b.status.eq_ignore_ascii_case("Discharging"))
                .filter_map(|b| b.power_w.filter(|w| *w > 0.0))
                .sum();
            if sum.is_finite() && sum > 0.0 {
                Some(round2(sum))
            } else {
                None
            }
        };
        let (power_draw_w, power_source) = if let Some(draw) = rapl_draw {
            (Some(draw), Some("rapl".to_string()))
        } else if hwmon_power_any {
            (Some(round2(hwmon_power_sum)), Some("hwmon".to_string()))
        } else if let Some(draw) = battery_draw {
            (Some(draw), Some("battery".to_string()))
        } else {
            (None, None)
        };
        let power = PowerStats {
            ac_online: power_supply.ac_online,
            battery_present: !power_supply.batteries.is_empty(),
            battery_pct,
            battery_status,
            batteries: power_supply.batteries,
            power_draw_w,
            power_source,
            sensors: power_sensors,
        };

        // ── Disk I/O ──
        let disk_rates = match read_text_rel(&root, "proc/diskstats") {
            Some(text) => {
                let current = parse_diskstats(&text);
                let rates = compute_disk_rates(&current, &self.prev_diskstats, elapsed);
                self.prev_diskstats = current;
                rates
            }
            None => HashMap::new(),
        };

        // ── Filesystems & physical disks ──
        let filesystems = collect_filesystems(&root, &self.prev_diskstats, &disk_rates);
        let disks = collect_disks(&root, &disk_rates);

        // ── Network ──
        let network = collect_network(&root, &mut self.prev_net, &mut self.net_topology, elapsed);

        // ── Processes (scan every ~5 s; cached in between to stay light) ──
        self.proc_elapsed += elapsed;
        self.proc_cpu_ticks = self.proc_cpu_ticks.saturating_add(total_cpu_delta_ticks);
        let processes = if !self.proc_ready || self.proc_elapsed >= Duration::from_secs(5) {
            let result = collect_processes(
                &root,
                &mut self.prev_proc_ticks,
                self.proc_cpu_ticks,
                logical_cpus,
                self.proc_elapsed,
                memory.total_bytes,
                load.tasks_total,
            );
            self.proc_elapsed = Duration::ZERO;
            self.proc_cpu_ticks = 0;
            self.proc_ready = true;
            self.proc_cache = result.clone();
            result
        } else {
            self.proc_cache.clone()
        };

        // ── Finalize timestamps ──
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        host.boot_time = self
            .boot_time_secs
            .unwrap_or_else(|| timestamp.saturating_sub(host.uptime_secs));
        let collection_ms = round2(started.elapsed().as_secs_f64() * 1000.0);

        Snapshot {
            schema_version: SCHEMA_VERSION,
            timestamp,
            interval_ms,
            collection_ms,
            host,
            cpu: cpu_stats,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "staty-collector-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn cpu_usage_delta_folds_nice_into_user() {
        let prev = parse_cpu_times_fields(&["100", "10", "50", "800", "20", "0", "5", "0"]).unwrap();
        let cur = parse_cpu_times_fields(&["160", "20", "70", "850", "40", "0", "10", "0"]).unwrap();
        let usage = compute_cpu_usage(&prev, &cur);
        assert_eq!(usage.total_delta, 165);
        assert_eq!(usage.usage_pct, 69.7);
        assert_eq!(usage.user_pct, 42.42); // (60 + 10) / 165
        assert_eq!(usage.system_pct, 12.12);
        assert_eq!(usage.iowait_pct, 12.12);
        assert_eq!(usage.softirq_pct, 3.03);
        assert_eq!(usage.idle_pct, 30.3);
    }

    #[test]
    fn cpu_usage_counter_reset_yields_zero() {
        let prev = parse_cpu_times_fields(&["100", "0", "50", "800", "0", "0", "0", "0"]).unwrap();
        let cur = parse_cpu_times_fields(&["10", "0", "5", "80", "0", "0", "0", "0"]).unwrap();
        let usage = compute_cpu_usage(&prev, &cur);
        assert_eq!(usage, CpuUsage::default());
        assert_eq!(usage.usage_pct, 0.0);
    }

    #[test]
    fn proc_stat_parses_total_and_per_core() {
        let parsed = parse_proc_stat(
            "cpu  100 0 50 800 2 0 3 0 99 0\n\
             cpu0 50 0 25 400 1 0 1 0 0 0\n\
             cpu1 50 0 25 400 1 0 2 0 0 0\n\
             btime 1796611889\n\
             intr 12345 0 0\n\
             ctxt 999\n",
        );
        assert_eq!(parsed.btime, Some(1796611889));
        let total = parsed.total.unwrap();
        assert_eq!(total.user, 100);
        assert_eq!(total.system, 50);
        assert_eq!(total.idle, 800);
        assert_eq!(total.iowait, 2);
        assert_eq!(total.softirq, 3);
        assert_eq!(parsed.cores.len(), 2);
        assert_eq!(parsed.cores.get(&1).unwrap().softirq, 2);
        assert!(parse_proc_stat("cpu short line\n").total.is_none());
    }

    #[test]
    fn meminfo_builds_expected_stats() {
        let raw = parse_meminfo(
            "MemTotal:       1000 kB\n\
             MemFree:         100 kB\n\
             MemAvailable:    400 kB\n\
             Buffers:          50 kB\n\
             Cached:          300 kB\n\
             SReclaimable:     40 kB\n\
             Shmem:            20 kB\n\
             SwapTotal:       200 kB\n\
             SwapFree:        150 kB\n",
        );
        let mem = build_memory_stats(&raw);
        assert_eq!(mem.total_bytes, 1_024_000);
        assert_eq!(mem.available_bytes, 409_600);
        assert_eq!(mem.used_bytes, 614_400);
        assert_eq!(mem.used_pct, 60.0);
        assert_eq!(mem.cached_bytes, 327_680); // Cached + SReclaimable - Shmem
        assert_eq!(mem.swap_total_bytes, 204_800);
        assert_eq!(mem.swap_used_bytes, 51_200);
        assert_eq!(mem.swap_pct, 25.0);
    }

    #[test]
    fn meminfo_available_fallback_and_empty_input() {
        let raw = parse_meminfo(
            "MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 300 kB\nSReclaimable: 40 kB\n",
        );
        let mem = build_memory_stats(&raw);
        assert_eq!(mem.available_bytes, 490 * 1024);
        assert_eq!(mem.used_bytes, 510 * 1024);
        let empty = build_memory_stats(&MemRaw::default());
        assert_eq!(empty.used_pct, 0.0);
        assert_eq!(empty.swap_pct, 0.0);
    }

    #[test]
    fn mounts_filter_virtual_dedupe_and_unescape() {
        let mounts = parse_mounts(
            "/dev/mapper/ubuntu--vg-ubuntu--lv / ext4 rw,relatime 0 0\n\
             proc /proc proc rw,nosuid 0 0\n\
             tmpfs /run tmpfs rw,size=1024k 0 0\n\
             /dev/sda2 /boot ext4 ro,relatime 0 0\n\
             /dev/sdd3 /media/ssd\\040extra ext4 rw,relatime 0 0\n\
             overlay /var/lib/docker/overlay2/abc/merged overlay rw 0 0\n\
             /dev/sdc1 /media/gold exfat rw,relatime 0 0\n\
             /dev/sdc1 /media/gold exfat rw,relatime 0 0\n\
             malformed line\n",
        );
        let selected = select_mounts(mounts);
        let points: Vec<&str> = selected.iter().map(|m| m.mount_point.as_str()).collect();
        assert_eq!(
            points,
            vec!["/", "/boot", "/media/ssd extra", "/media/gold"]
        );
        assert!(selected[1].options.split(',').any(|o| o == "ro"));
        assert_eq!(selected[3].fs_type, "exfat");
    }

    #[test]
    fn mount_read_only_prefers_host_options_over_bind_statvfs() {
        // Host mounted rw but bind-mounted ro into the container: statvfs says ro.
        assert!(!mount_is_read_only("rw,relatime", true));
        assert!(mount_is_read_only("ro,relatime", false));
        assert!(mount_is_read_only("ro", true));
        // Unknown options fall back to statvfs.
        assert!(mount_is_read_only("relatime", true));
        assert!(!mount_is_read_only("relatime", false));
    }

    #[test]
    fn diskstats_parse_and_rates() {
        let prev = parse_diskstats(
            "   8       0 sda 50 0 100 5 20 0 40 8 0 10 0 0 0 0 0 0\n\
               8      16 sdb 1 0 2 0 0 0 0 0 0 0 0 0 0 0 0\n",
        );
        let cur = parse_diskstats(
            "   8       0 sda 60 0 140 7 25 0 50 9 0 30 0 0 0 0 0 0\n\
               8      16 sdb 3 0 6 0 0 0 0 0 0 0 0 0 0 0 0\n",
        );
        let rates = compute_disk_rates(&cur, &prev, Duration::from_secs(2));
        let sda = rates.get("sda").unwrap();
        assert_eq!(sda.read_bytes_per_s, 40.0 * 512.0 / 2.0);
        assert_eq!(sda.write_bytes_per_s, 10.0 * 512.0 / 2.0);
        assert_eq!(sda.read_iops, 5.0);
        assert_eq!(sda.write_iops, 2.5);
        assert_eq!(sda.io_util_pct, 1.0);
        let sdb = rates.get("sdb").unwrap();
        assert_eq!(sdb.read_iops, 1.0);
    }

    #[test]
    fn net_dev_parse_and_interface_filter() {
        let text = "Inter-|   Receive                                                |  Transmit\n\
                     face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                     lo: 100 1 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n\
                     enp0s25: 1000 10 1 0 0 0 0 0 2000 20 2 0 0 0 0 0\n\
                     tailscale0: 5 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0\n\
                     wlp3s0: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
                     veth1234: 9 9 0 0 0 0 0 0 9 9 0 0 0 0 0 0\n\
                     br-abcdef: 9 9 0 0 0 0 0 0 9 9 0 0 0 0 0 0\n\
                     docker0: 9 9 0 0 0 0 0 0 9 9 0 0 0 0 0 0\n";
        let parsed = parse_net_dev(text);
        assert!(parsed.contains_key("lo"));
        assert_eq!(parsed["enp0s25"].rx_bytes, 1000);
        assert_eq!(parsed["enp0s25"].rx_errors, 1);
        assert_eq!(parsed["enp0s25"].tx_bytes, 2000);
        assert_eq!(parsed["enp0s25"].tx_errors, 2);
        let kept: Vec<&str> = parsed
            .keys()
            .map(String::as_str)
            .filter(|name| include_interface(name))
            .collect();
        assert_eq!(kept.len(), 3);
        assert!(kept.contains(&"enp0s25"));
        assert!(kept.contains(&"tailscale0"));
        assert!(kept.contains(&"wlp3s0"));
        assert!(!include_interface("lo"));
        assert!(!include_interface("veth0"));
        assert!(!include_interface("br-deadbeef"));
        assert!(!include_interface("docker0"));
        assert!(!include_interface("virbr0"));
    }

    #[test]
    fn battery_parsing_health_and_time_remaining() {
        let attrs = [
            ("present", "1"),
            ("status", "Discharging"),
            ("capacity", "80"),
            ("energy_now", "40000000"),
            ("energy_full", "50000000"),
            ("energy_full_design", "60000000"),
            ("power_now", "10000000"),
            ("voltage_now", "12000000"),
            ("cycle_count", "100"),
        ];
        let get = |key: &str| {
            attrs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        };
        let battery = battery_from_get("BAT0", &get).unwrap();
        assert_eq!(battery.capacity_pct, Some(80.0));
        assert_eq!(battery.energy_now_wh, Some(40.0));
        assert_eq!(battery.energy_full_wh, Some(50.0));
        assert_eq!(battery.energy_full_design_wh, Some(60.0));
        assert_eq!(battery.power_w, Some(10.0));
        assert_eq!(battery.voltage_v, Some(12.0));
        assert_eq!(battery.cycle_count, Some(100));
        assert_eq!(battery.health_pct, Some(83.33));
        assert_eq!(battery.time_remaining_secs, Some(14_400));

        // power_now = 0 falls back to current_now * voltage_now.
        let attrs_zero = [
            ("present", "1"),
            ("status", "Discharging"),
            ("energy_now", "40000000"),
            ("energy_full", "50000000"),
            ("power_now", "0"),
            ("current_now", "2000000"),
            ("voltage_now", "12000000"),
        ];
        let get_zero = |key: &str| {
            attrs_zero
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        };
        let b2 = battery_from_get("BAT1", &get_zero).unwrap();
        assert_eq!(b2.power_w, Some(24.0));
        assert_eq!(b2.health_pct, None);
        assert_eq!(b2.time_remaining_secs, Some(6_000));

        // Absent battery and empty phantom slot yield None.
        let get_absent = |key: &str| (key == "present").then(|| "0".to_string());
        assert!(battery_from_get("BATX", &get_absent).is_none());
        let get_empty = |_key: &str| None;
        assert!(battery_from_get("BATY", &get_empty).is_none());
    }

    #[test]
    fn rapl_delta_handles_wrap_and_zero_elapsed() {
        assert_eq!(rapl_delta_watts(0, 10_000_000, 50_000_000, 2.0), 5.0);
        assert_eq!(
            rapl_delta_watts(999_000_000, 1_000_000, 1_000_000_000, 2.0),
            1.0
        );
        assert_eq!(rapl_delta_watts(0, 10_000_000, 50_000_000, 0.0), 0.0);
    }

    #[test]
    fn cpu_temperature_prefers_package_then_hottest() {
        let probe = |source: &str, label: &str, c: f64| TemperatureReading {
            source: source.to_string(),
            label: label.to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        };
        let temps = vec![
            probe("acpitz", "acpitz temp1", 80.0),
            probe("coretemp", "Core 0", 70.0),
            probe("coretemp", "Package id 0", 55.0),
        ];
        assert_eq!(select_cpu_temperature(&temps), Some(55.0));
        let generic = vec![
            probe("acpitz", "acpitz temp1", 70.0),
            probe("thinkpad", "CPU", 60.0),
        ];
        assert_eq!(select_cpu_temperature(&generic), Some(70.0));
        assert_eq!(select_cpu_temperature(&[]), None);
    }

    #[test]
    fn hwmon_collects_valid_probes_fans_voltages_and_power() {
        let root = temp_root("hwmon");
        write_file(&root, "sys/class/hwmon/hwmon0/name", "coretemp\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_input", "55000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_label", "Package id 0\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_max", "100000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_crit", "105000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/fan1_input", "2400\n");
        write_file(&root, "sys/class/hwmon/hwmon0/in0_input", "12000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/power1_average", "5000000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/power1_input", "6000000\n");
        // Invalid zero-millidegree probe must be ignored.
        write_file(&root, "sys/class/hwmon/hwmon1/name", "thinkpad\n");
        write_file(&root, "sys/class/hwmon/hwmon1/temp1_input", "0\n");
        // Thermal zone appears because no hwmon chip has this name/type.
        write_file(&root, "sys/class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
        write_file(&root, "sys/class/thermal/thermal_zone0/temp", "51000\n");

        let data = collect_hwmon(&root);
        assert_eq!(data.temperatures.len(), 2);
        let package = data
            .temperatures
            .iter()
            .find(|t| t.source == "coretemp")
            .unwrap();
        assert_eq!(package.label, "Package id 0");
        assert_eq!(package.current_c, 55.0);
        assert_eq!(package.high_c, Some(100.0));
        assert_eq!(package.critical_c, Some(105.0));
        assert!(data
            .temperatures
            .iter()
            .any(|t| t.source == "thermal_zone" && t.label == "x86_pkg_temp"));
        assert_eq!(data.fans.len(), 1);
        assert_eq!(data.fans[0].rpm, 2400);
        assert_eq!(data.voltages.len(), 1);
        assert_eq!(data.voltages[0].volts, 12.0);
        // power*_average is preferred over power*_input for the same index.
        assert_eq!(data.power_sensors.len(), 1);
        assert_eq!(data.power_sensors[0].watts, 5.0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn namespace_files_prefer_host_init_with_self_fallback() {
        let root = temp_root("ns");
        write_file(&root, "proc/1/net/dev", "from-init\n");
        write_file(&root, "proc/self/net/dev", "from-self\n");
        write_file(&root, "proc/self/mounts", "/dev/null /init-fallback ext4 ro 0 0\n");
        assert_eq!(
            read_proc_ns_file(&root, "net/dev").as_deref(),
            Some("from-init\n")
        );
        assert_eq!(
            read_proc_ns_file(&root, "mounts").as_deref(),
            Some("/dev/null /init-fallback ext4 ro 0 0\n")
        );
        let empty = temp_root("ns-empty");
        assert!(read_proc_ns_file(&empty, "mounts").is_none());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&empty).unwrap();
    }

    #[test]
    fn charge_based_battery_converts_to_energy() {
        let attrs = [
            ("present", "1"),
            ("status", "Discharging"),
            ("voltage_now", "12000000"),
            ("charge_now", "4000000"),
            ("charge_full", "5000000"),
            ("charge_full_design", "6000000"),
            ("power_now", "10000000"),
        ];
        let get = |key: &str| {
            attrs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        };
        let battery = battery_from_get("BAT0", &get).unwrap();
        assert_eq!(battery.energy_now_wh, Some(48.0));
        assert_eq!(battery.energy_full_wh, Some(60.0));
        assert_eq!(battery.energy_full_design_wh, Some(72.0));
        assert_eq!(battery.capacity_pct, Some(80.0));
        assert_eq!(battery.health_pct, Some(83.33));
        assert_eq!(battery.time_remaining_secs, Some(17_280));
        assert_eq!(charge_uah_to_uwh(4_000_000, 12_000_000), Some(48_000_000));
        assert_eq!(charge_uah_to_uwh(4_000_000, 0), None);
    }

    #[test]
    fn peripheral_batteries_are_ignored() {
        let root = temp_root("power");
        write_file(
            &root,
            "sys/class/power_supply/BAT0/uevent",
            "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_SCOPE=System\n\
             POWER_SUPPLY_PRESENT=1\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CAPACITY=80\n\
             POWER_SUPPLY_ENERGY_NOW=40000000\nPOWER_SUPPLY_ENERGY_FULL=50000000\n",
        );
        write_file(
            &root,
            "sys/class/power_supply/AC/uevent",
            "POWER_SUPPLY_NAME=AC\nPOWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=0\n",
        );
        write_file(
            &root,
            "sys/class/power_supply/hidpp_battery_0/uevent",
            "POWER_SUPPLY_NAME=hidpp_battery_0\nPOWER_SUPPLY_TYPE=Battery\n\
             POWER_SUPPLY_SCOPE=Device\nPOWER_SUPPLY_PRESENT=1\nPOWER_SUPPLY_CAPACITY=45\n",
        );
        let info = collect_power_supply(&root);
        assert_eq!(info.batteries.len(), 1);
        assert_eq!(info.batteries[0].name, "BAT0");
        assert_eq!(info.ac_online, Some(false));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn duplicate_hwmon_chip_names_stay_distinct() {
        let root = temp_root("hwmon-dup");
        write_file(&root, "sys/class/hwmon/hwmon0/name", "nvme\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_input", "40000\n");
        write_file(&root, "sys/class/hwmon/hwmon0/temp1_label", "Composite\n");
        write_file(&root, "sys/class/hwmon/hwmon1/name", "nvme\n");
        write_file(&root, "sys/class/hwmon/hwmon1/temp1_input", "45000\n");
        write_file(&root, "sys/class/hwmon/hwmon1/temp1_label", "Composite\n");
        let data = collect_hwmon(&root);
        assert_eq!(data.temperatures.len(), 2);
        let sources: Vec<&str> = data
            .temperatures
            .iter()
            .map(|t| t.source.as_str())
            .collect();
        assert!(sources.contains(&"nvme"));
        assert!(sources.contains(&"nvme #2"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn arm_thermal_zone_label_ranks_as_cpu_sensor() {
        let probe = |source: &str, label: &str, c: f64| TemperatureReading {
            source: source.to_string(),
            label: label.to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        };
        let temps = vec![
            probe("thermal_zone", "board-thermal", 80.0),
            probe("thermal_zone", "cpu-thermal", 52.0),
        ];
        assert_eq!(select_cpu_temperature(&temps), Some(52.0));
    }

    #[test]
    fn extra_virtual_interface_prefixes_excluded() {
        for name in ["veth1", "br-abc", "docker0", "virbr0", "lxcbr0", "lxdbr0", "cni0",
                     "flannel.1", "kube-ipvs0", "podman0", "vnet0", "dummy0"] {
            assert!(!include_interface(name), "{name} should be excluded");
        }
        for name in ["eth0", "enp0s25", "wlan0", "wlp3s0", "bond0", "br0", "wg0", "tun0"] {
            assert!(include_interface(name), "{name} should be included");
        }
    }
}
