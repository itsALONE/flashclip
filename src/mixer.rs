use std::collections::VecDeque;

use crate::timeline::{
    AUDIO_GRID_RATE, AUDIO_JITTER_TOLERANCE_HNS, AUDIO_MAX_QUEUE_FRAMES, AudioGridChunk,
    frames_to_hns, hns_to_frames,
};

/// Soft-knee onset (`-1.50 dBFS` = `0.8414`); signals at or below this level pass with exact unity (`1.0`) gain.
pub const LIMITER_KNEE_START: f32 = 0.841_395_14;
/// Asymptotic hard peak ceiling (`-0.30 dBFS` = `0.96605`, ~`31,655` in `i16`) guaranteeing zero `i16` digital clipping.
pub const LIMITER_CEILING: f32 = 0.966_050_86;
/// Maximum holdback (`25 ms` = `1,200` frames at 48 kHz) before an idle or stalled audio source is padded with silence
/// so the surviving live stream (system/game or microphone) never stalls.
pub const LIVE_SOURCE_HOLD_FRAMES: u64 = 1_200;
/// Maximum per-track queued frames (`400 ms` = `19,200` stereo frames at 48 kHz).
const MAX_TRACK_BUFFER_FRAMES: usize = AUDIO_MAX_QUEUE_FRAMES * 2;

#[inline]
fn sanitize_sample_f32(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-16.0, 16.0)
    } else {
        0.0
    }
}

/// Converts raw interleaved `16-bit PCM` or `32-bit IEEE float` bytes (mono, stereo, or multi-channel)
/// into normalized interleaved stereo `f32` (`len == frames * 2`), mapping mono equally to `(L, R)`.
pub fn decode_raw_bytes_to_stereo_f32(
    raw: &[u8],
    frames: usize,
    bytes_per_frame: usize,
    channels: usize,
    is_float: bool,
) -> Vec<f32> {
    if frames == 0 || bytes_per_frame == 0 || channels == 0 {
        return Vec::new();
    }
    let usable_frames = frames.min(raw.len() / bytes_per_frame);
    let mut out = Vec::with_capacity(usable_frames * 2);

    for f in 0..usable_frames {
        let slice = &raw[f * bytes_per_frame..(f + 1) * bytes_per_frame];
        let (l, r) = if is_float {
            if slice.len() < 4 {
                (0.0, 0.0)
            } else {
                let s0 = sanitize_sample_f32(f32::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3],
                ]));
                let s1 = if channels >= 2 && slice.len() >= 8 {
                    sanitize_sample_f32(f32::from_le_bytes([
                        slice[4], slice[5], slice[6], slice[7],
                    ]))
                } else {
                    s0
                };
                (s0, s1)
            }
        } else if slice.len() < 2 {
            (0.0, 0.0)
        } else {
            let i0 = i16::from_le_bytes([slice[0], slice[1]]) as f32 / 32768.0;
            let i1 = if channels >= 2 && slice.len() >= 4 {
                i16::from_le_bytes([slice[2], slice[3]]) as f32 / 32768.0
            } else {
                i0
            };
            (i0, i1)
        };
        out.push(l);
        out.push(r);
    }

    out
}

/// Converts mono or stereo `i16` samples into normalized interleaved stereo `f32` (`[-1.0, 1.0)`).
pub fn pcm_i16_to_stereo_f32(samples: &[i16], channels: usize) -> Vec<f32> {
    if channels == 0 || samples.is_empty() {
        return Vec::new();
    }
    let frames = samples.len() / channels;
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let l = (samples[f * channels] as f32) / 32768.0;
        let r = if channels >= 2 {
            (samples[f * channels + 1] as f32) / 32768.0
        } else {
            l
        };
        out.push(l);
        out.push(r);
    }
    out
}

/// Continuous fractional float stereo resampler with sub-sample phase carry and `±200 ppm` clock-skew slew.
/// Preserves floating-point headroom prior to gain summing and peak limiting.
#[derive(Debug, Clone)]
pub struct FractionalFloatStereoResampler {
    src_rate: u32,
    dst_rate: u32,
    slew_ppm: f64,
    phase: f64,
    prev_frame: Option<(f32, f32)>,
}

