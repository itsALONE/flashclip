use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use windows::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

use crate::config::RamMode;

pub const MIB: usize = 1_048_576;
pub const MIB_U128: u128 = 1_048_576;
pub const MAX_AUTO_CEILING_BYTES: u128 = 2_048 * MIB_U128;
pub const AUTO_SPILL_HEADROOM_BYTES: u128 = 16 * MIB_U128;
pub const BOOKKEEPING_BYTES_PER_PACKET: u128 = 128;
pub const AAC_PACKETS_PER_SEC: u128 = 47;
pub const GOP_ALLOWANCE_SECS: u128 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemorySnapshot {
    pub total_phys_bytes: u64,
    pub avail_phys_bytes: u64,
    pub remaining_commit_bytes: u64,
}

/// Queries live Windows physical RAM and system pagefile commit headroom.
pub fn probe_system_memory() -> Result<SystemMemorySnapshot> {
    unsafe {
        let mut mem = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        GlobalMemoryStatusEx(&mut mem)?;

        let mut perf = PERFORMANCE_INFORMATION {
            cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        let remaining_commit_bytes = if K32GetPerformanceInfo(&mut perf, perf.cb).as_bool()
            && perf.PageSize > 0
        {
            let rem_pages = perf.CommitLimit.saturating_sub(perf.CommitTotal) as u128;
            let bytes = rem_pages.saturating_mul(perf.PageSize as u128);
            bytes.min(u64::MAX as u128) as u64
        } else {
            mem.ullAvailPageFile
        };

        Ok(SystemMemorySnapshot {
            total_phys_bytes: mem.ullTotalPhys,
            avail_phys_bytes: mem.ullAvailPhys,
            remaining_commit_bytes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayBudgetPlan {
    pub requested_seconds: u32,
    pub payload_bytes: u64,
    pub planned_bytes: usize,
    pub planned_mib: usize,
    pub ceiling_bytes: usize,
    pub ceiling_mib: usize,
    /// Target live ring bytes (excluding temporary save pin spill in Auto mode).
    pub live_target_bytes: usize,
    /// Hard encoded allocation limit including active ring + detached save pins.
    pub hard_cap_bytes: usize,
    /// True if `planned_bytes <= ceiling_bytes`.
    pub fits_requested_duration: bool,
    /// Estimated achievable seconds at current bitrate when `fits_requested_duration == false`.
    pub estimated_seconds: u32,
    /// Optional lower video bitrate (rounded down to 500 kbps step) that would fit `requested_seconds` inside `ceiling_bytes`.
    pub suggested_fit_video_bps: Option<u32>,
    /// Human-readable status summary when memory ceiling constrains duration.
    pub shortfall_notice: Option<String>,
}

fn format_mm_ss(total_secs: u32) -> String {
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Computes exact checked `u128` payload & planned ring MiB matching Section 2.5:
/// `payload_bytes = ceil(T * R / 8)`
/// `planned_MiB = ceil(1.20 * (T + 2) * (R / 8 + 128 * (F + A)) / 1,048,576)`
pub fn compute_planned_ring_bytes(
    seconds: u32,
    fps: u32,
    video_bps: u32,
    enabled_audio_bps: u32,
) -> Result<(u64, usize, usize)> {
    if seconds == 0 || fps == 0 || video_bps == 0 {
        bail!("Duration, FPS, and video bitrate must all be non-zero");
    }

    let t = seconds as u128;
    let f = fps as u128;
    let r = (video_bps as u128)
        .checked_add(enabled_audio_bps as u128)
        .ok_or_else(|| anyhow::anyhow!("Bitrate sum overflow"))?;
    let a = if enabled_audio_bps > 0 {
        AAC_PACKETS_PER_SEC
    } else {
        0
    };

    // payload_bytes = ceil(T * R / 8)
    let payload_bits = t
        .checked_mul(r)
        .ok_or_else(|| anyhow::anyhow!("Payload bit budget overflow"))?;
    let payload_bytes_u128 = payload_bits
        .checked_add(7)
        .ok_or_else(|| anyhow::anyhow!("Payload rounding overflow"))?
        / 8;

    // Exact rational arithmetic for:
    // 1.20 * (T + 2) * (R / 8 + 128 * (F + A))
    // = (6 / 5) * (T + 2) * ((R + 1024 * (F + A)) / 8)
    // = (6 * (T + 2) * (R + 1024 * (F + A))) / 40
    let pkt_rate = f
        .checked_add(a)
        .ok_or_else(|| anyhow::anyhow!("Packet rate overflow"))?;
    let bookkeeping_bits_equiv = pkt_rate
        .checked_mul(BOOKKEEPING_BYTES_PER_PACKET * 8)
        .ok_or_else(|| anyhow::anyhow!("Bookkeeping rate overflow"))?;
    let effective_bits_per_sec = r
        .checked_add(bookkeeping_bits_equiv)
        .ok_or_else(|| anyhow::anyhow!("Effective rate overflow"))?;

    let t_plus_gop = t
        .checked_add(GOP_ALLOWANCE_SECS)
        .ok_or_else(|| anyhow::anyhow!("Duration + GOP overflow"))?;

    let numer = 6u128
        .checked_mul(t_plus_gop)
        .and_then(|v| v.checked_mul(effective_bits_per_sec))
        .ok_or_else(|| anyhow::anyhow!("Planned bytes numerator overflow"))?;

    // Planned exact bytes (ceil(numer / 40)) and planned MiB (ceil(numer / (40 * 1,048,576))):
    let planned_exact_bytes = numer.saturating_add(39) / 40;
    let denom_mib = 40u128 * MIB_U128;
    let planned_mib_u128 = numer.saturating_add(denom_mib - 1) / denom_mib;
    let planned_mib_aligned_bytes = planned_mib_u128
        .checked_mul(MIB_U128)
        .ok_or_else(|| anyhow::anyhow!("Planned MiB byte conversion overflow"))?;

    if planned_mib_aligned_bytes > (usize::MAX as u128) || payload_bytes_u128 > (u64::MAX as u128) {
        bail!("Planned RAM budget exceeds platform address limits");
    }
    let _ = planned_exact_bytes;

    Ok((
        payload_bytes_u128 as u64,
        planned_mib_aligned_bytes as usize,
        planned_mib_u128 as usize,
    ))
}

/// Calculates the automatic encoded-memory ceiling:
/// `min(2048 MiB, 1/16 total_phys, 1/4 (avail_phys + already_charged), 1/4 (remaining_commit + already_charged))`
pub fn calculate_auto_ceiling_bytes(
    sys_mem: SystemMemorySnapshot,
    already_charged_bytes: usize,
) -> usize {
    let charged = already_charged_bytes as u128;
    let c_total = (sys_mem.total_phys_bytes as u128) / 16;
    let c_avail = (sys_mem.avail_phys_bytes as u128).saturating_add(charged) / 4;
    let c_commit = (sys_mem.remaining_commit_bytes as u128).saturating_add(charged) / 4;

    let raw = MAX_AUTO_CEILING_BYTES
        .min(c_total)
        .min(c_avail)
        .min(c_commit)
        .max(32 * MIB_U128);

    raw.min(usize::MAX as u128) as usize
}

/// Builds a complete `ReplayBudgetPlan` for either `Auto` or `Fixed` RAM mode.
#[allow(clippy::too_many_arguments)]
pub fn plan_replay_budget(
    ram_mode: RamMode,
    fixed_max_ram_mib: usize,
    requested_seconds: u32,
    fps: u32,
    video_bps: u32,
    enabled_audio_bps: u32,
    sys_mem: SystemMemorySnapshot,
    already_charged_bytes: usize,
) -> Result<ReplayBudgetPlan> {
    let (payload_bytes, planned_bytes, planned_mib) =
        compute_planned_ring_bytes(requested_seconds, fps, video_bps, enabled_audio_bps)?;

    let charged = already_charged_bytes as u128;
    let safe_avail_ceiling = ((sys_mem.avail_phys_bytes as u128).saturating_add(charged) * 3 / 4)
        .min((sys_mem.remaining_commit_bytes as u128).saturating_add(charged) * 3 / 4)
        .max(32 * MIB_U128)
        .min(usize::MAX as u128) as usize;

    let (ceiling_bytes, live_target_bytes, hard_cap_bytes) = match ram_mode {
        RamMode::Auto => {
            let auto_ceil = calculate_auto_ceiling_bytes(sys_mem, already_charged_bytes);
            let live = auto_ceil.min(planned_bytes);
            let hard = (auto_ceil as u128)
                .min((planned_bytes as u128).saturating_add(AUTO_SPILL_HEADROOM_BYTES))
                as usize;
            (auto_ceil, live, hard.max(live))
        }
        RamMode::Fixed => {
            let user_bytes = fixed_max_ram_mib
                .max(32)
                .checked_mul(MIB)
                .ok_or_else(|| anyhow::anyhow!("Fixed max_ram_mib overflow"))?;
            let safe_cap = user_bytes.min(safe_avail_ceiling);
            let live = safe_cap.min(planned_bytes);
            // Fixed mode includes active pins within its chosen cap.
            (safe_cap, live, safe_cap)
        }
    };

    let ceiling_mib = ceiling_bytes / MIB;
    let fits_requested_duration = planned_bytes <= ceiling_bytes;

    let (estimated_seconds, suggested_fit_video_bps, shortfall_notice) = if fits_requested_duration
    {
        (requested_seconds, None, None)
    } else {
        let est = estimate_achievable_seconds(ceiling_bytes, fps, video_bps, enabled_audio_bps);
        let fit_vbps = suggest_fit_video_bitrate_bps(
            ceiling_bytes,
            requested_seconds,
            fps,
            enabled_audio_bps,
        );
        let notice = format!(
            "{} requested · ~{} estimated at {} MiB",
            format_mm_ss(requested_seconds),
            format_mm_ss(est),
            ceiling_mib
        );
        (est, fit_vbps, Some(notice))
    };

    Ok(ReplayBudgetPlan {
        requested_seconds,
        payload_bytes,
        planned_bytes,
        planned_mib,
        ceiling_bytes,
        ceiling_mib,
        live_target_bytes,
        hard_cap_bytes,
        fits_requested_duration,
        estimated_seconds,
        suggested_fit_video_bps,
        shortfall_notice,
    })
}

/// Inverse formula estimating retained replay seconds for a constrained `budget_bytes` ceiling.
pub fn estimate_achievable_seconds(
    budget_bytes: usize,
    fps: u32,
    video_bps: u32,
    enabled_audio_bps: u32,
) -> u32 {
    let f = fps.max(1) as u128;
    let r = (video_bps as u128).saturating_add(enabled_audio_bps as u128);
    let a = if enabled_audio_bps > 0 {
        AAC_PACKETS_PER_SEC
    } else {
        0
    };
    let effective_bits_per_sec = r.saturating_add((f + a) * BOOKKEEPING_BYTES_PER_PACKET * 8);
    if effective_bits_per_sec == 0 {
        return 0;
    }

    // budget_bytes >= (6 * (T + 2) * effective_bits_per_sec) / 40
    // => T + 2 <= (40 * budget_bytes) / (6 * effective_bits_per_sec)
    let t_plus_2 = ((budget_bytes as u128).saturating_mul(40))
        / (6u128.saturating_mul(effective_bits_per_sec));
    t_plus_2
        .saturating_sub(GOP_ALLOWANCE_SECS)
        .min(u32::MAX as u128) as u32
}

/// Computes `"Fit duration"` video bitrate:
/// `floor(8 * (budget_bytes / (1.20 * (T + 2)) - 128 * (F + A)) - audio_bps)` rounded down to a 500 kb/s step.
pub fn suggest_fit_video_bitrate_bps(
    budget_bytes: usize,
    requested_seconds: u32,
    fps: u32,
    enabled_audio_bps: u32,
) -> Option<u32> {
    if requested_seconds == 0 || fps == 0 {
        return None;
    }
    let t_plus_2 = (requested_seconds as u128).saturating_add(GOP_ALLOWANCE_SECS);
    let f = fps as u128;
    let a = if enabled_audio_bps > 0 {
        AAC_PACKETS_PER_SEC
    } else {
        0
    };

    // 8 * budget_bytes / (1.20 * (T + 2)) = (40 * budget_bytes) / (6 * (T + 2)) * 8 / ...
    // Wait: 8 / 1.20 = 8 / (6/5) = 40 / 6 = 20 / 3!
    let total_effective_bps =
        ((budget_bytes as u128).saturating_mul(20)) / (3u128.saturating_mul(t_plus_2));
    let overhead_bps = (f + a)
        .saturating_mul(BOOKKEEPING_BYTES_PER_PACKET * 8)
        .saturating_add(enabled_audio_bps as u128);

    if total_effective_bps <= overhead_bps {
        return None;
    }

    let raw_video_bps = total_effective_bps - overhead_bps;
    // Round down to clean 500_000 bps (0.5 Mb/s) increment, requiring >= 2.0 Mb/s for live master quality.
    let stepped = (raw_video_bps / 500_000) * 500_000;
    if stepped < 2_000_000 || stepped > (u32::MAX as u128) {
        None
    } else {
        Some(stepped as u32)
    }
}

/// Thread-safe global encoded-memory tracker shared across live ring buffer, open GOPs,
/// detached save snapshots, and retiring epochs.
#[derive(Debug, Default)]
pub struct BudgetTracker {
    charged_bytes: AtomicUsize,
    hard_cap_bytes: AtomicUsize,
}

impl BudgetTracker {
    pub fn new(hard_cap_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            charged_bytes: AtomicUsize::new(0),
            hard_cap_bytes: AtomicUsize::new(hard_cap_bytes.max(MIB)),
        })
    }

    pub fn set_hard_cap_bytes(&self, hard_cap_bytes: usize) {
        self.hard_cap_bytes
            .store(hard_cap_bytes.max(MIB), Ordering::Release);
    }

    pub fn hard_cap_bytes(&self) -> usize {
        self.hard_cap_bytes.load(Ordering::Acquire)
    }

    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes.load(Ordering::Acquire)
    }

    /// Attempts to reserve `bytes` against `hard_cap_bytes`, returning an RAII `ChargeLease`
    /// that automatically releases the charge when the last owner (ring or snapshot) drops it.
    pub fn try_charge(self: &Arc<Self>, bytes: usize) -> Option<ChargeLease> {
        let cap = self.hard_cap_bytes();
        let mut cur = self.charged_bytes.load(Ordering::Relaxed);
        loop {
            let next = cur.checked_add(bytes)?;
            if next > cap {
                return None;
            }
            match self.charged_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(ChargeLease {
                        tracker: Arc::clone(self),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Unconditionally records `bytes` (e.g. for container overhead accounting after eviction).
    pub fn force_charge(self: &Arc<Self>, bytes: usize) -> ChargeLease {
        self.charged_bytes.fetch_add(bytes, Ordering::AcqRel);
        ChargeLease {
            tracker: Arc::clone(self),
            bytes,
        }
    }
}

#[derive(Debug)]
pub struct ChargeLease {
    tracker: Arc<BudgetTracker>,
    bytes: usize,
}

impl ChargeLease {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for ChargeLease {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.tracker
                .charged_bytes
                .fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}
