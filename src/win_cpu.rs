//! Native Windows CPU sampler with a pure, cross-platform delta calculator.
//!
//! `sysinfo`'s Windows CPU backend relies on PDH `\Processor(_Total)\% Idle Time`
//! counters, which can get stuck at 0 idle / 100% usage on some machines. Here we
//! read cumulative counters directly:
//! - total: `kernel32!GetSystemTimes`
//! - per logical core: `ntdll!NtQuerySystemInformation(SystemProcessorPerformanceInformation)`
//!
//! Both return 100 ns ticks. `KernelTime` includes `IdleTime` on Windows, so:
//! `total = Δkernel + Δuser`, `busy = total - Δidle`, `system = Δkernel - Δidle`,
//! `user = Δuser`, `idle = Δidle`.
//!
//! On non-Windows targets `delta_percent` still compiles (and is unit-tested) while
//! `CpuSampler::sample` is a no-op returning `None`.

// On non-Windows targets the frozen public API is consumed by collector_cross.rs
// (only compiled on non-Linux targets) or by tests; Windows compiles every path.
#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuCounters {
    /// 100 ns ticks spent idle.
    pub idle: u64,
    /// 100 ns ticks spent in kernel mode, including idle time.
    pub kernel: u64,
    /// 100 ns ticks spent in user mode.
    pub user: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CpuPercent {
    pub usage_pct: f64,
    pub user_pct: f64,
    pub system_pct: f64,
    pub idle_pct: f64,
}

#[derive(Clone, Debug, Default)]
pub struct CpuSample {
    pub total: CpuPercent,
    /// Usage percent per logical core, ascending id.
    pub per_core: Vec<f64>,
}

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

/// Delta of two cumulative counter snapshots -> percentages.
///
/// Returns `None` when the counters did not advance (no elapsed time) or when a
/// counter moved backwards (reset/underflow). Inconsistent snapshots where idle
/// exceeds total are clamped to 0..=100 rather than producing negative values.
pub fn delta_percent(prev: CpuCounters, cur: CpuCounters) -> Option<CpuPercent> {
    let d_idle = cur.idle.checked_sub(prev.idle)?;
    let d_kernel = cur.kernel.checked_sub(prev.kernel)?;
    let d_user = cur.user.checked_sub(prev.user)?;

    let total = d_kernel as u128 + d_user as u128;
    if total == 0 {
        return None;
    }

    let idle = d_idle as u128;
    let busy = total.saturating_sub(idle);
    let system = (d_kernel as u128).saturating_sub(idle);
    let user = d_user as u128;
    let total_f = total as f64;
    let pct = |ticks: u128| clamp_pct((ticks as f64 / total_f) * 100.0);

    Some(CpuPercent {
        usage_pct: pct(busy),
        user_pct: pct(user),
        system_pct: pct(system),
        idle_pct: pct(idle),
    })
}

#[cfg(any(windows, test))]
fn aggregate_counters(cores: &[CpuCounters]) -> CpuCounters {
    cores.iter().fold(CpuCounters::default(), |mut acc, core| {
        acc.idle = acc.idle.saturating_add(core.idle);
        acc.kernel = acc.kernel.saturating_add(core.kernel);
        acc.user = acc.user.saturating_add(core.user);
        acc
    })
}

/// Per-core usage from previous/current core snapshots.
///
/// Cores without a previous matching index (first sample or core-count change)
/// or with a backwards delta are reported as 0.0 for this sample.
#[cfg(any(windows, test))]
fn per_core_percent(prev: &[CpuCounters], cur: &[CpuCounters]) -> Vec<f64> {
    cur.iter()
        .enumerate()
        .map(|(index, core)| {
            prev.get(index)
                .and_then(|previous| delta_percent(*previous, *core))
                .map(|percent| percent.usage_pct)
                .unwrap_or(0.0)
        })
        .collect()
}