impl FractionalFloatStereoResampler {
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

    pub fn set_skew_ppm(&mut self, ppm: f64) {
        self.slew_ppm = ppm.clamp(-200.0, 200.0);
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_frame = None;
    }

    /// Resamples interleaved stereo `f32` frames (`len == frames * 2`) to `dst_rate` interleaved stereo `f32`.
    pub fn process_stereo_f32(&mut self, input: &[f32]) -> Vec<f32> {
        let in_frames = input.len() / 2;
        if in_frames == 0 {
            return Vec::new();
        }

        if self.src_rate == self.dst_rate && self.slew_ppm.abs() < 1e-6 {
            let last = (
                sanitize_sample_f32(input[(in_frames - 1) * 2]),
                sanitize_sample_f32(input[(in_frames - 1) * 2 + 1]),
            );
            self.prev_frame = Some(last);
            self.phase = 0.0;
            return input[..in_frames * 2]
                .iter()
                .copied()
                .map(sanitize_sample_f32)
                .collect();
        }

        let step =
            ((self.src_rate as f64) / (self.dst_rate as f64)) * (1.0 + self.slew_ppm * 1e-6);
        let est_out = (((in_frames as f64) / step).ceil() as usize) + 4;
        let mut out = Vec::with_capacity(est_out * 2);

        let sample_at = |idx: isize| -> (f32, f32) {
            if idx < 0 {
                self.prev_frame.unwrap_or((
                    sanitize_sample_f32(input[0]),
                    sanitize_sample_f32(input[1]),
                ))
            } else {
                let u = (idx as usize).min(in_frames - 1);
                (
                    sanitize_sample_f32(input[u * 2]),
                    sanitize_sample_f32(input[u * 2 + 1]),
                )
            }
        };

        let limit = (in_frames as f64) - 1.0;
        if self.prev_frame.is_none() && self.phase < 0.0 {
            self.phase = 0.0;
        }

        while self.phase <= limit {
            let base_idx = self.phase.floor() as isize;
            let frac = (self.phase - (base_idx as f64)) as f32;
            let (l0, r0) = sample_at(base_idx);
            let (l1, r1) = sample_at(base_idx + 1);

            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            self.phase += step;
        }

        self.prev_frame = Some((
            sanitize_sample_f32(input[(in_frames - 1) * 2]),
            sanitize_sample_f32(input[(in_frames - 1) * 2 + 1]),
        ));
        self.phase -= in_frames as f64;
        out
    }
}

/// Stereo-linked instantaneous-attack, smooth-release $C^1$ soft-knee peak limiter.
/// - Bit-transparent (`gain == 1.0`) below `-1.50 dBFS` (`0.8414`).
/// - Smoothly compresses hot transients + multi-source sums below `-0.30 dBFS` (`0.96605`) with zero flat-top clipping.
#[derive(Debug, Clone)]
pub struct StereoSoftLimiter {
    envelope: f32,
    release_coeff: f32,
}

impl Default for StereoSoftLimiter {
    fn default() -> Self {
        Self::new(AUDIO_GRID_RATE)
    }
}

impl StereoSoftLimiter {
    pub fn new(sample_rate: u32) -> Self {
        // ~45 ms exponential release time constant:
        let sr = (sample_rate.max(8_000)) as f32;
        let release_coeff = (-1.0_f32 / (0.045 * sr)).exp();
        Self {
            envelope: 0.0,
            release_coeff,
        }
    }

    pub fn reset(&mut self) {
        self.envelope = 0.0;
    }

    #[inline]
    pub fn process_frame(&mut self, l_in: f32, r_in: f32) -> (f32, f32) {
        let l = sanitize_sample_f32(l_in);
        let r = sanitize_sample_f32(r_in);
        let peak = l.abs().max(r.abs());

        if peak >= self.envelope {
            // Instantaneous zero-overshoot attack:
            self.envelope = peak;
        } else {
            // Smooth exponential release:
            self.envelope = peak + (self.envelope - peak) * self.release_coeff;
        }

        let gain = if self.envelope <= LIMITER_KNEE_START || self.envelope <= 1e-9 {
            1.0
        } else {
            let headroom = LIMITER_CEILING - LIMITER_KNEE_START;
            let excess = self.envelope - LIMITER_KNEE_START;
            let compressed = LIMITER_KNEE_START + headroom * (excess / (excess + headroom));
            (compressed / self.envelope).clamp(0.0, 1.0)
        };

        (l * gain, r * gain)
    }

