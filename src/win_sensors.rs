//! Windows sensor probe.
//!
//! Provides a lightweight, read-only, best-effort source of thermal, fan,
//! voltage, battery/power and disk-model data for the cross-platform collector:
//!
//! - One hidden, time-limited `powershell.exe` process queries the relevant
//!   CIM/WMI classes and emits a compact UTF-8 JSON object. Missing classes or
//!   access-denied queries simply yield empty arrays.
//! - ASUS laptop fans are read directly from `\\.\ATKACPI` with read-only
//!   `DSTS` IOCTLs (no PowerShell, no writes, no `DEVS`/`INIT`).
//! - [`parse_probe_json`] and [`decode_asus_fan`] are pure and unit-tested on
//!   every platform; all OS interaction lives behind `#[cfg(windows)]`.
//!
//! The public probe API is consumed by the `collector_cross` integration.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::model::{BatteryStats, FanReading, PowerStats, TemperatureReading, VoltageReading};

const MIN_TEMP_C: f64 = 1.0;
const MAX_TEMP_C: f64 = 150.0;
const MAX_FAN_RPM: f64 = 20_000.0;
const MIN_VOLTAGE_V: f64 = 0.1;
const MAX_VOLTAGE_V: f64 = 30.0;
const MAX_REMAINING_SECS: f64 = 7.0 * 24.0 * 3600.0;

/// Presence bit set by ATKACPI fan DSTS reads when a fan reading is valid.
const ASUS_FAN_PRESENT_BIT: u32 = 0x0001_0000;
/// Upper bound on a plausible fan RPM (12,000 RPM), matching G-Helper.
const ASUS_FAN_MAX_RPM: u32 = 12_000;

#[derive(Clone, Debug, Default)]
pub struct WindowsProbe {
    pub temperatures: Vec<TemperatureReading>,
    pub fans: Vec<FanReading>,
    pub voltages: Vec<VoltageReading>,
    pub power: Option<PowerStats>,
    /// `(size_bytes, model)` from `Win32_DiskDrive`; matched to disks by size.
    pub disk_models: Vec<(u64, String)>,
}

/// Pure parser for the PowerShell WMI JSON. Never panics; malformed, empty,
/// or non-object input yields [`WindowsProbe::default`].
pub fn parse_probe_json(json: &str) -> WindowsProbe {
    match parse_json_object(json) {
        Some(value) => parse_probe_value(&value),
        None => WindowsProbe::default(),
    }
}

/// Decode an ASUS ATKACPI `DSTS` fan result: requires the presence bit
/// (`0x0001_0000`), multiplies the low 16 bits by 100, and rejects sentinel
/// values and implausible speeds above 12,000 RPM.
pub fn decode_asus_fan(raw: u32) -> Option<u32> {
    if raw == 0xFFFF_FFFE || raw == 0xFFFF_FFFF {
        return None;
    }
    if raw & ASUS_FAN_PRESENT_BIT == 0 {
        return None;
    }
    let rpm = (raw & 0xFFFF) * 100;
    if rpm <= ASUS_FAN_MAX_RPM {
        Some(rpm)
    } else {
        None
    }
}

// ───────────────────────────── JSON helpers ─────────────────────────────────

fn parse_json_object(json: &str) -> Option<Value> {
    let cleaned = json.trim().trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(cleaned) {
        if value.is_object() {
            return Some(value);
        }
    }
    // Tolerate stray banner/warning lines around the JSON object.
    let start = cleaned.find('{')?;
    let end = cleaned.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&cleaned[start..=end]).ok()?;
    if value.is_object() {
        Some(value)
    } else {
        None
    }
}

/// Look up a field, ignoring case, treating JSON `null` as absent.
fn field<'a>(obj: &'a Value, key: &str) -> Option<&'a Value> {
    let map = obj.as_object()?;
    if let Some(value) = map.get(key) {
        return if value.is_null() { None } else { Some(value) };
    }
    for (k, value) in map {
        if k.eq_ignore_ascii_case(key) && !value.is_null() {
            return Some(value);
        }
    }
    None
}

/// PowerShell emits a bare object instead of a one-element array in some
/// cases; normalize both shapes to a list.
fn as_array(value: Option<&Value>) -> Vec<&Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    }
}

fn as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            t.parse::<f64>().ok().filter(|v| v.is_finite())
        }
        _ => None,
    }
}

fn as_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Some(u)
            } else if let Some(i) = n.as_i64() {
                if i >= 0 {
                    Some(i as u64)
                } else {
                    None
                }
            } else {
                let f = n.as_f64()?;
                if f.is_finite() && f >= 0.0 && f <= u64::MAX as f64 {
                    Some(f.round() as u64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(u) = t.parse::<u64>() {
                Some(u)
            } else {
                let f = t.parse::<f64>().ok()?;
                if f.is_finite() && f >= 0.0 && f <= u64::MAX as f64 {
                    Some(f.round() as u64)
                } else {
                    None
                }
            }
        }
        _ => None,
    }
}

fn as_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    as_f64(value).filter(|v| v.is_finite() && *v > 0.0)
}

fn nonneg_f64(value: Option<&Value>) -> Option<f64> {
    as_f64(value).filter(|v| v.is_finite() && *v >= 0.0)
}

