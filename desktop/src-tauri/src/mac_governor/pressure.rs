//! When the Mac is under strain, and when it has calmed down again.
//!
//! Two readings: the kernel's memory-pressure level (the one that drives the
//! "memory pressure" graph in Activity Monitor) and how busy the processor
//! has been since the last look. Memory strain counts at once. A busy
//! processor counts only once it has stayed busy, so a build that pegs every
//! core for ten seconds is not a reason to slow anything.
//!
//! Calm has to hold for a while before anything is put back. And it has to be
//! calm with the slowed agents counted: a slowed agent is confined to the
//! efficiency cores, so the processor looks idle precisely because it was
//! slowed. Restoring one that is still busy would saturate the machine again
//! half a minute later, so calm also asks that the slowed agents have gone
//! quiet themselves.

use serde::Serialize;
use std::time::{Duration, Instant};

/// The kernel's memory-pressure level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    #[default]
    Normal,
    Warn,
    Critical,
}

impl MemoryPressure {
    /// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warning, 4 critical
    /// (3, "urgent", exists in the kernel's own enum and is treated as
    /// critical).
    pub fn from_level(level: i64) -> Self {
        match level {
            2 => MemoryPressure::Warn,
            3 | 4 => MemoryPressure::Critical,
            _ => MemoryPressure::Normal,
        }
    }
}

/// Why the Mac counts as strained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Memory,
    Processor,
}

/// Busy at or above this share of every core counts as saturated…
pub const BUSY: f32 = 0.90;
/// …once it has held for this long.
pub const BUSY_FOR: Duration = Duration::from_secs(30);
/// Calm is the processor below this share…
pub const QUIET: f32 = 0.75;
/// …with memory pressure normal, held for this long.
pub const CALM_FOR: Duration = Duration::from_secs(60);
/// The slowed agents count as quiet below this share of the efficiency cores
/// they are confined to.
pub const SLOWED_QUIET: f32 = 0.75;

/// One look at the machine.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub memory: MemoryPressure,
    /// Share of all cores busy since the last reading, 0..=1. `None` when it
    /// could not be read; that counts as neither busy nor in the way of calm.
    pub busy: Option<f32>,
    /// How many cores' worth of processor the slowed agents used since the
    /// last reading.
    pub slowed_cores: f32,
}

/// The strained-or-calm state, with the hysteresis between them. Pure: time
/// comes in with each reading, so it can be tested without waiting.
#[derive(Debug, Default)]
pub struct Strain {
    busy_since: Option<Instant>,
    calm_since: Option<Instant>,
    strained: bool,
}

impl Strain {
    /// Fold in a reading. `efficiency_cores` is how many cores a slowed agent
    /// may still run on.
    pub fn update(&mut self, r: &Reading, now: Instant, efficiency_cores: f32) -> Option<Cause> {
        let busy = r.busy.unwrap_or(0.0);
        if busy >= BUSY {
            self.busy_since.get_or_insert(now);
        } else {
            self.busy_since = None;
        }
        let saturated = self
            .busy_since
            .is_some_and(|since| now.duration_since(since) >= BUSY_FOR);

        if r.memory >= MemoryPressure::Warn || saturated {
            self.strained = true;
            self.calm_since = None;
        } else if self.strained {
            let slowed_quiet = r.slowed_cores < SLOWED_QUIET * efficiency_cores.max(1.0);
            if busy < QUIET && slowed_quiet {
                let since = *self.calm_since.get_or_insert(now);
                if now.duration_since(since) >= CALM_FOR {
                    self.strained = false;
                    self.calm_since = None;
                }
            } else {
                self.calm_since = None;
            }
        }
        self.cause(r.memory)
    }

    /// Why it is strained right now, if it is. Memory names itself whenever it
    /// is part of it; otherwise it is the processor.
    pub fn cause(&self, memory: MemoryPressure) -> Option<Cause> {
        if !self.strained {
            None
        } else if memory >= MemoryPressure::Warn {
            Some(Cause::Memory)
        } else {
            Some(Cause::Processor)
        }
    }
}

/// The kernel's memory-pressure level right now.
#[cfg(target_os = "macos")]
pub fn memory_pressure() -> MemoryPressure {
    super::procs::sysctl_int("kern.memorystatus_vm_pressure_level")
        .map(MemoryPressure::from_level)
        .unwrap_or_default()
}

/// How many cores a background process may still run on: the efficiency
/// cores on Apple silicon, a quarter of them where the machine does not say.
#[cfg(target_os = "macos")]
pub fn efficiency_cores() -> f32 {
    use super::procs::sysctl_int;
    // perflevel0 is the performance cores, perflevel1 the efficiency ones.
    if sysctl_int("hw.nperflevels").unwrap_or(1) >= 2 {
        if let Some(n) = sysctl_int("hw.perflevel1.logicalcpu").filter(|n| *n > 0) {
            return n as f32;
        }
    }
    (sysctl_int("hw.ncpu").unwrap_or(4) as f32 / 4.0).max(1.0)
}

/// How busy the processor has been between two looks, from the kernel's
/// per-state tick counters.
#[cfg(target_os = "macos")]
pub struct CpuSampler {
    host: libc::mach_port_t,
    last: Option<[u32; 4]>,
}