    #[inline]
    pub fn quantize_i16(sample_f32: f32) -> i16 {
        (sample_f32 * 32767.0).round().clamp(-32768.0, 32767.0) as i16
    }
}

/// Per-source 48 kHz timeline alignment queue with independent resampler, `±30 ms` jitter band,
/// `±200 ppm` clock-skew estimation, overlap trimming, and bounded buffer depth.
#[derive(Debug, Clone)]
struct SourceTimelineTrack {
    resampler: FractionalFloatStereoResampler,
    queue_start_frame: u64,
    /// Interleaved `(L, R)` stereo `f32` samples starting at `queue_start_frame`.
    samples_f32: VecDeque<f32>,
    initialized: bool,
    rolling_skew_hns: f64,
    silence_frames_inserted: u64,
    overlap_frames_discarded: u64,
    overflow_frames_dropped: u64,
}

impl SourceTimelineTrack {
    fn new(src_rate: u32) -> Self {
        Self {
            resampler: FractionalFloatStereoResampler::new(src_rate, AUDIO_GRID_RATE),
            queue_start_frame: 0,
            samples_f32: VecDeque::with_capacity(AUDIO_MAX_QUEUE_FRAMES * 2),
            initialized: false,
            rolling_skew_hns: 0.0,
            silence_frames_inserted: 0,
            overlap_frames_discarded: 0,
            overflow_frames_dropped: 0,
        }
    }

    fn set_source_rate(&mut self, src_rate: u32) {
        self.resampler.set_source_rate(src_rate);
    }

    fn reset_at_cursor(&mut self, cursor_frame: u64) {
        self.resampler.reset();
        self.samples_f32.clear();
        self.queue_start_frame = cursor_frame;
        self.initialized = false;
        self.rolling_skew_hns = 0.0;
    }

    #[inline]
    fn queued_frames(&self) -> usize {
        self.samples_f32.len() / 2
    }

    #[inline]
    fn queue_end_frame(&self) -> u64 {
        self.queue_start_frame + (self.queued_frames() as u64)
    }

    #[inline]
    fn estimated_slew_ppm(&self) -> f64 {
        (self.rolling_skew_hns / 500.0).clamp(-200.0, 200.0)
    }

    fn advance_cursor_to(&mut self, min_cursor_frame: u64) {
        if self.queue_start_frame < min_cursor_frame {
            let stale_frames = (min_cursor_frame - self.queue_start_frame) as usize;
            let drop_samples = (stale_frames * 2).min(self.samples_f32.len());
            self.samples_f32.drain(..drop_samples);
            self.queue_start_frame = min_cursor_frame;
        }
    }

    fn pad_silence_to_frame(&mut self, target_end_frame: u64, min_cursor_frame: u64) {
        self.advance_cursor_to(min_cursor_frame);
        self.initialized = true;
        let cur_end = self.queue_end_frame();
        if target_end_frame <= cur_end {
            return;
        }
        let room = MAX_TRACK_BUFFER_FRAMES.saturating_sub(self.queued_frames());
        let add_frames = ((target_end_frame - cur_end) as usize).min(room);
        if add_frames > 0 {
            self.silence_frames_inserted += add_frames as u64;
            self.samples_f32
                .resize(self.samples_f32.len() + add_frames * 2, 0.0);
        }
    }