fn round_to(v: f64, scale: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let r = (v * scale).round() / scale;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn round2(v: f64) -> f64 {
    round_to(v, 100.0)
}

fn round3(v: f64) -> f64 {
    round_to(v, 1000.0)
}

fn sanitize_label(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn clean_label(raw: Option<String>, fallback: &str) -> String {
    let cleaned = sanitize_label(&raw.unwrap_or_default());
    if cleaned.is_empty() {
        sanitize_label(fallback)
    } else {
        cleaned
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn clean_thermal_label(raw: Option<String>, fallback: &str) -> String {
    let raw = raw.unwrap_or_default();
    let mut s = raw.trim();
    for prefix in [
        "\\ACPI\\ThermalZone\\",
        "ACPI\\ThermalZone\\",
        "\\_TZ.",
        "_TZ.",
        "\\_TZ\\",
        "_TZ\\",
    ] {
        if let Some(rest) = strip_prefix_ci(s, prefix) {
            s = rest;
            break;
        }
    }
    let s = s.trim().trim_start_matches('\\').trim();
    if s.is_empty() {
        sanitize_label(fallback)
    } else {
        sanitize_label(s)
    }
}

/// Make labels unique (case-insensitively), appending `#2`, `#3`, ... on
/// collision. Keys inserted into `used` are lowercase.
fn unique_label(base: String, used: &mut HashSet<String>) -> String {
    let base = {
        let trimmed = base.trim();
        if trimmed.is_empty() {
            "Sensor".to_string()
        } else {
            trimmed.to_string()
        }
    };
    if used.insert(base.to_ascii_lowercase()) {
        return base;
    }
    let mut n = 2u32;
    loop {
        let candidate = format!("{base} #{n}");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

// ───────────────────────────── temperatures ─────────────────────────────────

fn valid_temp(c: f64) -> Option<f64> {
    if c.is_finite() && (MIN_TEMP_C..=MAX_TEMP_C).contains(&c) {
        Some(round2(c))
    } else {
        None
    }
}

/// Convert a Kelvin-scaled WMI value. Accepts whole Kelvin, tenths Kelvin
/// (ACPI / perf `HighPrecisionTemperature`), or hundredths Kelvin. The
/// plausible raws for these scales are disjoint, so range validation picks
/// the right one without ambiguity.
fn temp_from_kelvin_scaled(raw: f64) -> Option<f64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    for divisor in [10.0_f64, 1.0, 100.0] {
        if let Some(c) = valid_temp(raw / divisor - 273.15) {
            return Some(c);
        }
    }
    None
}

/// `Win32_TemperatureProbe.CurrentReading` is documented by Microsoft as
/// tenths of degrees Celsius, while some references treat it as tenths Kelvin.
/// Try the Kelvin interpretation first (plausibility range disambiguates), then
/// tenths Celsius.
fn temp_from_probe_reading(raw: f64) -> Option<f64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    if let Some(c) = valid_temp(raw / 10.0 - 273.15) {
        return Some(c);
    }
    valid_temp(raw / 10.0)
}

fn parse_temperatures(root: &Value, out: &mut Vec<TemperatureReading>) {
    let mut used: HashSet<String> = HashSet::new();

    // ACPI thermal zones: root\WMI MSAcpi_ThermalZoneTemperature.
    for (idx, item) in as_array(field(root, "thermal_zones")).into_iter().enumerate() {
        let Some(c) = as_f64(field(item, "CurrentTemperature")).and_then(temp_from_kelvin_scaled)
        else {
            continue;
        };
        let fallback = format!("Thermal Zone {}", idx + 1);
        let label = clean_thermal_label(as_string(field(item, "InstanceName")), &fallback);
        let label = unique_label(label, &mut used);
        out.push(TemperatureReading {
            label,
            source: "acpi".to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        });
    }

    // SMBIOS temperature probes: Win32_TemperatureProbe.
    for (idx, item) in as_array(field(root, "temp_probes")).into_iter().enumerate() {
        let Some(c) = as_f64(field(item, "CurrentReading")).and_then(temp_from_probe_reading) else {
            continue;
        };
        let fallback = format!("Temperature Probe {}", idx + 1);
        let label = clean_thermal_label(as_string(field(item, "Name")), &fallback);
        let label = unique_label(label, &mut used);
        out.push(TemperatureReading {
            label,
            source: "wmi".to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        });
    }

    // Thermal zone performance counters. Labels already provided by ACPI or
    // SMBIOS probes refer to the same zone and are skipped to avoid duplicates.
    let covered: HashSet<String> = used.iter().cloned().collect();
    for (idx, item) in as_array(field(root, "perf_thermal")).into_iter().enumerate() {
        let c = as_f64(field(item, "HighPrecisionTemperature"))
            .and_then(temp_from_kelvin_scaled)
            .or_else(|| as_f64(field(item, "Temperature")).and_then(temp_from_kelvin_scaled));
        let Some(c) = c else {
            continue;
        };
        let fallback = format!("Thermal Zone {}", idx + 1);
        let base = clean_thermal_label(as_string(field(item, "Name")), &fallback);
        if covered.contains(&base.to_ascii_lowercase()) {
            continue;
        }
        let label = unique_label(base, &mut used);
        out.push(TemperatureReading {
            label,
            source: "wmi".to_string(),
            current_c: c,
            high_c: None,
            critical_c: None,
        });
    }

    out.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.label.cmp(&b.label)));
    out.dedup_by(|a, b| a.source == b.source && a.label == b.label);
}

// ───────────────────────────── fans / voltages ──────────────────────────────

fn parse_fans(root: &Value, out: &mut Vec<FanReading>) {
    let mut used: HashSet<String> = HashSet::new();
    for (idx, item) in as_array(field(root, "fans")).into_iter().enumerate() {
        let Some(speed) = as_f64(field(item, "DesiredSpeed")) else {
            continue;
        };
        if !speed.is_finite() || speed <= 0.0 || speed > MAX_FAN_RPM {
            continue;
        }
        let fallback = format!("Fan {}", idx + 1);
        let raw_label = as_string(field(item, "Name"))
            .or_else(|| as_string(field(item, "DeviceID")))
            .unwrap_or_else(|| fallback.clone());
        let label = unique_label(clean_label(Some(raw_label), &fallback), &mut used);
        out.push(FanReading {
            label,
            source: "wmi".to_string(),
            rpm: speed.round() as u32,
        });
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
}

fn parse_voltages(root: &Value, out: &mut Vec<VoltageReading>) {
    let mut used: HashSet<String> = HashSet::new();
    for (idx, item) in as_array(field(root, "voltages")).into_iter().enumerate() {
        let Some(reading_mv) = as_f64(field(item, "CurrentReading")) else {
            continue;
        };
        let volts = reading_mv / 1000.0;
        if !volts.is_finite() || !(MIN_VOLTAGE_V..=MAX_VOLTAGE_V).contains(&volts) {
            continue;
        }
        let fallback = format!("Voltage {}", idx + 1);
        let raw_label = as_string(field(item, "Name"))
            .or_else(|| as_string(field(item, "DeviceID")))
            .unwrap_or_else(|| fallback.clone());
        let label = unique_label(clean_label(Some(raw_label), &fallback), &mut used);
        out.push(VoltageReading {
            label,
            source: "wmi".to_string(),
            volts: round3(volts),
        });
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
}

// ───────────────────────────── batteries / power ────────────────────────────

#[derive(Clone, Default)]
struct RootBatteryGroup {
    instance: String,
    designed_capacity_mwh: Option<f64>,
    device_name: Option<String>,
    full_charged_capacity_mwh: Option<f64>,
    remaining_capacity_mwh: Option<f64>,
    current_voltage_mv: Option<f64>,
    discharge_rate_mw: Option<f64>,
    charge_rate_mw: Option<f64>,
    charging: Option<bool>,
    discharging: Option<bool>,
    power_online: Option<bool>,
    cycle_count: Option<u64>,
}

fn root_group_for<'a>(
    groups: &'a mut Vec<RootBatteryGroup>,
    index: &mut HashMap<String, usize>,
    item: &Value,
    fallback_idx: usize,
) -> &'a mut RootBatteryGroup {
    let instance = as_string(field(item, "InstanceName")).unwrap_or_default();
    let key = if instance.is_empty() {
        format!("@idx:{fallback_idx}")
    } else {
        format!("name:{}", instance.to_ascii_lowercase())
    };
    let gi = match index.get(&key) {
        Some(&i) => i,
        None => {
            let i = groups.len();
            groups.push(RootBatteryGroup {
                instance,
                ..RootBatteryGroup::default()
            });
            index.insert(key, i);
            i
        }
    };
    &mut groups[gi]
}

fn collect_root_battery_groups(root: &Value) -> Vec<RootBatteryGroup> {
    let mut groups: Vec<RootBatteryGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for (idx, item) in as_array(field(root, "battery_static")).into_iter().enumerate() {
        let group = root_group_for(&mut groups, &mut index, item, idx);
        if let Some(v) = positive_f64(field(item, "DesignedCapacity")) {
            group.designed_capacity_mwh = Some(v);
        }
        if let Some(v) = as_string(field(item, "DeviceName")) {
            group.device_name = Some(v);
        }
    }
    for (idx, item) in as_array(field(root, "battery_full")).into_iter().enumerate() {
        let group = root_group_for(&mut groups, &mut index, item, idx);
        if let Some(v) = positive_f64(field(item, "FullChargedCapacity")) {
            group.full_charged_capacity_mwh = Some(v);
        }
    }
    for (idx, item) in as_array(field(root, "battery_status")).into_iter().enumerate() {
        let group = root_group_for(&mut groups, &mut index, item, idx);
        if let Some(v) = nonneg_f64(field(item, "RemainingCapacity")) {
            group.remaining_capacity_mwh = Some(v);
        }
        if let Some(v) = positive_f64(field(item, "CurrentVoltage")) {
            group.current_voltage_mv = Some(v);
        }
        if let Some(v) = positive_f64(field(item, "DischargeRate")) {
            group.discharge_rate_mw = Some(v);
        }
        if let Some(v) = positive_f64(field(item, "ChargeRate")) {
            group.charge_rate_mw = Some(v);
        }
        if let Some(v) = as_bool(field(item, "Charging")) {
            group.charging = Some(v);
        }
        if let Some(v) = as_bool(field(item, "Discharging")) {
            group.discharging = Some(v);
        }
        if let Some(v) = as_bool(field(item, "PowerOnline")) {
            group.power_online = Some(v);
        }
    }
    for (idx, item) in as_array(field(root, "battery_cycle")).into_iter().enumerate() {
        let group = root_group_for(&mut groups, &mut index, item, idx);
        if let Some(v) = as_u64(field(item, "CycleCount")) {
            group.cycle_count = Some(v);
        }
    }
    groups
}

fn compute_ac_online(wb_items: &[&Value], groups: &[RootBatteryGroup]) -> Option<bool> {
    // Direct root\WMI PowerOnline is authoritative when present.
    let mut saw_power_online = false;
    let mut any_online = false;
    for group in groups {
        if let Some(online) = group.power_online {
            saw_power_online = true;
            if online {
                any_online = true;
            }
        }
    }
    if saw_power_online {
        return Some(any_online);
    }

    // Fall back to charging/discharging signals and Win32_Battery status codes.
    let mut ac_true = false;
    let mut ac_false = false;
    for group in groups {
        if group.charging == Some(true) || group.charge_rate_mw.is_some() {
            ac_true = true;
        }
        if group.discharging == Some(true) || group.discharge_rate_mw.is_some() {
            ac_false = true;
        }
    }
    for wb in wb_items {
        match as_u64(field(wb, "BatteryStatus")) {
            // 2 = AC connected, 3 = fully charged, 6..=9 = charging variants.
            Some(2) | Some(3) | Some(6..=9) => ac_true = true,
            // 1 = discharging, 4 = low, 5 = critical.
            Some(1) | Some(4) | Some(5) => ac_false = true,
            _ => {}
        }
    }
    if ac_true {
        Some(true)
    } else if ac_false {
        Some(false)
    } else {
        None
    }
}

fn match_group_for_wb(
    wb: Option<&Value>,
    groups: &[RootBatteryGroup],
    index: usize,
) -> Option<usize> {
    if let Some(wb) = wb {
        let mut keys: Vec<String> = Vec::new();
        if let Some(v) = as_string(field(wb, "DeviceID")) {
            keys.push(v.to_ascii_lowercase());
        }
        if let Some(v) = as_string(field(wb, "Name")) {
            keys.push(v.to_ascii_lowercase());
        }
        for (gi, group) in groups.iter().enumerate() {
            let instance = group.instance.to_ascii_lowercase();
            if instance.is_empty() {
                continue;
            }
            for key in &keys {
                if !key.is_empty()
                    && (instance == *key || (key.len() >= 3 && instance.contains(key.as_str())))
                {
                    return Some(gi);
                }
            }
        }
    }
    if index < groups.len() {
        return Some(index);
    }
    // Fallback to index 0 when only one/unindexed root\WMI group exists.
    if !groups.is_empty() {
        return Some(0);
    }
    None
}

fn sanitize_duration_secs(secs: Option<f64>) -> Option<u64> {
    let secs = secs?;
    if secs.is_finite() && secs >= 1.0 && secs <= MAX_REMAINING_SECS {
        Some(secs.round() as u64)
    } else {
        None
    }
}

fn parse_power(root: &Value) -> Option<PowerStats> {
    let wb_items = as_array(field(root, "battery"));
    let groups = collect_root_battery_groups(root);
    let count = wb_items.len().max(groups.len());
    let ac_online = compute_ac_online(&wb_items, &groups);

    let mut batteries: Vec<BatteryStats> = Vec::new();
    for i in 0..count {
        let wb = wb_items.get(i).copied();
        let group = match_group_for_wb(wb, &groups, i).map(|gi| &groups[gi]);

        let code = wb.and_then(|w| as_u64(field(w, "BatteryStatus")));
        let remaining = group.and_then(|g| g.remaining_capacity_mwh);
        let full = group.and_then(|g| g.full_charged_capacity_mwh);
        let design = group.and_then(|g| g.designed_capacity_mwh);
        let current_mv = group
            .and_then(|g| g.current_voltage_mv)
            .filter(|v| (100.0..=60_000.0).contains(v));
        let design_mv = wb
            .and_then(|w| positive_f64(field(w, "DesignVoltage")))
            .filter(|v| (100.0..=60_000.0).contains(v));
        let charge_rate = group.and_then(|g| g.charge_rate_mw);
        let discharge_rate = group.and_then(|g| g.discharge_rate_mw);

        let estimated_pct = wb
            .and_then(|w| as_f64(field(w, "EstimatedChargeRemaining")))
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(round2);
        let capacity_pct = match (remaining, full) {
            (Some(rem), Some(full)) if full > 0.0 => {
                Some(round2((rem / full * 100.0).clamp(0.0, 100.0)))
            }
            _ => estimated_pct,
        };

        let charging_signal = group.and_then(|g| g.charging) == Some(true)
            || charge_rate.is_some()
            || matches!(code, Some(6..=9));
        let discharging_signal = group.and_then(|g| g.discharging) == Some(true)
            || discharge_rate.is_some()
            || matches!(code, Some(1));

        let status = if charging_signal {
            "Charging"
        } else if discharging_signal {
            "Discharging"
        } else if code == Some(3)
            || (capacity_pct.map_or(false, |p| p >= 100.0) && ac_online == Some(true))
        {
            "Full"
        } else if ac_online == Some(true) {
            "Not charging"
        } else {
            "Unknown"
        };

        let power_w = match status {
            "Charging" => charge_rate.map(|mw| round3(mw / 1000.0)),
            "Discharging" => discharge_rate.map(|mw| round3(mw / 1000.0)),
            _ => None,
        };

        let energy_now_wh = remaining.map(|mwh| round3(mwh / 1000.0));
        let energy_full_wh = full.map(|mwh| round3(mwh / 1000.0));
        let energy_full_design_wh = design.map(|mwh| round3(mwh / 1000.0));
        let voltage_v = current_mv.or(design_mv).map(|mv| round3(mv / 1000.0));
        let health_pct = match (full, design) {
            (Some(f), Some(d)) if f > 0.0 && d > 0.0 => Some(round2(f / d * 100.0)),
            _ => None,
        };

        let time_remaining_secs = if status == "Discharging" {
            let from_rate = match (remaining, discharge_rate) {
                (Some(rem), Some(rate)) if rem > 0.0 && rate > 0.0 => {
                    Some(rem / rate * 3600.0)
                }
                _ => None,
            };
            sanitize_duration_secs(from_rate).or_else(|| {
                wb.and_then(|w| as_u64(field(w, "EstimatedRunTime")))
                    .filter(|mins| (1..=7 * 24 * 60).contains(mins))
                    .map(|mins| mins * 60)
            })
        } else if status == "Charging" {
            match (remaining, full, charge_rate) {
                (Some(rem), Some(full), Some(rate)) if full > rem && rate > 0.0 => {
                    sanitize_duration_secs(Some((full - rem) / rate * 3600.0))
                }
                _ => None,
            }
        } else {
            None
        };

        let name = group
            .and_then(|g| g.device_name.clone())
            .or_else(|| wb.and_then(|w| as_string(field(w, "Name"))))
            .or_else(|| wb.and_then(|w| as_string(field(w, "DeviceID"))))
            .unwrap_or_else(|| "BAT0".to_string());

        batteries.push(BatteryStats {
            name,
            status: status.to_string(),
            capacity_pct,
            energy_now_wh,
            energy_full_wh,
            energy_full_design_wh,
            power_w,
            voltage_v,
            cycle_count: group.and_then(|g| g.cycle_count),
            health_pct,
            time_remaining_secs,
        });
    }

    let battery_present = !batteries.is_empty();
    let mut power = PowerStats {
        ac_online,
        battery_present,
        ..PowerStats::default()
    };

    if battery_present {
        let all_energy = batteries
            .iter()
            .all(|b| b.energy_now_wh.is_some() && b.energy_full_wh.is_some());
        let now_sum: f64 = batteries.iter().filter_map(|b| b.energy_now_wh).sum();
        let full_sum: f64 = batteries.iter().filter_map(|b| b.energy_full_wh).sum();
        power.battery_pct = if all_energy && full_sum > 0.0 {
            Some(round2((now_sum / full_sum * 100.0).clamp(0.0, 100.0)))
        } else {
            let values: Vec<f64> = batteries
                .iter()
                .filter_map(|b| b.capacity_pct)
                .collect();
            if values.is_empty() {
                None
            } else {
                Some(round2(values.iter().sum::<f64>() / values.len() as f64))
            }
        };
        power.battery_status = batteries.first().map(|b| b.status.clone());

        let discharge_sum: f64 = batteries
            .iter()
            .filter(|b| b.status == "Discharging")
            .filter_map(|b| b.power_w)
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if discharge_sum > 0.0 {
            power.power_draw_w = Some(round2(discharge_sum));
            power.power_source = Some("battery".to_string());
        }
    }

    power.batteries = batteries;
    if power.batteries.is_empty() && power.ac_online.is_none() {
        None
    } else {
        Some(power)
    }
}

// ───────────────────────────── disks ────────────────────────────────────────

fn parse_disks(root: &Value, out: &mut Vec<(u64, String)>) {
    for item in as_array(field(root, "disks")) {
        let Some(size) = as_u64(field(item, "Size")).filter(|s| *s > 0) else {
            continue;
        };
        let Some(model) = as_string(field(item, "Model")) else {
            continue;
        };
        out.push((size, model));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    out.dedup();
}

// ───────────────────────────── top-level parse ──────────────────────────────

fn parse_probe_value(root: &Value) -> WindowsProbe {
    let mut probe = WindowsProbe::default();
    parse_temperatures(root, &mut probe.temperatures);
    parse_fans(root, &mut probe.fans);
    parse_voltages(root, &mut probe.voltages);
    probe.power = parse_power(root);
    parse_disks(root, &mut probe.disk_models);
    probe
}

// ───────────────────────────── Windows runner ───────────────────────────────

#[cfg(windows)]
use std::sync::{Arc, Mutex};

#[cfg(windows)]
const WMI_SCRIPT: &str = r#"
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[System.Text.Encoding]::UTF8; $ProgressPreference='SilentlyContinue'; $ErrorActionPreference='SilentlyContinue';
function Q([string]$ns,[string]$cls,[string[]]$props){ try { if ($ns) { $items = Get-CimInstance -Namespace $ns -ClassName $cls -ErrorAction Stop } else { $items = Get-CimInstance -ClassName $cls -ErrorAction Stop }; if ($null -eq $items) { return @() }; return @($items | Select-Object -Property $props) } catch { return @() } };
$thermal_zones = @(Q 'root/WMI' 'MSAcpi_ThermalZoneTemperature' @('InstanceName','CurrentTemperature'));
$temp_probes = @(Q '' 'Win32_TemperatureProbe' @('Name','CurrentReading'));
$perf_thermal = @(Q '' 'Win32_PerfFormattedData_Counters_ThermalZoneInformation' @('Name','Temperature','HighPrecisionTemperature'));
$fans = @(Q '' 'Win32_Fan' @('Name','DeviceID','DesiredSpeed'));
$voltages = @(Q '' 'Win32_VoltageProbe' @('Name','CurrentReading'));
$battery = @(Q '' 'Win32_Battery' @('Name','DeviceID','EstimatedChargeRemaining','BatteryStatus','DesignVoltage','EstimatedRunTime'));
$battery_static = @(Q 'root/WMI' 'BatteryStaticData' @('InstanceName','DesignedCapacity','DeviceName'));
$battery_full = @(Q 'root/WMI' 'BatteryFullChargedCapacity' @('InstanceName','FullChargedCapacity'));
$battery_status = @(Q 'root/WMI' 'BatteryStatus' @('InstanceName','RemainingCapacity','CurrentVoltage','DischargeRate','ChargeRate','Charging','Discharging','PowerOnline'));
$battery_cycle = @(Q 'root/WMI' 'BatteryCycleCount' @('InstanceName','CycleCount'));
$disks = @(Q '' 'Win32_DiskDrive' @('Size','Model'));
[ordered]@{ thermal_zones=$thermal_zones; temp_probes=$temp_probes; perf_thermal=$perf_thermal; fans=$fans; voltages=$voltages; battery=$battery; battery_static=$battery_static; battery_full=$battery_full; battery_status=$battery_status; battery_cycle=$battery_cycle; disks=$disks } | ConvertTo-Json -Depth 6 -Compress
"#;

#[cfg(windows)]
pub struct WindowsProbeRunner {
    cache: Arc<Mutex<WindowsProbe>>,
}

#[cfg(windows)]
impl WindowsProbeRunner {
    /// Start the background probe thread. Returns `None` if the thread cannot
    /// be spawned. The first cycle begins immediately.
    pub fn start() -> Option<Self> {
        let cache = Arc::new(Mutex::new(WindowsProbe::default()));
        let thread_cache = Arc::clone(&cache);
        std::thread::Builder::new()
            .name("win-sensors".to_string())
            .spawn(move || sensor_loop(thread_cache))
            .ok()?;
        Some(Self { cache })
    }

    /// Cheap, non-blocking snapshot of the cached probe.
    pub fn latest(&self) -> WindowsProbe {
        lock_cache(&self.cache).clone()
    }
}

#[cfg(not(windows))]
pub struct WindowsProbeRunner;

#[cfg(not(windows))]
impl WindowsProbeRunner {
    pub fn start() -> Option<Self> {
        None
    }

    pub fn latest(&self) -> WindowsProbe {
        WindowsProbe::default()
    }
}

#[cfg(windows)]
fn lock_cache(cache: &Mutex<WindowsProbe>) -> std::sync::MutexGuard<'_, WindowsProbe> {
    match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(windows)]
fn parse_probe_object(json: &str) -> Option<WindowsProbe> {
    parse_json_object(json).map(|value| parse_probe_value(&value))
}

#[cfg(windows)]
fn sensor_loop(cache: Arc<Mutex<WindowsProbe>>) {
    use std::time::{Duration, Instant};

    const PROBE_INTERVAL: Duration = Duration::from_secs(5);

    loop {
        let cycle_start = Instant::now();

        // (a) Fast read-only ASUS ATKACPI fan probe.
        let fresh_asus = collect_asus_fans();
        let asus_fans: Vec<FanReading> = {
            let mut guard = lock_cache(&cache);
            if fresh_asus.is_empty() {
                guard
                    .fans
                    .iter()
                    .filter(|f| f.source == "asus-acpi")
                    .cloned()
                    .collect()
            } else {
                guard.fans.retain(|f| f.source != "asus-acpi");
                let mut combined = fresh_asus.clone();
                combined.append(&mut guard.fans);
                guard.fans = combined;
                fresh_asus
            }
        };

        // (b) One hidden PowerShell WMI query. On failure, keep prior WMI data.
        if let Some(json) = run_wmi_query() {
            if let Some(mut probe) = parse_probe_object(&json) {
                let mut combined = asus_fans;
                for fan in probe.fans {
                    if !combined
                        .iter()
                        .any(|f| f.source == fan.source && f.label == fan.label)
                    {
                        combined.push(fan);
                    }
                }
                probe.fans = combined;
                *lock_cache(&cache) = probe;
            }
        }

        let elapsed = cycle_start.elapsed();
        if elapsed < PROBE_INTERVAL {
            std::thread::sleep(PROBE_INTERVAL - elapsed);
        }
    }
}

#[cfg(windows)]
fn run_wmi_query() -> Option<String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const WMI_TIMEOUT: Duration = Duration::from_secs(8);

    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            WMI_SCRIPT,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;

    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    // Drain both pipes on dedicated threads so the child can never block on a
    // full pipe while we wait on the process handle.
    let stdout_reader = std::thread::spawn(move || {
        let mut pipe = stdout;
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut pipe = stderr;
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + WMI_TIMEOUT;
    let mut status: Option<ExitStatus> = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(done)) => {
                status = Some(done);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let _stderr_bytes = stderr_reader.join().unwrap_or_default();
    if timed_out {
        return None;
    }
    let status = status?;
    if !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&stdout_bytes).into_owned())
}

// ───────────────────────────── ASUS ATKACPI ─────────────────────────────────

#[cfg(windows)]
mod asus {
    use std::ffi::c_void;

    use crate::model::FanReading;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;

    // Read-only ATKACPI DSTS ("status") IOCTL and request layout.
    const ASUS_ATKACPI_IOCTL: u32 = 0x0022_240C;
    const ASUS_METHOD_DSTS: u32 = 0x5354_5344; // "DSTS" little-endian
    const ASUS_DSTS_ARGS_LEN: u32 = 8;
    const ASUS_DSTS_ARG0: u32 = 0;

    const ASUS_FAN_IDS: [(u32, &str); 3] = [
        (0x0011_0013, "CPU Fan"),
        (0x0011_0014, "GPU Fan"),
        (0x0011_0031, "Mid Fan"),
    ];

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    fn invalid_handle_value() -> *mut c_void {
        (-1isize) as *mut c_void
    }

    struct Handle(*mut c_void);

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != invalid_handle_value() {
                // SAFETY: handle was returned by CreateFileW and is non-invalid;
                // closed exactly once when the guard is dropped.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// Perform a read-only DSTS DeviceIoControl for `device_id`.
    fn device_get(handle: *mut c_void, device_id: u32) -> Option<u32> {
        // 16-byte little-endian request:
        // [0..4) method "DSTS", [4..8) args_len = 8, [8..12) device id, [12..16) arg0.
        let mut input = [0u8; 16];
        input[0..4].copy_from_slice(&ASUS_METHOD_DSTS.to_le_bytes());
        input[4..8].copy_from_slice(&ASUS_DSTS_ARGS_LEN.to_le_bytes());
        input[8..12].copy_from_slice(&device_id.to_le_bytes());
        input[12..16].copy_from_slice(&ASUS_DSTS_ARG0.to_le_bytes());
        let mut output = [0u8; 32];
        let mut bytes_returned: u32 = 0;
        // SAFETY: `handle` is a valid open ATKACPI device handle owned by the
        // caller; input/output buffers are valid and correctly sized for this
        // synchronous, read-only IOCTL; no overlapped pointer is supplied.
        let ok = unsafe {
            DeviceIoControl(
                handle,
                ASUS_ATKACPI_IOCTL,
                input.as_mut_ptr() as *mut c_void,
                input.len() as u32,
                output.as_mut_ptr() as *mut c_void,
                output.len() as u32,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        Some(u32::from_le_bytes([
            output[0], output[1], output[2], output[3],
        ]))
    }

    pub fn collect_fans() -> Vec<FanReading> {
        let path: Vec<u16> = "\\\\.\\ATKACPI"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `path` is a NUL-terminated UTF-16 string that outlives the
        // call; optional pointers are null; we only open an existing device
        // for read/write-shared synchronous access (no file creation).
        let raw_handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if raw_handle.is_null() || raw_handle == invalid_handle_value() {
            return Vec::new();
        }
        let handle = Handle(raw_handle);
        let mut fans = Vec::new();
        for (device_id, label) in ASUS_FAN_IDS {
            if let Some(raw) = device_get(handle.0, device_id) {
                if let Some(rpm) = super::decode_asus_fan(raw) {
                    fans.push(FanReading {
                        label: label.to_string(),
                        source: "asus-acpi".to_string(),
                        rpm,
                    });
                }
            }
        }
        fans
    }
}

#[cfg(windows)]
fn collect_asus_fans() -> Vec<FanReading> {
    asus::collect_fans()
}

// ───────────────────────────── tests ────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: Option<f64>, expected: f64, eps: f64) {
        let actual = actual.unwrap_or_else(|| panic!("expected Some({expected}), got None"));
        assert!(
            (actual - expected).abs() <= eps,
            "expected {expected} ± {eps}, got {actual}"
        );
    }

    fn temp<'a>(probe: &'a WindowsProbe, label: &str) -> &'a TemperatureReading {
        probe
            .temperatures
            .iter()
            .find(|t| t.label == label)
            .unwrap_or_else(|| panic!("missing temperature {label} in {:?}", probe.temperatures))
    }

    #[test]
    fn parses_thermal_zones_probes_and_perf_with_dedupe() {
        let json = r#"{
            "thermal_zones": [
                {"InstanceName": "ACPI\\ThermalZone\\TZ00", "CurrentTemperature": 3000},
                {"InstanceName": "ACPI\\ThermalZone\\TZ01", "CurrentTemperature": 0},
                {"InstanceName": "ACPI\\ThermalZone\\TZ02", "CurrentTemperature": 99999},
                {"InstanceName": "ACPI\\ThermalZone\\TZ05", "CurrentTemperature": null}
            ],
            "temp_probes": [
                {"Name": "CPU Probe", "CurrentReading": 450}
            ],
            "perf_thermal": [
                {"Name": "\\_TZ.TZ00", "Temperature": 301, "HighPrecisionTemperature": 30120},
                {"Name": "\\_TZ.TZ03", "Temperature": 305, "HighPrecisionTemperature": 0},
                {"Name": "\\_TZ.TZ04", "Temperature": 0, "HighPrecisionTemperature": 30100}
            ]
        }"#;
        let p = parse_probe_json(json);
        assert_eq!(p.temperatures.len(), 4, "{:?}", p.temperatures);

        let tz00 = temp(&p, "TZ00");
        assert_eq!(tz00.source, "acpi");
        assert_close(Some(tz00.current_c), 26.85, 0.001);

        let probe = temp(&p, "CPU Probe");
        assert_eq!(probe.source, "wmi");
        assert_close(Some(probe.current_c), 45.0, 0.001);

        let tz03 = temp(&p, "TZ03");
        assert_eq!(tz03.source, "wmi");
        assert_close(Some(tz03.current_c), 31.85, 0.001);

        let tz04 = temp(&p, "TZ04");
        assert_eq!(tz04.source, "wmi");
        assert_close(Some(tz04.current_c), 27.85, 0.001);

        // TZ00 came from both ACPI and perf counters; only the ACPI entry stays.
        assert_eq!(p.temperatures.iter().filter(|t| t.label == "TZ00").count(), 1);
        // Sorted by source then label.
        let keys: Vec<(String, String)> = p
            .temperatures
            .iter()
            .map(|t| (t.source.clone(), t.label.clone()))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn parses_perf_thermal_kelvin_scales() {
        let json = r#"{
            "perf_thermal": [
                {"Name": "\\_TZ.TZA", "Temperature": 300},
                {"Name": "\\_TZ.TZB", "HighPrecisionTemperature": 30000},
                {"Name": "\\_TZ.TZC", "HighPrecisionTemperature": 3000},
                {"Name": "\\_TZ.TZD", "Temperature": 0}
            ]
        }"#;
        let p = parse_probe_json(json);
        assert_eq!(p.temperatures.len(), 3, "{:?}", p.temperatures);
        for label in ["TZA", "TZB", "TZC"] {
            let t = temp(&p, label);
            assert_eq!(t.source, "wmi");
            assert_close(Some(t.current_c), 26.85, 0.001);
        }
        assert!(p.temperatures.iter().all(|t| t.label != "TZD"));
    }

    #[test]
    fn duplicate_and_invalid_temperatures_are_filtered_or_suffixed() {
        let json = r#"{
            "thermal_zones": [
                {"InstanceName": "ACPI\\ThermalZone\\TZ00", "CurrentTemperature": 3000},
                {"InstanceName": "ACPI\\ThermalZone\\TZ00", "CurrentTemperature": 3100},
                {"InstanceName": "ACPI\\ThermalZone\\Hot", "CurrentTemperature": 9999}
            ],
            "temp_probes": [
                {"Name": "Probe", "CurrentReading": null},
                {"Name": "Probe", "CurrentReading": "garbage"},
                {"Name": "Probe", "CurrentReading": 3000}
            ],
            "perf_thermal": [
                {"Name": "\\_TZ.TZ09", "HighPrecisionTemperature": 100},
                {"Name": "\\_TZ.TZ10", "HighPrecisionTemperature": 50000},
                {"Name": "\\_TZ.TZ00", "HighPrecisionTemperature": 3100}
            ]
        }"#;
        let p = parse_probe_json(json);
        let labels: Vec<&str> = p.temperatures.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["TZ00", "TZ00 #2", "Probe"], "{:?}", p.temperatures);
        assert_eq!(p.temperatures[0].source, "acpi");
        assert_close(Some(p.temperatures[0].current_c), 26.85, 0.001);
        assert_close(Some(p.temperatures[1].current_c), 36.85, 0.001);
        assert_eq!(p.temperatures[2].source, "wmi");
        assert_close(Some(p.temperatures[2].current_c), 26.85, 0.001);
    }

    #[test]
    fn parses_fans_and_voltages_with_validation_and_unique_labels() {
        let json = r#"{
            "fans": [
                {"Name": "CPU Fan", "DeviceID": "Fan0", "DesiredSpeed": 2400},
                {"Name": "Zero Fan", "DesiredSpeed": 0},
                {"Name": "Too Fast", "DesiredSpeed": 25000},
                {"Name": "String Fan", "DesiredSpeed": "1800"},
                {"Name": "CPU Fan", "DesiredSpeed": 2500},
                {"DeviceID": "FanX", "DesiredSpeed": 900},
                {"Name": "Bad", "DesiredSpeed": "not-a-number"}
            ],
            "voltages": [
                {"Name": "Vcore", "CurrentReading": 1200},
                {"Name": "12V", "CurrentReading": "12192"},
                {"Name": "TooHigh", "CurrentReading": 50000},
                {"Name": "TooLow", "CurrentReading": 50},
                {"Name": "Bad", "CurrentReading": "abc"}
            ]
        }"#;
        let p = parse_probe_json(json);
        let fans: Vec<(&str, u32)> = p.fans.iter().map(|f| (f.label.as_str(), f.rpm)).collect();
        assert_eq!(
            fans,
            vec![
                ("CPU Fan", 2400),
                ("CPU Fan #2", 2500),
                ("FanX", 900),
                ("String Fan", 1800),
            ]
        );
        assert!(p.fans.iter().all(|f| f.source == "wmi"));

        let volts: Vec<(&str, f64)> = p.voltages.iter().map(|v| (v.label.as_str(), v.volts)).collect();
        assert_eq!(volts.len(), 2, "{:?}", p.voltages);
        assert_eq!(volts[0].0, "12V");
        assert!((volts[0].1 - 12.192).abs() < 0.001);
        assert_eq!(volts[1].0, "Vcore");
        assert!((volts[1].1 - 1.2).abs() < 0.001);
        assert!(p.voltages.iter().all(|v| v.source == "wmi"));
    }

    #[test]
    fn parses_battery_discharge_with_wmi_details() {
        let json = r#"{
            "battery": [{
                "Name": "Battery 0",
                "DeviceID": "Battery 0",
                "EstimatedChargeRemaining": 73,
                "BatteryStatus": 1,
                "DesignVoltage": 15000,
                "EstimatedRunTime": 180
            }],
            "battery_static": [{
                "InstanceName": "ACPI\\PNP0C0A\\1_0",
                "DesignedCapacity": 60000,
                "DeviceName": "ASUSTeK Battery"
            }],
            "battery_full": [{
                "InstanceName": "ACPI\\PNP0C0A\\1_0",
                "FullChargedCapacity": 52000
            }],
            "battery_status": [{
                "InstanceName": "ACPI\\PNP0C0A\\1_0",
                "RemainingCapacity": 38000,
                "CurrentVoltage": 15400,
                "DischargeRate": 12000,
                "ChargeRate": 0,
                "Charging": false,
                "Discharging": true,
                "PowerOnline": false
            }],
            "battery_cycle": [{
                "InstanceName": "ACPI\\PNP0C0A\\1_0",
                "CycleCount": 123
            }]
        }"#;
        let p = parse_probe_json(json);
        let power = p.power.expect("power stats");
        assert_eq!(power.ac_online, Some(false));
        assert!(power.battery_present);
        assert_eq!(power.battery_status.as_deref(), Some("Discharging"));
        assert_close(power.battery_pct, 73.08, 0.001);
        assert_close(power.power_draw_w, 12.0, 0.001);
        assert_eq!(power.power_source.as_deref(), Some("battery"));
        assert!(power.sensors.is_empty());
        assert_eq!(power.batteries.len(), 1);

        let b = &power.batteries[0];
        assert_eq!(b.name, "ASUSTeK Battery");
        assert_eq!(b.status, "Discharging");
        assert_close(b.capacity_pct, 73.08, 0.001);
        assert_close(b.energy_now_wh, 38.0, 0.001);
        assert_close(b.energy_full_wh, 52.0, 0.001);
        assert_close(b.energy_full_design_wh, 60.0, 0.001);
        assert_close(b.power_w, 12.0, 0.001);
        assert_close(b.voltage_v, 15.4, 0.001);
        assert_eq!(b.cycle_count, Some(123));
        assert_close(b.health_pct, 86.67, 0.001);
        assert_eq!(b.time_remaining_secs, Some(11400));
    }

    #[test]
    fn parses_battery_charging_single_objects_and_strings() {
        let json = r#"{
            "battery": {
                "Name": "Battery 0",
                "EstimatedChargeRemaining": "60",
                "BatteryStatus": "6",
                "DesignVoltage": "15400",
                "EstimatedRunTime": 71582788
            },
            "battery_static": {
                "InstanceName": "Battery 0",
                "DesignedCapacity": "50000",
                "DeviceName": "Charging Bat"
            },
            "battery_full": {
                "InstanceName": "Battery 0",
                "FullChargedCapacity": 50000
            },
            "battery_status": {
                "InstanceName": "Battery 0",
                "RemainingCapacity": 30000,
                "ChargeRate": 45000,
                "DischargeRate": 0,
                "Charging": true,
                "Discharging": false,
                "PowerOnline": "true"
            },
            "battery_cycle": {
                "InstanceName": "Battery 0",
                "CycleCount": 42
            }
        }"#;
        let p = parse_probe_json(json);
        let power = p.power.expect("power stats");
        assert_eq!(power.ac_online, Some(true));
        assert!(power.battery_present);
        assert_eq!(power.battery_status.as_deref(), Some("Charging"));
        assert_close(power.battery_pct, 60.0, 0.001);
        assert_eq!(power.power_draw_w, None);
        assert_eq!(power.power_source, None);

        let b = &power.batteries[0];
        assert_eq!(b.name, "Charging Bat");
        assert_eq!(b.status, "Charging");
        assert_close(b.power_w, 45.0, 0.001);
        assert_close(b.voltage_v, 15.4, 0.001);
        assert_eq!(b.cycle_count, Some(42));
        assert_close(b.health_pct, 100.0, 0.001);
        assert_eq!(b.time_remaining_secs, Some(1600));
    }

    #[test]
    fn battery_status_variants_full_not_charging_and_unknown() {
        let json = r#"{
            "battery": [
                {"Name": "B1", "EstimatedChargeRemaining": 100, "BatteryStatus": 3, "DesignVoltage": 12000},
                {"Name": "B2", "EstimatedChargeRemaining": 80, "BatteryStatus": 2, "DesignVoltage": 12000}
            ],
            "battery_status": [
                {"InstanceName": "B1", "PowerOnline": true},
                {"InstanceName": "B2", "PowerOnline": true}
            ]
        }"#;
        let p = parse_probe_json(json);
        let power = p.power.expect("power stats");
        assert_eq!(power.ac_online, Some(true));
        assert_eq!(power.battery_status.as_deref(), Some("Full"));
        assert_close(power.battery_pct, 90.0, 0.001);
        assert_eq!(power.batteries.len(), 2);
        assert_eq!(power.batteries[0].name, "B1");
        assert_eq!(power.batteries[0].status, "Full");
        assert_close(power.batteries[0].voltage_v, 12.0, 0.001);
        assert_eq!(power.batteries[1].name, "B2");
        assert_eq!(power.batteries[1].status, "Not charging");

        let unknown_json = r#"{
            "battery": [{"Name": "Bat", "EstimatedChargeRemaining": 50, "BatteryStatus": 10}],
            "battery_status": {"InstanceName": "Other", "RemainingCapacity": 1000}
        }"#;
        let p = parse_probe_json(unknown_json);
        let power = p.power.expect("power stats");
        assert_eq!(power.ac_online, None);
        assert_eq!(power.battery_status.as_deref(), Some("Unknown"));
        assert_eq!(power.power_draw_w, None);
        assert_close(power.batteries[0].capacity_pct, 50.0, 0.001);
    }

    #[test]
    fn battery_estimated_runtime_fallback_and_name_fallback() {
        let json = r#"{
            "battery": [{
                "Name": "",
                "EstimatedChargeRemaining": 70,
                "BatteryStatus": 1,
                "EstimatedRunTime": 90
            }]
        }"#;
        let p = parse_probe_json(json);
        let power = p.power.expect("power stats");
        assert_eq!(power.ac_online, Some(false));
        assert_eq!(power.battery_status.as_deref(), Some("Discharging"));
        let b = &power.batteries[0];
        assert_eq!(b.name, "BAT0");
        assert_eq!(b.status, "Discharging");
        assert_eq!(b.power_w, None);
        assert_eq!(b.time_remaining_secs, Some(5400));
        assert_eq!(power.power_draw_w, None);
    }

    #[test]
    fn aggregates_multiple_batteries_energy_weighted_and_power_sum() {
        let json = r#"{
            "battery": [
                {"Name": "B1", "DeviceID": "B1", "BatteryStatus": 1},
                {"Name": "B2", "DeviceID": "B2", "BatteryStatus": 1}
            ],
            "battery_static": [
                {"InstanceName": "B1", "DesignedCapacity": 60000},
                {"InstanceName": "B2", "DesignedCapacity": 40000}
            ],
            "battery_full": [
                {"InstanceName": "B1", "FullChargedCapacity": 50000},
                {"InstanceName": "B2", "FullChargedCapacity": 40000}
            ],
            "battery_status": [
                {"InstanceName": "B1", "RemainingCapacity": 25000, "DischargeRate": 10000, "Discharging": true, "PowerOnline": false},
                {"InstanceName": "B2", "RemainingCapacity": 30000, "DischargeRate": 5000, "Discharging": true, "PowerOnline": false}
            ],
            "battery_cycle": [
                {"InstanceName": "B1", "CycleCount": 10},
                {"InstanceName": "B2", "CycleCount": 20}
            ]
        }"#;
        let p = parse_probe_json(json);
        let power = p.power.expect("power stats");
        assert_eq!(power.batteries.len(), 2);
        assert_eq!(power.batteries[0].name, "B1");
        assert_eq!(power.batteries[1].name, "B2");
        // Energy-weighted: (25 + 30) / (50 + 40) * 100 = 61.11 (mean would be 62.5).
        assert_close(power.battery_pct, 61.11, 0.001);
        assert_close(power.power_draw_w, 15.0, 0.001);
        assert_eq!(power.power_source.as_deref(), Some("battery"));
        assert_eq!(power.batteries[0].cycle_count, Some(10));
        assert_eq!(power.batteries[1].cycle_count, Some(20));
        assert_eq!(power.batteries[0].time_remaining_secs, Some(9000));
        assert_eq!(power.batteries[1].time_remaining_secs, Some(21600));
    }

    #[test]
    fn desktop_without_battery_yields_no_power_stats() {
        let empty = parse_probe_json(
            r#"{"thermal_zones":[],"temp_probes":[],"perf_thermal":[],"fans":[],"voltages":[],"battery":[],"battery_static":[],"battery_full":[],"battery_status":[],"battery_cycle":[],"disks":[]}"#,
        );
        assert!(empty.power.is_none());
        assert!(empty.temperatures.is_empty());
        assert!(empty.fans.is_empty());
        assert!(empty.voltages.is_empty());
        assert!(empty.disk_models.is_empty());

        assert!(parse_probe_json(r#"{"battery": null, "battery_status": null}"#).power.is_none());
        assert!(parse_probe_json("{}").power.is_none());
    }

    #[test]
    fn parses_disks_filters_and_sorts() {
        let json = r#"{
            "disks": [
                {"Size": 1000000000000, "Model": " Disk B "},
                {"Size": 0, "Model": "Zero"},
                {"Size": "not-a-number", "Model": "Bad"},
                {"Size": 500000000000, "Model": "Disk A"},
                {"Size": 500000000000, "Model": ""},
                {"Size": "500000000000", "Model": "Disk C"},
                {"Size": 500000000000, "Model": "Disk A"}
            ]
        }"#;
        let p = parse_probe_json(json);
        assert_eq!(
            p.disk_models,
            vec![
                (500_000_000_000, "Disk A".to_string()),
                (500_000_000_000, "Disk C".to_string()),
                (1_000_000_000_000, "Disk B".to_string()),
            ]
        );

        let single = parse_probe_json(r#"{"disks": {"Size": 256060514304, "Model": "NVMe SSD"}}"#);
        assert_eq!(
            single.disk_models,
            vec![(256_060_514_304, "NVMe SSD".to_string())]
        );
    }

    #[test]
    fn malformed_empty_and_weird_inputs_never_panic() {
        for input in [
            "",
            "   ",
            "not json",
            "{",
            "null",
            "[]",
            "123",
            "\"string\"",
            "\u{feff}",
            "\u{feff}{}",
        ] {
            let p = parse_probe_json(input);
            assert!(p.temperatures.is_empty(), "input: {input:?}");
            assert!(p.fans.is_empty(), "input: {input:?}");
            assert!(p.voltages.is_empty(), "input: {input:?}");
            assert!(p.power.is_none(), "input: {input:?}");
            assert!(p.disk_models.is_empty(), "input: {input:?}");
        }

        let weird = parse_probe_json(
            r#"{"thermal_zones": 5, "fans": "x", "voltages": [null, 1, "x", {}], "temp_probes": [true, []], "perf_thermal": true, "battery": [null, 7, "x"], "battery_static": [1], "battery_full": false, "battery_status": [null], "battery_cycle": {}, "disks": [null, 5, "x", {}]}"#,
        );
        assert!(weird.temperatures.is_empty());
        assert!(weird.fans.is_empty());
        assert!(weird.voltages.is_empty());
        assert!(weird.disk_models.is_empty());
        // Non-empty array entries still look like battery presence but carry no data.
        if let Some(power) = weird.power {
            assert_eq!(power.battery_status.as_deref(), Some("Unknown"));
        }
    }

    #[test]
    fn tolerates_bom_and_banner_lines_around_json() {
        let json = "\u{feff}WARNING: something harmless\r\n{\"fans\":[{\"Name\":\"F\",\"DesiredSpeed\":1000}]}\r\n";
        let p = parse_probe_json(json);
        assert_eq!(p.fans.len(), 1);
        assert_eq!(p.fans[0].rpm, 1000);
        assert_eq!(p.fans[0].label, "F");
    }

    #[test]
    fn asus_fan_decoder_presence_zero_max_and_sentinels() {
        // Presence bit 0x10000 set, low 16 bits = RPM / 100.
        assert_eq!(decode_asus_fan(0x0001_0028), Some(4000));
        assert_eq!(decode_asus_fan(0x0001_0000), Some(0));
        assert_eq!(decode_asus_fan(0x0001_0078), Some(12_000));
        // Above the 12,000 RPM plausibility cap.
        assert_eq!(decode_asus_fan(0x0001_0079), None);
        assert_eq!(decode_asus_fan(0x0001_FFFF), None);
        // Presence bit missing.
        assert_eq!(decode_asus_fan(0x0000_0028), None);
        assert_eq!(decode_asus_fan(0x0000_0000), None);
        // Unsupported sentinels.
        assert_eq!(decode_asus_fan(0xFFFF_FFFE), None);
        assert_eq!(decode_asus_fan(0xFFFF_FFFF), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn runner_is_unavailable_on_non_windows() {
        assert!(WindowsProbeRunner::start().is_none());
    }
}