#[cfg(target_os = "macos")]
impl CpuSampler {
    pub fn new() -> Self {
        // One send right for the life of the sampler; asking for a new one on
        // every look leaks a port name each time.
        #[allow(deprecated)]
        let host = unsafe { libc::mach_host_self() };
        Self { host, last: None }
    }

    /// Share of all cores busy since the last call, 0..=1. `None` on the first
    /// call, and when the counters cannot be read.
    pub fn sample(&mut self) -> Option<f32> {
        let mut info: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        #[allow(deprecated)]
        let kr = unsafe {
            libc::host_statistics(
                self.host,
                libc::HOST_CPU_LOAD_INFO,
                &mut info as *mut _ as libc::host_info_t,
                &mut count,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        let now = [
            info.cpu_ticks[libc::CPU_STATE_USER as usize],
            info.cpu_ticks[libc::CPU_STATE_SYSTEM as usize],
            info.cpu_ticks[libc::CPU_STATE_IDLE as usize],
            info.cpu_ticks[libc::CPU_STATE_NICE as usize],
        ];
        let prev = self.last.replace(now)?;
        busy_share(prev, now)
    }
}

/// Busy share between two `[user, system, idle, nice]` tick readings. The
/// counters are 32-bit and wrap.
pub fn busy_share(prev: [u32; 4], now: [u32; 4]) -> Option<f32> {
    let d: Vec<u64> = (0..4).map(|i| now[i].wrapping_sub(prev[i]) as u64).collect();
    let total = d.iter().sum::<u64>();
    if total == 0 {
        return None;
    }
    let busy = d[0] + d[1] + d[3];
    Some(busy as f32 / total as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(memory: MemoryPressure, busy: f32, slowed_cores: f32) -> Reading {
        Reading {
            memory,
            busy: Some(busy),
            slowed_cores,
        }
    }

    #[test]
    fn levels_map_from_the_kernel() {
        assert_eq!(MemoryPressure::from_level(1), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_level(2), MemoryPressure::Warn);
        assert_eq!(MemoryPressure::from_level(4), MemoryPressure::Critical);
        assert_eq!(MemoryPressure::from_level(0), MemoryPressure::Normal);
    }

    #[test]
    fn memory_pressure_counts_at_once() {
        let mut s = Strain::default();
        let t = Instant::now();
        let r = reading(MemoryPressure::Warn, 0.1, 0.0);
        assert_eq!(s.update(&r, t, 4.0), Some(Cause::Memory));
    }

    #[test]
    fn a_busy_processor_counts_only_once_it_stays_busy() {
        let mut s = Strain::default();
        let t = Instant::now();
        let hot = reading(MemoryPressure::Normal, 0.97, 0.0);
        assert_eq!(s.update(&hot, t, 4.0), None);
        assert_eq!(s.update(&hot, t + Duration::from_secs(25), 4.0), None);
        assert_eq!(
            s.update(&hot, t + Duration::from_secs(30), 4.0),
            Some(Cause::Processor)
        );
    }

    #[test]
    fn a_short_dip_resets_the_busy_clock() {
        let mut s = Strain::default();
        let t = Instant::now();
        let hot = reading(MemoryPressure::Normal, 0.97, 0.0);
        s.update(&hot, t, 4.0);
        s.update(&reading(MemoryPressure::Normal, 0.5, 0.0), t + Duration::from_secs(20), 4.0);
        assert_eq!(s.update(&hot, t + Duration::from_secs(35), 4.0), None);
    }

    #[test]
    fn calm_must_hold_for_a_minute() {
        let mut s = Strain::default();
        let t = Instant::now();
        s.update(&reading(MemoryPressure::Warn, 0.2, 0.0), t, 4.0);
        let calm = reading(MemoryPressure::Normal, 0.2, 0.0);
        let t1 = t + Duration::from_secs(5);
        assert!(s.update(&calm, t1, 4.0).is_some());
        assert!(s.update(&calm, t1 + Duration::from_secs(55), 4.0).is_some());
        assert_eq!(s.update(&calm, t1 + Duration::from_secs(60), 4.0), None);
    }

    #[test]
    fn slowed_agents_still_busy_are_not_calm() {
        // Idle-looking processor, but the slowed agents are using three of
        // the four efficiency cores: putting them back would saturate it.
        let mut s = Strain::default();
        let t = Instant::now();
        s.update(&reading(MemoryPressure::Warn, 0.2, 0.0), t, 4.0);
        let still_busy = reading(MemoryPressure::Normal, 0.3, 3.5);
        for secs in [5, 30, 70, 120] {
            assert!(s.update(&still_busy, t + Duration::from_secs(secs), 4.0).is_some());
        }
    }

    #[test]
    fn the_cause_follows_memory() {
        let mut s = Strain::default();
        let t = Instant::now();
        s.update(&reading(MemoryPressure::Critical, 0.2, 0.0), t, 4.0);
        let r = reading(MemoryPressure::Normal, 0.8, 0.0);
        assert_eq!(s.update(&r, t + Duration::from_secs(5), 4.0), Some(Cause::Processor));
    }

    #[test]
    fn busy_share_handles_counter_wrap() {
        let prev = [u32::MAX - 10, 0, 100, 0];
        let now = [9, 0, 120, 0];
        // 20 user ticks, 20 idle ticks.
        assert_eq!(busy_share(prev, now), Some(0.5));
        assert_eq!(busy_share(now, now), None);
    }
}
