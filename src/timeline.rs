use std::sync::OnceLock;

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::ring_buffer::HNS_PER_SEC;

/// Stall threshold (500 ms in 100-ns ticks): longer gaps mark a capture discontinuity rather than compressing a freeze.
pub const VIDEO_DISCONTINUITY_HNS: i64 = 5_000_000;
/// Audio jitter tolerance (30 ms in 100-ns ticks = 1,440 frames at 48 kHz) before silence-gap synthesis.
pub const AUDIO_JITTER_TOLERANCE_HNS: i64 = 300_000;
/// Maximum queued audio lead/backlog (200 ms = 9,600 stereo frames at 48 kHz).
pub const AUDIO_MAX_QUEUE_FRAMES: usize = 9_600;
pub const AUDIO_GRID_RATE: u32 = 48_000;

fn qpc_frequency() -> u128 {
    static FREQ: OnceLock<u128> = OnceLock::new();
    *FREQ.get_or_init(|| unsafe {
        let mut f = 0i64;
        let _ = QueryPerformanceFrequency(&mut f);
        (f.max(1)) as u128
    })
}

/// Converts a raw `QueryPerformanceCounter` tick count to 100-ns (`hns`) units using wide `u128` integer math.
#[inline]
pub fn raw_qpc_to_hns(counter: i64) -> i64 {
    if counter <= 0 {
        return 0;
    }
    let ticks = ((counter as u128) * (HNS_PER_SEC as u128)) / qpc_frequency();
    ticks.min(i64::MAX as u128) as i64
}

/// Reads the current system monotonic QPC clock in 100-ns (`hns`) units.
#[inline]
pub fn qpc_now_hns() -> i64 {
    unsafe {
        let mut c = 0i64;
        let _ = QueryPerformanceCounter(&mut c);
        raw_qpc_to_hns(c)
    }
}