    fn push_stereo_f32(
        &mut self,
        raw_stereo_f32: &[f32],
        packet_rel_pts_hns: i64,
        discontinuity_flag: bool,
        mix_cursor_frame: u64,
    ) {
        if raw_stereo_f32.len() < 2 {
            return;
        }

        self.advance_cursor_to(mix_cursor_frame);
        self.resampler.set_skew_ppm(self.estimated_slew_ppm());
        let samples_48k = self.resampler.process_stereo_f32(raw_stereo_f32);
        let mut in_frames = samples_48k.len() / 2;
        if in_frames == 0 {
            return;
        }

        let mut start_idx = 0usize;
        let mut pkt_pts = packet_rel_pts_hns;

        // Discard pre-origin frames (< 0 relative to epoch video origin):
        if pkt_pts < 0 {
            let pre_frames = hns_to_frames((-pkt_pts) as u64) as usize;
            if pre_frames >= in_frames {
                return;
            }
            start_idx = pre_frames;
            in_frames -= pre_frames;
            pkt_pts = 0;
        }

        if in_frames > AUDIO_MAX_QUEUE_FRAMES {
            let drop = in_frames - AUDIO_MAX_QUEUE_FRAMES;
            self.overflow_frames_dropped += drop as u64;
            in_frames = AUDIO_MAX_QUEUE_FRAMES;
        }

        let cursor_pts = frames_to_hns(mix_cursor_frame);

        if !self.initialized {
            self.initialized = true;
            self.queue_start_frame = mix_cursor_frame;
            if pkt_pts > cursor_pts {
                let lead_frames = (hns_to_frames((pkt_pts - cursor_pts) as u64) as usize)
                    .min(MAX_TRACK_BUFFER_FRAMES.saturating_sub(in_frames));
                if lead_frames > 0 {
                    self.silence_frames_inserted += lead_frames as u64;
                    self.samples_f32.resize(lead_frames * 2, 0.0);
                }
            } else if pkt_pts < cursor_pts {
                let late_frames = hns_to_frames((cursor_pts - pkt_pts) as u64) as usize;
                if late_frames >= in_frames {
                    self.overlap_frames_discarded += in_frames as u64;
                    return;
                }
                self.overlap_frames_discarded += late_frames as u64;
                start_idx += late_frames;
                in_frames -= late_frames;
            }
        } else {
            let expected_pts = frames_to_hns(self.queue_end_frame());
            let drift_hns = pkt_pts - expected_pts;

            if drift_hns > AUDIO_JITTER_TOLERANCE_HNS
                || (discontinuity_flag && drift_hns > 20_000)
            {
                let gap_frames = (hns_to_frames(drift_hns as u64) as usize)
                    .min(MAX_TRACK_BUFFER_FRAMES.saturating_sub(self.queued_frames()));
                if gap_frames > 0 {
                    self.silence_frames_inserted += gap_frames as u64;
                    self.samples_f32
                        .resize(self.samples_f32.len() + gap_frames * 2, 0.0);
                }
                self.rolling_skew_hns = 0.0;
            } else if drift_hns < -AUDIO_JITTER_TOLERANCE_HNS {
                let overlap_frames = hns_to_frames((-drift_hns) as u64) as usize;
                if overlap_frames >= in_frames {
                    self.overlap_frames_discarded += in_frames as u64;
                    return;
                }
                self.overlap_frames_discarded += overlap_frames as u64;
                start_idx += overlap_frames;
                in_frames -= overlap_frames;
                self.rolling_skew_hns = 0.0;
            } else {
                self.rolling_skew_hns = self.rolling_skew_hns * 0.92 + (drift_hns as f64) * 0.08;
            }
        }

        let room = MAX_TRACK_BUFFER_FRAMES.saturating_sub(self.queued_frames());
        if in_frames > room {
            self.overflow_frames_dropped += (in_frames - room) as u64;
            in_frames = room;
        }
        if in_frames > 0 {
            let slice = &samples_48k[start_idx * 2..(start_idx + in_frames) * 2];
            self.samples_f32.extend(slice.iter().copied());
        }
    }

    #[inline]
    fn pop_frame_or_zero(&mut self, expected_frame: u64) -> (f32, f32) {
        if self.queue_start_frame < expected_frame {
            self.advance_cursor_to(expected_frame);
        }
        if self.queue_start_frame == expected_frame && self.samples_f32.len() >= 2 {
            let l = self.samples_f32.pop_front().unwrap_or(0.0);
            let r = self.samples_f32.pop_front().unwrap_or(0.0);
            self.queue_start_frame += 1;
            (l, r)
        } else {
            if self.samples_f32.is_empty() {
                self.queue_start_frame = expected_frame + 1;
            }
            (0.0, 0.0)
        }
    }
}

