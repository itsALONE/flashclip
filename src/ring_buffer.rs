use std::collections::VecDeque;
use std::sync::Arc;

/// 1 second = 10,000,000 Media Foundation 100-nanosecond (hns) ticks.
pub const HNS_PER_SEC: i64 = 10_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_bps: u32,
    /// H.264 Annex-B SPS/PPS sequence header (MF_MT_MPEG_SEQUENCE_HEADER).
    pub sequence_header: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u32,
    /// AAC MF_MT_USER_DATA (HEAACWAVEINFO + AudioSpecificConfig).
    pub user_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// Immutable ref-counted payload so snapshotting 90 MB takes microseconds with zero heap copies.
    pub data: Arc<[u8]>,
    /// Presentation timestamp in 100-ns units (monotonic from encoder start).
    pub pts_hns: i64,
    /// Frame/packet duration in 100-ns units.
    pub duration_hns: i64,
    /// True for IDR / CleanPoint keyframes (for video) or all AAC frames (for audio).
    pub is_keyframe: bool,
}

impl EncodedPacket {
    pub fn end_pts_hns(&self) -> i64 {
        self.pts_hns.saturating_add(self.duration_hns.max(1))
    }
}

#[derive(Debug, Clone)]
pub struct GopSegment {
    pub start_pts_hns: i64,
    pub end_pts_hns: i64,
    pub byte_size: usize,
    pub packets: Vec<EncodedPacket>,
}

impl GopSegment {
    fn new_from_keyframe(pkt: EncodedPacket) -> Self {
        debug_assert!(pkt.is_keyframe);
        let start = pkt.pts_hns;
        let end = pkt.end_pts_hns();
        let size = pkt.data.len();
        Self {
            start_pts_hns: start,
            end_pts_hns: end,
            byte_size: size,
            packets: vec![pkt],
        }
    }

    fn push_delta(&mut self, pkt: EncodedPacket) {
        self.end_pts_hns = self.end_pts_hns.max(pkt.end_pts_hns());
        self.byte_size += pkt.data.len();
        self.packets.push(pkt);
    }
}

#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub video_config: VideoCodecConfig,
    pub audio_config: Option<AudioCodecConfig>,
    /// Video packets starting guaranteed on an IDR keyframe, normalized so first PTS == 0.
    pub video_packets: Vec<EncodedPacket>,
    /// Audio packets synchronized to the video window, normalized to the same base PTS >= 0.
    pub audio_packets: Vec<EncodedPacket>,
    pub duration_secs: f64,
    pub total_bytes: usize,
}

/// Pure-Rust in-memory GOP-aligned circular buffer for encoded H.264 + AAC packets.
pub struct ReplayRingBuffer {
    segments: VecDeque<GopSegment>,
    audio_packets: VecDeque<EncodedPacket>,
    max_duration_hns: i64,
    max_ram_bytes: usize,
    video_bytes: usize,
    audio_bytes: usize,
    video_config: Option<VideoCodecConfig>,
    audio_config: Option<AudioCodecConfig>,
    paused: bool,
}