/// Computes exact rational frame slot PTS: `floor(slot * 10,000,000 / fps)`.
#[inline]
pub fn slot_to_pts_hns(slot: u64, fps: u32) -> i64 {
    let fps_u128 = (fps.max(1)) as u128;
    let pts = ((slot as u128) * (HNS_PER_SEC as u128)) / fps_u128;
    pts.min(i64::MAX as u128) as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoTickDecision {
    /// Emit frame at `(slot, pts_hns)` on the epoch timeline.
    Emit { slot: u64, pts_hns: i64 },
    /// Too early for the next output slot; caller should wait without duplicating.
    NotDueYet { wait_hns: i64 },
    /// Elapsed gap since last accepted frame exceeded `VIDEO_DISCONTINUITY_HNS` (500 ms); caller should rewarm epoch.
    Discontinuity { gap_hns: i64 },
}

/// Unified per-epoch QPC timeline anchoring both WGC video frames and 48 kHz WASAPI audio.
#[derive(Debug, Clone)]
pub struct EpochTimeline {
    epoch: u64,
    fps: u32,
    origin_qpc_hns: Option<i64>,
    paused_accum_hns: i64,
    pause_started_qpc_hns: Option<i64>,
    next_slot: u64,
    last_accepted_pts_hns: Option<i64>,
    dropped_slots: u64,
}

impl EpochTimeline {
    pub fn new(epoch: u64, fps: u32) -> Self {
        Self {
            epoch,
            fps: fps.max(1),
            origin_qpc_hns: None,
            paused_accum_hns: 0,
            pause_started_qpc_hns: None,
            next_slot: 0,
            last_accepted_pts_hns: None,
            dropped_slots: 0,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn origin_qpc_hns(&self) -> Option<i64> {
        self.origin_qpc_hns
    }

    pub fn has_origin(&self) -> bool {
        self.origin_qpc_hns.is_some()
    }

    /// Anchors this epoch's timeline origin strictly to the first actual WGC frame's `SystemRelativeTime` (`first_frame_qpc_hns`),
    /// emitting `(slot = 0, pts_hns = 0)` without false discontinuity resets during slow display warm-up.
    pub fn anchor_first_video_frame(&mut self, first_frame_qpc_hns: i64) -> (u64, i64) {
        self.origin_qpc_hns = Some(first_frame_qpc_hns);
        self.next_slot = 1;
        self.last_accepted_pts_hns = Some(0);
        (0, 0)
    }

    pub fn scheduled_slots(&self) -> u64 {
        self.next_slot
    }

    pub fn dropped_slots(&self) -> u64 {
        self.dropped_slots
    }

    pub fn nominal_frame_duration_hns(&self) -> i64 {
        (HNS_PER_SEC / (self.fps as i64)).max(1)
    }

    pub fn begin_pause(&mut self, now_qpc_hns: i64) {
        if self.pause_started_qpc_hns.is_none() {
            self.pause_started_qpc_hns = Some(now_qpc_hns);
        }
    }

    /// Subtracts a paused focus-grace interval equally from both video and audio timelines.
    pub fn end_pause(&mut self, now_qpc_hns: i64) -> i64 {
        if let Some(start) = self.pause_started_qpc_hns.take() {
            let delta = (now_qpc_hns - start).max(0);
            self.paused_accum_hns = self.paused_accum_hns.saturating_add(delta);
            delta
        } else {
            0
        }
    }

    /// Absorbs a transient `VideoTickDecision::Discontinuity` gap in standalone preview capture
    /// so the timeline resumes pacing smoothly instead of repeatedly returning `Discontinuity`.
    pub fn absorb_discontinuity(&mut self, gap_hns: i64) {
        let shift = gap_hns
            .saturating_sub(self.nominal_frame_duration_hns())
            .max(0);
        self.paused_accum_hns = self.paused_accum_hns.saturating_add(shift);
    }

    /// Maps a raw 100-ns QPC timestamp (`SystemRelativeTime` or WASAPI `u64QPCPosition`)
    /// onto this epoch's pause-adjusted relative timeline (`None` if before video origin).
    pub fn qpc_to_epoch_pts(&self, sample_qpc_hns: i64) -> Option<i64> {
        let origin = self.origin_qpc_hns?;
        let effective = sample_qpc_hns - origin - self.paused_accum_hns;
        if effective < 0 { None } else { Some(effective) }
    }

    /// Evaluates whether the next video output slot is due at `now_qpc_hns` (anchored at `first_frame_qpc_hns`).
    /// Advances `next_slot` with real elapsed time (never bursts missed ticks!).
    pub fn schedule_video_tick(&mut self, sample_qpc_hns: i64) -> VideoTickDecision {
        if self.pause_started_qpc_hns.is_some() {
            return VideoTickDecision::NotDueYet {
                wait_hns: self.nominal_frame_duration_hns(),
            };
        }

        let origin = match self.origin_qpc_hns {
            Some(o) => o,
            None => {
                self.origin_qpc_hns = Some(sample_qpc_hns);
                self.next_slot = 1;
                self.last_accepted_pts_hns = Some(0);
                return VideoTickDecision::Emit {
                    slot: 0,
                    pts_hns: 0,
                };
            }
        };

        let elapsed_hns = (sample_qpc_hns - origin - self.paused_accum_hns).max(0);
        if let Some(prev_pts) = self.last_accepted_pts_hns {
            let gap = elapsed_hns - prev_pts;
            if gap > VIDEO_DISCONTINUITY_HNS {
                return VideoTickDecision::Discontinuity { gap_hns: gap };
            }
        }

        let due_pts = slot_to_pts_hns(self.next_slot, self.fps);
        if elapsed_hns < due_pts {
            return VideoTickDecision::NotDueYet {
                wait_hns: (due_pts - elapsed_hns).max(1),
            };
        }

        // Advance to the current real-time slot (counting any skipped intermediate slots rather than bursting).
        let current_slot =
            (((elapsed_hns as u128) * (self.fps as u128)) / (HNS_PER_SEC as u128)) as u64;
        let chosen_slot = current_slot.max(self.next_slot);
        if chosen_slot > self.next_slot {
            self.dropped_slots += chosen_slot - self.next_slot;
        }

        let pts_hns = slot_to_pts_hns(chosen_slot, self.fps);
        self.next_slot = chosen_slot + 1;
        self.last_accepted_pts_hns = Some(pts_hns);

        VideoTickDecision::Emit {
            slot: chosen_slot,
            pts_hns,
        }
    }
}

/// Continuous fractional stereo resampler with inter-block sub-sample phase carry
/// and bounded clock-skew slew (`±200 ppm`) so `44.1 kHz / 48 kHz / 96 kHz` chunks never drop boundary samples.
#[derive(Debug, Clone)]
pub struct FractionalStereoResampler {
    src_rate: u32,
    dst_rate: u32,
    slew_ppm: f64,
    /// Fractional cursor relative to the start of the NEXT input block (`< 0.0` means interpolating from `prev_frame` into `input[0]`).
    phase: f64,
    prev_frame: Option<(f32, f32)>,
}

impl FractionalStereoResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            dst_rate: dst_rate.max(8_000),
            slew_ppm: 0.0,
            phase: 0.0,
            prev_frame: None,
        }
    }

    pub fn set_source_rate(&mut self, src_rate: u32) {
        let clean = src_rate.max(8_000);
        if clean != self.src_rate {
            self.src_rate = clean;
            self.phase = 0.0;
            self.prev_frame = None;
        }
    }

    /// Adjusts resampling step within `±200 ppm` to slew slow audio/QPC clock drift smoothly.
    pub fn set_skew_ppm(&mut self, ppm: f64) {
        self.slew_ppm = ppm.clamp(-200.0, 200.0);
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_frame = None;
    }

    /// Resamples interleaved stereo `i16` frames (`len == frames * 2`) into `dst_rate` interleaved stereo `i16`.
    pub fn process_stereo_i16(&mut self, input: &[i16]) -> Vec<i16> {
        let in_frames = input.len() / 2;
        if in_frames == 0 {
            return Vec::new();
        }

        if self.src_rate == self.dst_rate && self.slew_ppm.abs() < 1e-6 {
            let last = (
                input[(in_frames - 1) * 2] as f32,
                input[(in_frames - 1) * 2 + 1] as f32,
            );
            self.prev_frame = Some(last);
            self.phase = 0.0;
            return input[..in_frames * 2].to_vec();
        }

        let step = ((self.src_rate as f64) / (self.dst_rate as f64)) * (1.0 + self.slew_ppm * 1e-6);
        let est_out = (((in_frames as f64) / step).ceil() as usize) + 4;
        let mut out = Vec::with_capacity(est_out * 2);

        let sample_at = |idx: isize| -> (f32, f32) {
            if idx < 0 {
                self.prev_frame
                    .unwrap_or((input[0] as f32, input[1] as f32))
            } else {
                let u = (idx as usize).min(in_frames - 1);
                (input[u * 2] as f32, input[u * 2 + 1] as f32)
            }
        };

        // `self.phase` can start in `[-1.0, 0.0)` when interpolating between previous block's final sample (`-1`) and `input[0]` (`0`),
        // or `>= 0.0`. Advance while the right neighbor `floor(phase) + 1 < in_frames` (or `phase < in_frames - 1`... wait:
        // when `floor(phase) == in_frames - 1` with `frac > 0`, we need the NEXT block's `input[0]` to interpolate accurately!).
        let limit = (in_frames as f64) - 1.0;
        if self.prev_frame.is_none() && self.phase < 0.0 {
            self.phase = 0.0;
        }

        while self.phase <= limit {
            let base_idx = self.phase.floor() as isize;
            let frac = (self.phase - (base_idx as f64)) as f32;
            let (l0, r0) = sample_at(base_idx);
            let (l1, r1) = sample_at(base_idx + 1);

            let l = (l0 + (l1 - l0) * frac).round().clamp(-32768.0, 32767.0) as i16;
            let r = (r0 + (r1 - r0) * frac).round().clamp(-32768.0, 32767.0) as i16;
            out.push(l);
            out.push(r);

            self.phase += step;
        }

        // Carry phase into next block relative to next block's index 0 (where `in_frames - 1` becomes `-1`):
        self.prev_frame = Some((
            input[(in_frames - 1) * 2] as f32,
            input[(in_frames - 1) * 2 + 1] as f32,
        ));
        self.phase -= in_frames as f64;

        out
    }
}