/// Stateful Windows CPU sampler. On non-Windows targets every call returns `None`.
pub struct CpuSampler {
    #[cfg(windows)]
    state: WindowsState,
}

impl CpuSampler {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            Self {
                state: WindowsState::default(),
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    /// Takes a new snapshot and returns deltas vs the previous call.
    ///
    /// The first successful call primes the baseline and returns `None`. If the
    /// total API fails but per-core counters are available, the total is derived
    /// from the per-core sum. If both fail (or no delta can be computed), returns
    /// `None` so the caller can fall back to sysinfo.
    pub fn sample(&mut self) -> Option<CpuSample> {
        #[cfg(windows)]
        {
            self.state.sample()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

impl Default for CpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
#[derive(Default)]
struct WindowsState {
    prev_total: Option<CpuCounters>,
    prev_cores: Option<Vec<CpuCounters>>,
}

#[cfg(windows)]
impl WindowsState {
    fn sample(&mut self) -> Option<CpuSample> {
        let cur_total = platform::read_system_times();
        let cur_cores = platform::query_processor_performance().filter(|cores| !cores.is_empty());

        let derived_total = match (&self.prev_cores, &cur_cores) {
            (Some(prev), Some(cur)) if prev.len() == cur.len() => {
                delta_percent(aggregate_counters(prev), aggregate_counters(cur))
            }
            _ => None,
        };

        let per_core = match (&self.prev_cores, &cur_cores) {
            (Some(prev), Some(cur)) => Some(per_core_percent(prev, cur)),
            _ => None,
        };
        if let Some(cur) = cur_cores {
            self.prev_cores = Some(cur);
        }

        let total = match cur_total {
            Some(cur) => {
                let percent = self
                    .prev_total
                    .and_then(|prev| delta_percent(prev, cur));
                self.prev_total = Some(cur);
                percent
            }
            // GetSystemTimes failed: derive aggregate from per-core deltas.
            None => derived_total,
        };

        total.map(|total| CpuSample {
            total,
            per_core: per_core.unwrap_or_default(),
        })
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    use super::CpuCounters;

    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION_CLASS: u32 = 8;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    const INITIAL_CORE_CAPACITY: usize = 64;
    const MAX_CORE_CAPACITY: usize = 1024;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn ticks(self) -> u64 {
            ((self.high as u64) << 32) | self.low as u64
        }
    }

    /// `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` (ntddk.h / winternl.h).
    /// Layout is 48 bytes on 64-bit Windows: five `LARGE_INTEGER` (i64) fields
    /// followed by `ULONG InterruptCount` plus 4 bytes tail padding.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SystemProcessorPerformanceInformation {
        idle_time: i64,
        kernel_time: i64,
        user_time: i64,
        dpc_time: i64,
        interrupt_time: i64,
        interrupt_count: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(
        std::mem::size_of::<SystemProcessorPerformanceInformation>() == 48,
        "SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION must be 48 bytes on 64-bit Windows"
    );

    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemTimes(
            idle_time: *mut FileTime,
            kernel_time: *mut FileTime,
            user_time: *mut FileTime,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    fn non_negative_ticks(value: i64) -> u64 {
        if value > 0 {
            value as u64
        } else {
            0
        }
    }

    pub(super) fn read_system_times() -> Option<CpuCounters> {
        let mut idle = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        Some(CpuCounters {
            idle: idle.ticks(),
            kernel: kernel.ticks(),
            user: user.ticks(),
        })
    }

    pub(super) fn query_processor_performance() -> Option<Vec<CpuCounters>> {
        let elem_size = std::mem::size_of::<SystemProcessorPerformanceInformation>();
        let mut capacity = INITIAL_CORE_CAPACITY;
        loop {
            let mut buffer = vec![SystemProcessorPerformanceInformation::default(); capacity];
            let mut returned: u32 = 0;
            let bytes = (capacity * elem_size) as u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION_CLASS,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    bytes,
                    &mut returned,
                )
            };
            if status >= 0 {
                let count = (returned as usize) / elem_size;
                if count == 0 || count > capacity {
                    return None;
                }
                return Some(
                    buffer[..count]
                        .iter()
                        .map(|info| CpuCounters {
                            idle: non_negative_ticks(info.idle_time),
                            kernel: non_negative_ticks(info.kernel_time),
                            user: non_negative_ticks(info.user_time),
                        })
                        .collect(),
                );
            }
            if status != STATUS_INFO_LENGTH_MISMATCH {
                return None;
            }
            let needed_cores = (returned as usize).div_ceil(elem_size).max(1);
            let next_capacity = needed_cores
                .max(capacity.saturating_mul(2))
                .min(MAX_CORE_CAPACITY);
            if next_capacity <= capacity {
                return None;
            }
            capacity = next_capacity;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(idle: u64, kernel: u64, user: u64) -> CpuCounters {
        CpuCounters { idle, kernel, user }
    }

    #[test]
    fn idle_100_percent() {
        let p = delta_percent(counters(1_000, 1_000, 0), counters(2_000, 2_000, 0))
            .expect("delta");
        assert_eq!(p.usage_pct, 0.0);
        assert_eq!(p.user_pct, 0.0);
        assert_eq!(p.system_pct, 0.0);
        assert_eq!(p.idle_pct, 100.0);
    }

    #[test]
    fn busy_100_percent_system_and_user() {
        let system_only = delta_percent(counters(10, 10, 0), counters(10, 110, 0)).expect("delta");
        assert_eq!(system_only.usage_pct, 100.0);
        assert_eq!(system_only.system_pct, 100.0);
        assert_eq!(system_only.user_pct, 0.0);
        assert_eq!(system_only.idle_pct, 0.0);

        let mixed = delta_percent(counters(10, 10, 0), counters(10, 60, 50)).expect("delta");
        assert_eq!(mixed.usage_pct, 100.0);
        assert_eq!(mixed.system_pct, 50.0);
        assert_eq!(mixed.user_pct, 50.0);
        assert_eq!(mixed.idle_pct, 0.0);
    }

    #[test]
    fn mixed_user_system_idle() {
        // Deltas: idle 60, kernel 80 (system 20), user 20 -> total 100.
        let p = delta_percent(
            counters(100, 100, 100),
            counters(160, 180, 120),
        )
        .expect("delta");
        assert_eq!(p.usage_pct, 40.0);
        assert_eq!(p.user_pct, 20.0);
        assert_eq!(p.system_pct, 20.0);
        assert_eq!(p.idle_pct, 60.0);
        assert_eq!(p.user_pct + p.system_pct, p.usage_pct);
        assert_eq!(p.usage_pct + p.idle_pct, 100.0);
    }

    #[test]
    fn zero_delta_and_underflow_return_none() {
        let same = counters(500, 700, 300);
        assert!(delta_percent(same, same).is_none());
        // Counter going backwards (reset) is rejected rather than wrapping.
        assert!(delta_percent(counters(500, 700, 300), counters(499, 700, 300)).is_none());
        assert!(delta_percent(counters(500, 700, 300), counters(500, 699, 300)).is_none());
        assert!(delta_percent(counters(500, 700, 300), counters(500, 700, 299)).is_none());
        // Kernel + user didn't advance even if idle did: no elapsed time.
        assert!(delta_percent(counters(0, 0, 0), counters(10, 0, 0)).is_none());
    }

    #[test]
    fn rounding_and_clamping() {
        // 1/3 idle, 2/3 system -> 2-decimal rounded values.
        let p = delta_percent(counters(0, 0, 0), counters(1, 3, 0)).expect("delta");
        assert_eq!(p.idle_pct, 33.33);
        assert_eq!(p.system_pct, 66.67);
        assert_eq!(p.usage_pct, 66.67);
        assert_eq!(p.user_pct, 0.0);
        assert_eq!(p.idle_pct + p.system_pct, 100.0);

        // Idle > total (inconsistent snapshot) saturates instead of going negative.
        let weird = delta_percent(counters(0, 0, 0), counters(200, 100, 0)).expect("delta");
        assert_eq!(weird.idle_pct, 100.0);
        assert_eq!(weird.usage_pct, 0.0);
        assert_eq!(weird.system_pct, 0.0);
        assert_eq!(weird.user_pct, 0.0);

        // Every output stays finite, in range, and never -0.0.
        for p in [p, weird] {
            for v in [p.usage_pct, p.user_pct, p.system_pct, p.idle_pct] {
                assert!(v.is_finite(), "{v}");
                assert!((0.0..=100.0).contains(&v), "{v}");
                assert!(v != 0.0 || v.is_sign_positive(), "{v}");
            }
        }
    }

    #[test]
    fn large_counters_do_not_overflow() {
        let p = delta_percent(
            counters(0, 0, 0),
            counters(0, u64::MAX, u64::MAX),
        )
        .expect("delta");
        assert_eq!(p.usage_pct, 100.0);
        assert_eq!(p.user_pct, 50.0);
        assert_eq!(p.system_pct, 50.0);
        assert_eq!(p.idle_pct, 0.0);

        // Near-wrap deltas are fine as long as counters increase:
        // Δidle 5, Δkernel 10 (system 5), Δuser 10 -> total 20.
        let p = delta_percent(
            counters(u64::MAX - 15, u64::MAX - 10, u64::MAX - 10),
            counters(u64::MAX - 10, u64::MAX, u64::MAX),
        )
        .expect("delta");
        assert_eq!(p.usage_pct, 75.0);
        assert_eq!(p.idle_pct, 25.0);
        assert_eq!(p.user_pct, 50.0);
        assert_eq!(p.system_pct, 25.0);
    }

    #[test]
    fn per_core_clamping_and_core_count_changes() {
        let prev = vec![counters(0, 0, 0), counters(0, 0, 0)];
        let cur = vec![
            counters(100, 100, 0),       // core 0: 100% idle
            counters(0, 50, 50),         // core 1: 100% busy (50% system, 50% user)
            counters(10, 10, 0),         // new core: no baseline -> 0
        ];
        let usages = per_core_percent(&prev, &cur);
        assert_eq!(usages, vec![0.0, 100.0, 0.0]);

        // Backwards per-core counter yields 0.0 (no-change) instead of failing.
        let back = vec![counters(10, 10, 0)];
        let prev2 = vec![counters(20, 20, 0)];
        assert_eq!(per_core_percent(&prev2, &back), vec![0.0]);

        // Incremental per-core math with rounding.
        let prev3 = vec![counters(0, 0, 0), counters(0, 0, 0)];
        let cur3 = vec![counters(1, 3, 0), counters(2, 2, 0)];
        // core 0: idle 1/3 -> 33.33% usage; core 1: idle 2/2 -> 0% usage.
        assert_eq!(per_core_percent(&prev3, &cur3), vec![66.67, 0.0]);
    }

    #[test]
    fn aggregate_from_per_core_counters() {
        let prev = vec![counters(0, 0, 0), counters(0, 0, 0)];
        let cur = vec![counters(100, 100, 0), counters(0, 50, 50)];
        let total = delta_percent(aggregate_counters(&prev), aggregate_counters(&cur))
            .expect("aggregate delta");
        assert_eq!(total.usage_pct, 50.0);
        assert_eq!(total.user_pct, 25.0);
        assert_eq!(total.system_pct, 25.0);
        assert_eq!(total.idle_pct, 50.0);
    }

    #[test]
    fn sampler_first_call_primes_or_is_noop() {
        let mut sampler = CpuSampler::new();
        #[cfg(not(windows))]
        assert!(sampler.sample().is_none());
        #[cfg(windows)]
        {
            // First call always primes or fails; result is None either way.
            assert!(sampler.sample().is_none());
        }
        let _ = sampler.sample();
    }
}
