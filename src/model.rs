//! Shared data model for Staty.
//!
//! This module is the contract between the Linux collector, the HTTP server,
//! the web dashboard, and the terminal UI. JSON field names are snake_case and
//! intentionally stable (`SCHEMA_VERSION`).

use serde::{Deserialize, Serialize};

/// Version of the JSON schema emitted by `/api/snapshot`.
pub const SCHEMA_VERSION: u32 = 1;

/// A complete point-in-time sample of host vitals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema_version: u32,
    /// Unix epoch seconds when the sample completed.
    pub timestamp: u64,
    /// Configured sampling interval in milliseconds.
    pub interval_ms: u64,
    /// Wall-clock time the collector spent producing this sample.
    pub collection_ms: f64,
    pub host: HostInfo,
    pub cpu: CpuStats,
    pub memory: MemoryStats,
    /// Hardware temperature probes (hwmon + thermal zones, deduplicated).
    pub temperatures: Vec<TemperatureReading>,
    /// Fan tachometers exposed through hwmon, if any.
    pub fans: Vec<FanReading>,
    /// Voltage rails exposed through hwmon, if any.
    pub voltages: Vec<VoltageReading>,
    pub power: PowerStats,
    /// Real (non-virtual) mounted filesystems with capacity and I/O rates.
    pub filesystems: Vec<FilesystemStats>,
    /// Whole physical block devices with I/O rates.
    pub disks: Vec<DiskStats>,
    pub network: NetworkStats,
    pub processes: ProcessStats,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            timestamp: 0,
            interval_ms: 1000,
            collection_ms: 0.0,
            host: HostInfo::default(),
            cpu: CpuStats::default(),
            memory: MemoryStats::default(),
            temperatures: Vec::new(),
            fans: Vec::new(),
            voltages: Vec::new(),
            power: PowerStats::default(),
            filesystems: Vec::new(),
            disks: Vec::new(),
            network: NetworkStats::default(),
            processes: ProcessStats::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HostInfo {
    pub hostname: String,
    /// Pretty OS name from /etc/os-release (e.g. "Ubuntu 22.04.5 LTS").
    pub os_name: String,
    pub kernel_version: String,
    pub architecture: String,
    pub cpu_model: String,
    pub logical_cpus: usize,
    pub uptime_secs: u64,
    /// Unix epoch seconds of boot (timestamp - uptime).
    pub boot_time: u64,
    /// 1/5/15 minute load averages from /proc/loadavg.
    pub load_avg: [f64; 3],
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CpuStats {
    /// Overall busy percentage (0-100) over the sample interval.
    pub usage_pct: f64,
    pub user_pct: f64,
    pub system_pct: f64,
    pub iowait_pct: f64,
    pub irq_pct: f64,
    pub softirq_pct: f64,
    pub steal_pct: f64,
    pub idle_pct: f64,
    /// Average current clock across cores in MHz, when readable.
    pub frequency_mhz: Option<f64>,
    /// Representative CPU temperature (package/silicon sensor preferred,
    /// otherwise the hottest valid probe), when available.
    pub temperature_c: Option<f64>,
    pub per_core: Vec<CoreStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CoreStats {
    pub id: usize,
    pub usage_pct: f64,
    pub frequency_mhz: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemoryStats {
    pub total_bytes: u64,
    /// total - available (MemAvailable), the modern `free` definition.
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub buffers_bytes: u64,
    /// Cached + SReclaimable - Shmem, clamped to zero.
    pub cached_bytes: u64,
    pub used_pct: f64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TemperatureReading {
    /// Human label, e.g. "Package id 0", "Core 1", "ACPI thermal zone".
    pub label: String,
    /// Chip/driver name, e.g. "coretemp", "thinkpad", "acpitz".
    pub source: String,
    pub current_c: f64,
    pub high_c: Option<f64>,
    pub critical_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FanReading {
    pub label: String,
    pub source: String,
    pub rpm: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VoltageReading {
    pub label: String,
    pub source: String,
    pub volts: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PowerStats {
    /// Mains adapter online state when a Mains power supply is reported.
    pub ac_online: Option<bool>,
    pub battery_present: bool,
    /// Aggregate battery charge percentage (energy-weighted when possible).
    pub battery_pct: Option<f64>,
    /// Aggregate battery status: "Charging", "Discharging", "Full",
    /// "Not charging", or "Unknown".
    pub battery_status: Option<String>,
    pub batteries: Vec<BatteryStats>,
    /// Best available system power draw in watts. Prefer RAPL/hwmon power
    /// sensors when available, otherwise battery discharge power.
    pub power_draw_w: Option<f64>,
    /// Where `power_draw_w` came from, e.g. "rapl", "hwmon", "battery".
    pub power_source: Option<String>,
    /// Individual power sensors (RAPL domains, hwmon power rails), when any.
    pub sensors: Vec<PowerSensorReading>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BatteryStats {
    pub name: String,
    pub status: String,
    pub capacity_pct: Option<f64>,
    pub energy_now_wh: Option<f64>,
    pub energy_full_wh: Option<f64>,
    pub energy_full_design_wh: Option<f64>,
    pub power_w: Option<f64>,
    pub voltage_v: Option<f64>,
    pub cycle_count: Option<u64>,
    /// energy_full / energy_full_design * 100, when both are readable.
    pub health_pct: Option<f64>,
    /// Estimated time until empty (discharging) or full (charging).
    pub time_remaining_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PowerSensorReading {
    pub label: String,
    pub source: String,
    pub watts: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FilesystemStats {
    pub mount_point: String,
    pub device: String,
    pub fs_type: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: f64,
    pub read_only: bool,
    /// Backing block device from /proc/diskstats (e.g. "sda3", "dm-0", "nvme0n1p2"),
    /// or None if the mount is not backed by a resolvable block device.
    pub disk_name: Option<String>,
    /// I/O rates for the backing block device over the sample interval.
    /// Zero when `disk_name` is None.
    pub read_bytes_per_s: f64,
    pub write_bytes_per_s: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    /// Block-device busy percentage over the interval, when available.
    pub io_util_pct: Option<f64>,
    /// Drive temperature when a hwmon sensor exists for the backing disk.
    pub temperature_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiskStats {
    /// Kernel block device name, e.g. "sda", "nvme0n1".
    pub name: String,
    pub model: Option<String>,
    pub size_bytes: u64,
    /// True for rotational media, false for SSD/NVMe, None if unknown.
    pub rotational: Option<bool>,
    pub read_bytes_per_s: f64,
    pub write_bytes_per_s: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    pub io_util_pct: f64,
    pub temperature_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetworkStats {
    /// Sum of rx/tx rates across the interfaces listed in `interfaces`.
    pub rx_bytes_per_s: f64,
    pub tx_bytes_per_s: f64,
    pub interfaces: Vec<NetworkInterface>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetworkInterface {
    pub name: String,
    /// /sys/class/net/<if>/operstate, e.g. "up", "down", "unknown".
    pub operstate: String,
    pub speed_mbps: Option<u64>,
    pub wireless: bool,
    pub rx_bytes_total: u64,
    pub tx_bytes_total: u64,
    pub rx_bytes_per_s: f64,
    pub tx_bytes_per_s: f64,
    pub rx_packets_total: u64,
    pub tx_packets_total: u64,
    pub rx_packets_per_s: f64,
    pub tx_packets_per_s: f64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProcessStats {
    pub total: usize,
    pub running: usize,
    pub sleeping: usize,
    pub threads: usize,
    pub top_cpu: Vec<ProcessInfo>,
    pub top_mem: Vec<ProcessInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    /// top-style CPU percentage: 100% equals one fully busy logical CPU.
    pub cpu_pct: f64,
    pub mem_bytes: u64,
    /// Percentage of total RAM.
    pub mem_pct: f64,
}