#[derive(Debug, Clone)]
pub struct AudioGridChunk {
    pub samples_i16: Vec<i16>,
    pub start_pts_hns: i64,
    pub duration_hns: i64,
}

/// Sample-accurate 48 kHz timeline grid that converts timestamped stereo PCM packets into
/// gapless, overlap-free, strictly monotonic 48 kHz audio chunks anchored to the video epoch origin.
#[derive(Debug, Clone)]
pub struct AudioSampleGrid {
    cumulative_frames: u64,
    initialized: bool,
    silence_frames_inserted: u64,
    overlap_frames_discarded: u64,
    overflow_frames_dropped: u64,
    rolling_skew_hns: f64,
}

impl Default for AudioSampleGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSampleGrid {
    pub fn new() -> Self {
        Self {
            cumulative_frames: 0,
            initialized: false,
            silence_frames_inserted: 0,
            overlap_frames_discarded: 0,
            overflow_frames_dropped: 0,
            rolling_skew_hns: 0.0,
        }
    }

    pub fn cumulative_frames(&self) -> u64 {
        self.cumulative_frames
    }

    pub fn next_pts_hns(&self) -> i64 {
        frames_to_hns(self.cumulative_frames)
    }

    pub fn silence_frames_inserted(&self) -> u64 {
        self.silence_frames_inserted
    }