impl ReplayRingBuffer {
    pub fn new(max_duration_secs: u32, max_ram_bytes: usize) -> Self {
        Self {
            segments: VecDeque::with_capacity(128),
            audio_packets: VecDeque::with_capacity(4096),
            max_duration_hns: (max_duration_secs.max(1) as i64) * HNS_PER_SEC,
            max_ram_bytes: max_ram_bytes.max(1024 * 1024),
            video_bytes: 0,
            audio_bytes: 0,
            video_config: None,
            audio_config: None,
            paused: false,
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_limits(&mut self, max_duration_secs: u32, max_ram_bytes: usize) {
        self.max_duration_hns = (max_duration_secs.max(1) as i64) * HNS_PER_SEC;
        self.max_ram_bytes = max_ram_bytes.max(1024 * 1024);
        self.evict_if_needed();
    }

    pub fn set_max_duration_secs(&mut self, max_duration_secs: u32) {
        self.max_duration_hns = (max_duration_secs.max(1) as i64) * HNS_PER_SEC;
        self.evict_if_needed();
    }

    pub fn max_duration_secs(&self) -> u32 {
        (self.max_duration_hns / HNS_PER_SEC) as u32
    }

    pub fn set_video_config(&mut self, cfg: VideoCodecConfig) {
        let dimensions_changed = self
            .video_config
            .as_ref()
            .is_some_and(|prev| prev.width != cfg.width || prev.height != cfg.height);
        if dimensions_changed {
            self.clear_packets();
        }
        self.video_config = Some(cfg);
    }

    pub fn update_sequence_header(&mut self, seq_hdr: Vec<u8>) {
        if seq_hdr.is_empty() {
            return;
        }
        if let Some(cfg) = &mut self.video_config {
            cfg.sequence_header = seq_hdr;
        }
    }

    pub fn set_audio_config(&mut self, cfg: AudioCodecConfig) {
        self.audio_config = Some(cfg);
    }

    pub fn clear_packets(&mut self) {
        self.segments.clear();
        self.audio_packets.clear();
        self.video_bytes = 0;
        self.audio_bytes = 0;
    }

    pub fn total_bytes(&self) -> usize {
        self.video_bytes + self.audio_bytes
    }

    pub fn gop_count(&self) -> usize {
        self.segments.len()
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        match (self.segments.front(), self.segments.back()) {
            (Some(first), Some(last)) => {
                ((last.end_pts_hns - first.start_pts_hns).max(0) as f64) / (HNS_PER_SEC as f64)
            }
            _ => 0.0,
        }
    }

    /// Inserts an encoded H.264 packet, starting a new GOP segment on IDR keyframes
    /// and discarding any leading non-keyframe packets if the buffer is currently empty.
    pub fn push_video_packet(&mut self, pkt: EncodedPacket) {
        if self.paused {
            return;
        }

        // Single packet exceeding the entire RAM cap cannot fit safely.
        if pkt.data.len() > self.max_ram_bytes {
            return;
        }

        if pkt.is_keyframe {
            self.video_bytes += pkt.data.len();
            self.segments.push_back(GopSegment::new_from_keyframe(pkt));
        } else if let Some(active_gop) = self.segments.back_mut() {
            self.video_bytes += pkt.data.len();
            active_gop.push_delta(pkt);
        } else {
            // Drop orphan P/B-frame arriving before our first IDR keyframe.
            return;
        }

        self.evict_if_needed();
    }

    /// Inserts an encoded AAC audio packet and keeps audio trimmed to the active video window.
    pub fn push_audio_packet(&mut self, pkt: EncodedPacket) {
        if self.paused {
            return;
        }
        if pkt.data.len() > self.max_ram_bytes / 2 {
            return;
        }

        self.audio_bytes += pkt.data.len();
        self.audio_packets.push_back(pkt);
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        // 1. Duration-based GOP eviction:
        // Pop the oldest full GOP whenever the REMAINING GOPs after it already span >= max_duration_hns,
        // OR when the oldest GOP ends entirely before (latest_end - max_duration_hns).
        if let Some(latest_end) = self.segments.back().map(|g| g.end_pts_hns) {
            let cutoff_pts = latest_end - self.max_duration_hns;
            while self.segments.len() > 1 {
                let should_evict = self
                    .segments
                    .front()
                    .is_some_and(|oldest| oldest.end_pts_hns <= cutoff_pts);
                if should_evict {
                    if let Some(removed) = self.segments.pop_front() {
                        self.video_bytes = self.video_bytes.saturating_sub(removed.byte_size);
                    }
                } else {
                    break;
                }
            }
        }

        // 2. RAM-cap GOP eviction:
        // Evict whole oldest GOP segments (and their preceding audio) until total_bytes <= max_ram_bytes.
        // Note: if even a single active GOP exceeds max_ram_bytes (e.g. runaway GOP without keyframes),
        // wait until at least 1 newer keyframe exists unless video+audio > max_ram_bytes with 1 GOP.
        while self.total_bytes() > self.max_ram_bytes && self.segments.len() > 1 {
            if let Some(removed) = self.segments.pop_front() {
                self.video_bytes = self.video_bytes.saturating_sub(removed.byte_size);
            }
            self.trim_audio_to_oldest_gop();
        }

        // Guard against an abnormally long single GOP exceeding max_ram_bytes by >10%:
        if self.total_bytes() > self.max_ram_bytes && self.segments.len() == 1 {
            self.trim_audio_to_oldest_gop();
            if self.total_bytes() > self.max_ram_bytes {
                // Drop the oversized single GOP so future keyframes stay within budget.
                self.clear_packets();
                return;
            }
        }

        // 3. Synchronize audio queue to oldest surviving video GOP (or cap audio-only queue).
        self.trim_audio_to_oldest_gop();
    }

    fn trim_audio_to_oldest_gop(&mut self) {
        if let Some(oldest_video_pts) = self.segments.front().map(|g| g.start_pts_hns) {
            while let Some(front_audio) = self.audio_packets.front() {
                if front_audio.end_pts_hns() <= oldest_video_pts {
                    let removed = self.audio_packets.pop_front().unwrap();
                    self.audio_bytes = self.audio_bytes.saturating_sub(removed.data.len());
                } else {
                    break;
                }
            }
        } else if let Some(latest_audio_end) = self.audio_packets.back().map(|p| p.end_pts_hns()) {
            let cutoff = latest_audio_end - self.max_duration_hns;
            let audio_ram_cap = self.max_ram_bytes / 8;
            while self.audio_packets.len() > 1 {
                let too_old = self
                    .audio_packets
                    .front()
                    .is_some_and(|p| p.end_pts_hns() <= cutoff);
                if too_old || self.audio_bytes > audio_ram_cap {
                    let removed = self.audio_packets.pop_front().unwrap();
                    self.audio_bytes = self.audio_bytes.saturating_sub(removed.data.len());
                } else {
                    break;
                }
            }
        }
    }

    /// Takes an instant zero-copy snapshot (cloning `Arc<[u8]>` handles) with 0-based normalized timestamps.
    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        let video_config = self.video_config.clone()?;
        let first_gop = self.segments.front()?;
        let last_gop = self.segments.back()?;

        let base_pts = first_gop.start_pts_hns;
        let end_pts = last_gop.end_pts_hns;
        if end_pts <= base_pts {
            return None;
        }

        let total_video_pkts: usize = self.segments.iter().map(|g| g.packets.len()).sum();
        if total_video_pkts == 0 {
            return None;
        }

        let mut video_packets = Vec::with_capacity(total_video_pkts);
        let mut total_bytes = 0usize;

        for gop in &self.segments {
            for pkt in &gop.packets {
                total_bytes += pkt.data.len();
                video_packets.push(EncodedPacket {
                    data: Arc::clone(&pkt.data),
                    pts_hns: (pkt.pts_hns - base_pts).max(0),
                    duration_hns: pkt.duration_hns.max(1),
                    is_keyframe: pkt.is_keyframe,
                });
            }
        }

        // Guarantee first video packet is a keyframe.
        debug_assert!(video_packets[0].is_keyframe);

        let mut audio_packets = Vec::with_capacity(self.audio_packets.len());
        if self.audio_config.is_some() {
            for pkt in &self.audio_packets {
                if pkt.end_pts_hns() > base_pts && pkt.pts_hns < end_pts {
                    total_bytes += pkt.data.len();
                    let norm_pts = (pkt.pts_hns - base_pts).max(0);
                    audio_packets.push(EncodedPacket {
                        data: Arc::clone(&pkt.data),
                        pts_hns: norm_pts,
                        duration_hns: pkt.duration_hns.max(1),
                        is_keyframe: true,
                    });
                }
            }
        }

        let duration_secs = ((end_pts - base_pts) as f64) / (HNS_PER_SEC as f64);

        Some(ReplaySnapshot {
            video_config,
            audio_config: self.audio_config.clone(),
            video_packets,
            audio_packets,
            duration_secs,
            total_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_video_cfg() -> VideoCodecConfig {
        VideoCodecConfig {
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            bitrate_bps: 14_000_000,
            sequence_header: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xCE],
        }
    }

    fn dummy_audio_cfg() -> AudioCodecConfig {
        AudioCodecConfig {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            avg_bytes_per_sec: 20_000,
            block_align: 1,
            user_data: vec![0; 14],
        }
    }

    fn make_pkt(size: usize, pts_sec: f64, dur_sec: f64, keyframe: bool) -> EncodedPacket {
        EncodedPacket {
            data: Arc::from(vec![0xABu8; size]),
            pts_hns: (pts_sec * HNS_PER_SEC as f64).round() as i64,
            duration_hns: (dur_sec * HNS_PER_SEC as f64).round() as i64,
            is_keyframe: keyframe,
        }
    }

    #[test]
    fn test_orphan_delta_frames_dropped_until_first_keyframe() {
        let mut rb = ReplayRingBuffer::new(45, 90 * 1024 * 1024);
        rb.set_video_config(dummy_video_cfg());

        // Push 3 delta frames before any keyframe arrives:
        rb.push_video_packet(make_pkt(1024, 0.0, 0.016, false));
        rb.push_video_packet(make_pkt(1024, 0.016, 0.016, false));
        assert_eq!(rb.gop_count(), 0);
        assert!(rb.snapshot().is_none());

        // Push keyframe at t = 1.0s + delta at t = 1.5s:
        rb.push_video_packet(make_pkt(4096, 1.0, 0.5, true));
        rb.push_video_packet(make_pkt(2048, 1.5, 0.5, false));

        let snap = rb.snapshot().expect("snapshot should exist");
        assert_eq!(snap.video_packets.len(), 2);
        assert!(snap.video_packets[0].is_keyframe);
        assert_eq!(snap.video_packets[0].pts_hns, 0);
        assert_eq!(snap.video_packets[1].pts_hns, 5_000_000);
        assert!((snap.duration_secs - 1.0).abs() < 1e-3);
    }

    #[test]
    fn test_gop_aligned_duration_eviction_and_live_resize() {
        let mut rb = ReplayRingBuffer::new(45, 90 * 1024 * 1024);
        rb.set_video_config(dummy_video_cfg());
        rb.set_audio_config(dummy_audio_cfg());

        // Simulate 70 seconds of 1-second GOPs (keyframe + 1 delta frame per second) plus audio:
        for sec in 0..70 {
            let t = sec as f64;
            rb.push_video_packet(make_pkt(10_000, t, 0.5, true));
            rb.push_video_packet(make_pkt(5_000, t + 0.5, 0.5, false));
            rb.push_audio_packet(make_pkt(1_000, t, 0.5, true));
            rb.push_audio_packet(make_pkt(1_000, t + 0.5, 0.5, true));
        }

        // With 45s window and latest_end = 70s, cutoff = 25s -> GOPs 0..25 evicted, 45 GOPs remain (25..70s).
        assert_eq!(rb.gop_count(), 45);
        let snap45 = rb.snapshot().unwrap();
        assert!(snap45.video_packets[0].is_keyframe);
        assert_eq!(snap45.video_packets[0].pts_hns, 0);
        assert!((snap45.duration_secs - 45.0).abs() < 0.01);
        assert_eq!(snap45.audio_packets.len(), 90);
        assert_eq!(snap45.audio_packets[0].pts_hns, 0);

        // Resize dynamically from tray menu to 30s:
        rb.set_max_duration_secs(30);
        assert_eq!(rb.gop_count(), 30);
        let snap30 = rb.snapshot().unwrap();
        assert!(snap30.video_packets[0].is_keyframe);
        assert!((snap30.duration_secs - 30.0).abs() < 0.01);
        assert_eq!(snap30.audio_packets.len(), 60);
    }

    #[test]
    fn test_gop_aligned_ram_cap_eviction() {
        // Set strict 10 MB RAM cap with 60s window, push 25 GOPs of 1 MB each (25 MB total):
        let max_ram = 10 * 1024 * 1024;
        let mut rb = ReplayRingBuffer::new(60, max_ram);
        rb.set_video_config(dummy_video_cfg());
        rb.set_audio_config(dummy_audio_cfg());

        for sec in 0..25 {
            let t = sec as f64;
            rb.push_video_packet(make_pkt(600 * 1024, t, 0.5, true));
            rb.push_video_packet(make_pkt(400 * 1024, t + 0.5, 0.5, false));
            rb.push_audio_packet(make_pkt(24 * 1024, t, 1.0, true));
        }

        assert!(
            rb.total_bytes() <= max_ram,
            "Ring buffer exceeded RAM cap: {} > {}",
            rb.total_bytes(),
            max_ram
        );
        let snap = rb.snapshot().unwrap();
        assert!(snap.video_packets[0].is_keyframe);
        assert!(snap.total_bytes <= max_ram);
    }
}