/// Real-time dual-source (`System/Game` + `Microphone`) 48 kHz float audio mixer:
/// - Resamples and slews each source independently on a shared 48 kHz epoch clock.
/// - Applies independent `system_gain` and `mic_gain`, instant mute purging, soft-knee peak limiting,
///   and single-pass `i16` quantization for the Media Foundation AAC encoder.
/// - Guarantees that microphone silence, denial, mute, or unplug NEVER stalls system/game audio (and vice versa).
#[derive(Debug, Clone)]
pub struct RealTimeAudioMixer {
    system_track: SourceTimelineTrack,
    mic_track: SourceTimelineTrack,
    limiter: StereoSoftLimiter,
    mix_cursor_frames: u64,
    system_gain: f32,
    mic_gain: f32,
    mic_muted: bool,
}

impl RealTimeAudioMixer {
    pub fn new(
        system_src_rate: u32,
        mic_src_rate: u32,
        system_gain: f32,
        mic_gain: f32,
        mic_muted: bool,
    ) -> Self {
        Self {
            system_track: SourceTimelineTrack::new(system_src_rate),
            mic_track: SourceTimelineTrack::new(mic_src_rate),
            limiter: StereoSoftLimiter::new(AUDIO_GRID_RATE),
            mix_cursor_frames: 0,
            system_gain: system_gain.clamp(0.0, 4.0),
            mic_gain: mic_gain.clamp(0.0, 4.0),
            mic_muted,
        }
    }

    pub fn cumulative_frames(&self) -> u64 {
        self.mix_cursor_frames
    }

    pub fn next_pts_hns(&self) -> i64 {
        frames_to_hns(self.mix_cursor_frames)
    }

    pub fn system_gain(&self) -> f32 {
        self.system_gain
    }

    pub fn mic_gain(&self) -> f32 {
        self.mic_gain
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted
    }

    pub fn set_system_source_rate(&mut self, rate: u32) {
        self.system_track.set_source_rate(rate);
    }

    pub fn set_mic_source_rate(&mut self, rate: u32) {
        self.mic_track.set_source_rate(rate);
    }

    /// Live gain & mute update without restarting the capture epoch.
    /// When `mic_muted` transitions to `true`, immediately purges any queued unmixed mic frames so pre-mute voice never leaks!
    pub fn update_mix_params(&mut self, system_gain: f32, mic_gain: f32, mic_muted: bool) {
        self.system_gain = system_gain.clamp(0.0, 4.0);
        self.mic_gain = mic_gain.clamp(0.0, 4.0);
        if mic_muted != self.mic_muted {
            self.mic_track.reset_at_cursor(self.mix_cursor_frames);
        }
        self.mic_muted = mic_muted;
    }

    /// Resets only the microphone track (used on mic disconnect or reconnect without disturbing system/game audio!).
    pub fn reset_mic_track(&mut self, new_mic_rate: u32) {
        self.mic_track.reset_at_cursor(self.mix_cursor_frames);
        self.mic_track.set_source_rate(new_mic_rate);
    }

    pub fn push_system_stereo_f32(
        &mut self,
        stereo_f32: &[f32],
        packet_rel_pts_hns: i64,
        discontinuity: bool,
    ) {
        self.system_track.push_stereo_f32(
            stereo_f32,
            packet_rel_pts_hns,
            discontinuity,
            self.mix_cursor_frames,
        );
    }

    pub fn push_mic_stereo_f32(
        &mut self,
        stereo_f32: &[f32],
        packet_rel_pts_hns: i64,
        discontinuity: bool,
    ) {
        if self.mic_muted {
            return;
        }
        self.mic_track.push_stereo_f32(
            stereo_f32,
            packet_rel_pts_hns,
            discontinuity,
            self.mix_cursor_frames,
        );
    }