    pub fn overlap_frames_discarded(&self) -> u64 {
        self.overlap_frames_discarded
    }

    pub fn overflow_frames_dropped(&self) -> u64 {
        self.overflow_frames_dropped
    }

    /// Estimated clock skew in parts-per-million (`±200 ppm` clamped) for `FractionalStereoResampler`.
    pub fn estimated_slew_ppm(&self) -> f64 {
        // Gentle proportional slew: 1 ms (10,000 hns) persistent drift -> 20 ppm adjustment.
        (self.rolling_skew_hns / 500.0).clamp(-200.0, 200.0)
    }

    /// Ingests a 48 kHz stereo `i16` packet whose start timestamp relative to the epoch video origin is `packet_epoch_pts_hns`
    /// (may be negative if packet straddles video start `0`).
    /// Never jumps PTS backward, fills uncovered gaps `> 30 ms` with exact silence once, and trims overlaps.
    pub fn push_48k_stereo(
        &mut self,
        samples_i16: &[i16],
        packet_epoch_pts_hns: i64,
        discontinuity_flag: bool,
    ) -> Vec<AudioGridChunk> {
        let mut in_frames = samples_i16.len() / 2;
        if in_frames == 0 {
            return Vec::new();
        }

        let mut start_idx = 0usize;
        let mut pkt_pts = packet_epoch_pts_hns;

        // Discard leading samples that precede the video epoch origin (`pts == 0`):
        if pkt_pts < 0 {
            let pre_frames = hns_to_frames((-pkt_pts) as u64) as usize;
            if pre_frames >= in_frames {
                return Vec::new();
            }
            start_idx = pre_frames;
            in_frames -= pre_frames;
            pkt_pts = 0;
        }

        // Bound single-chunk burst to <= 200 ms (`AUDIO_MAX_QUEUE_FRAMES`):
        if in_frames > AUDIO_MAX_QUEUE_FRAMES {
            let drop = in_frames - AUDIO_MAX_QUEUE_FRAMES;
            self.overflow_frames_dropped += drop as u64;
            in_frames = AUDIO_MAX_QUEUE_FRAMES;
        }

        let mut out_chunks = Vec::with_capacity(2);

        if !self.initialized {
            self.initialized = true;
            // If first valid audio arrives after video origin > 0, pad leading silence from 0 so audio starts aligned:
            if pkt_pts > 0 {
                let lead_frames =
                    (hns_to_frames(pkt_pts as u64) as usize).min(AUDIO_MAX_QUEUE_FRAMES * 5);
                if lead_frames > 0 {
                    self.silence_frames_inserted += lead_frames as u64;
                    out_chunks.push(self.emit_chunk(vec![0i16; lead_frames * 2]));
                }
            }
        } else {
            let expected_pts = self.next_pts_hns();
            let drift_hns = pkt_pts - expected_pts;

            if drift_hns > AUDIO_JITTER_TOLERANCE_HNS || (discontinuity_flag && drift_hns > 20_000)
            {
                // Uncovered forward gap > 30 ms (or flagged hardware discontinuity): fill exact uncovered sample positions once.
                let gap_frames =
                    (hns_to_frames(drift_hns as u64) as usize).min(AUDIO_GRID_RATE as usize * 5);
                if gap_frames > 0 {
                    self.silence_frames_inserted += gap_frames as u64;
                    out_chunks.push(self.emit_chunk(vec![0i16; gap_frames * 2]));
                }
                self.rolling_skew_hns = 0.0;
            } else if drift_hns < -AUDIO_JITTER_TOLERANCE_HNS {
                // Packet overlaps already-emitted sample positions beyond jitter tolerance: discard overlapping prefix!
                let overlap_frames = hns_to_frames((-drift_hns) as u64) as usize;
                if overlap_frames >= in_frames {
                    self.overlap_frames_discarded += in_frames as u64;
                    return out_chunks;
                }
                self.overlap_frames_discarded += overlap_frames as u64;
                start_idx += overlap_frames;
                in_frames -= overlap_frames;
                self.rolling_skew_hns = 0.0;
            } else {
                // Within ±30 ms jitter band: update slow clock-skew EWMA without inserting clicks/gaps.
                self.rolling_skew_hns = self.rolling_skew_hns * 0.92 + (drift_hns as f64) * 0.08;
            }
        }

        let slice = &samples_i16[start_idx * 2..(start_idx + in_frames) * 2];
        out_chunks.push(self.emit_chunk(slice.to_vec()));
        out_chunks
    }