    /// Pulls ready, sample-aligned 48 kHz mixed `i16` chunks up to `now_rel_pts_hns`:
    /// - When both `system_active` and `mic_active && !mic_muted` are running, mixes overlapping frames immediately
    ///   and pads either source with silence if it lags `> 25 ms` behind `now_rel_pts_hns` so neither source can ever stall the other.
    /// - When only one source is active, emits that source's frames immediately (and pads idle gaps `> 25 ms`).
    /// - When both sources are muted/inactive, emits timed silence up to `now_rel_pts_hns`.
    pub fn drain_ready_chunks(
        &mut self,
        now_rel_pts_hns: i64,
        system_active: bool,
        mic_active: bool,
    ) -> Vec<AudioGridChunk> {
        let effective_mic_active = mic_active && !self.mic_muted;
        let now_frames = if now_rel_pts_hns > 0 {
            hns_to_frames(now_rel_pts_hns as u64)
        } else {
            0
        };
        let stall_floor_frame = now_frames.saturating_sub(LIVE_SOURCE_HOLD_FRAMES);

        self.system_track.advance_cursor_to(self.mix_cursor_frames);
        self.mic_track.advance_cursor_to(self.mix_cursor_frames);

        if system_active && self.system_track.queue_end_frame() < stall_floor_frame {
            self.system_track
                .pad_silence_to_frame(stall_floor_frame, self.mix_cursor_frames);
        }
        if effective_mic_active && self.mic_track.queue_end_frame() < stall_floor_frame {
            self.mic_track
                .pad_silence_to_frame(stall_floor_frame, self.mix_cursor_frames);
        }

        let target_end_frame = match (system_active, effective_mic_active) {
            (true, true) => self
                .system_track
                .queue_end_frame()
                .min(self.mic_track.queue_end_frame()),
            (true, false) => self.system_track.queue_end_frame(),
            (false, true) => self.mic_track.queue_end_frame(),
            (false, false) => {
                // Both sources muted/unavailable: synthesize timed silence when >= 10 ms (480 frames) behind wall-clock.
                if now_frames >= self.mix_cursor_frames + 480 {
                    self.mix_cursor_frames
                        + (now_frames - self.mix_cursor_frames).min(AUDIO_MAX_QUEUE_FRAMES as u64)
                } else {
                    self.mix_cursor_frames
                }
            }
        };

        if target_end_frame <= self.mix_cursor_frames {
            return Vec::new();
        }

        let mut out_chunks = Vec::new();
        while self.mix_cursor_frames < target_end_frame {
            let chunk_frames = ((target_end_frame - self.mix_cursor_frames) as usize)
                .min(AUDIO_MAX_QUEUE_FRAMES);
            let mut pcm_i16 = Vec::with_capacity(chunk_frames * 2);

            let sys_g = if system_active { self.system_gain } else { 0.0 };
            let mic_g = if effective_mic_active {
                self.mic_gain
            } else {
                0.0
            };

            for offset in 0..chunk_frames {
                let frame_idx = self.mix_cursor_frames + (offset as u64);
                let (sl, sr) = if system_active {
                    self.system_track.pop_frame_or_zero(frame_idx)
                } else {
                    (0.0, 0.0)
                };
                let (ml, mr) = if effective_mic_active {
                    self.mic_track.pop_frame_or_zero(frame_idx)
                } else {
                    (0.0, 0.0)
                };

                let sum_l = sl * sys_g + ml * mic_g;
                let sum_r = sr * sys_g + mr * mic_g;
                let (lim_l, lim_r) = self.limiter.process_frame(sum_l, sum_r);
                pcm_i16.push(StereoSoftLimiter::quantize_i16(lim_l));
                pcm_i16.push(StereoSoftLimiter::quantize_i16(lim_r));
            }

            let start_pts_hns = frames_to_hns(self.mix_cursor_frames);
            self.mix_cursor_frames += chunk_frames as u64;
            let end_pts_hns = frames_to_hns(self.mix_cursor_frames);
            let duration_hns = (end_pts_hns - start_pts_hns).max(1);

            out_chunks.push(AudioGridChunk {
                samples_i16: pcm_i16,
                start_pts_hns,
                duration_hns,
            });
        }

        out_chunks
    }
}