    /// Synthesizes timed silence up to `target_epoch_pts_hns` when render audio is muted or idle.
    pub fn advance_silence_to(&mut self, target_epoch_pts_hns: i64) -> Option<AudioGridChunk> {
        if target_epoch_pts_hns <= 0 {
            return None;
        }
        self.initialized = true;
        let cur_pts = self.next_pts_hns();
        let needed_hns = target_epoch_pts_hns - cur_pts;
        if needed_hns < 100_000 {
            // Less than 10 ms behind: wait for next quantum
            return None;
        }
        let frames = (hns_to_frames(needed_hns as u64) as usize).min(AUDIO_MAX_QUEUE_FRAMES);
        if frames == 0 {
            return None;
        }
        self.silence_frames_inserted += frames as u64;
        Some(self.emit_chunk(vec![0i16; frames * 2]))
    }

    fn emit_chunk(&mut self, samples_i16: Vec<i16>) -> AudioGridChunk {
        let frames = (samples_i16.len() / 2) as u64;
        let start_pts_hns = frames_to_hns(self.cumulative_frames);
        self.cumulative_frames += frames;
        let end_pts_hns = frames_to_hns(self.cumulative_frames);
        let duration_hns = (end_pts_hns - start_pts_hns).max(1);
        AudioGridChunk {
            samples_i16,
            start_pts_hns,
            duration_hns,
        }
    }
}

#[inline]
pub fn frames_to_hns(frames_48k: u64) -> i64 {
    let hns = ((frames_48k as u128) * (HNS_PER_SEC as u128)) / (AUDIO_GRID_RATE as u128);
    hns.min(i64::MAX as u128) as i64
}

#[inline]
pub fn hns_to_frames(hns: u64) -> u64 {
    let f = ((hns as u128) * (AUDIO_GRID_RATE as u128)) / (HNS_PER_SEC as u128);
    f.min(u64::MAX as u128) as u64
}
