use std::collections::VecDeque;
use std::sync::Arc;

use crate::budget::{BOOKKEEPING_BYTES_PER_PACKET, BudgetTracker, ChargeLease};

/// 1 second = 10,000,000 Media Foundation 100-nanosecond (hns) ticks.
pub const HNS_PER_SEC: i64 = 10_000_000;
/// Maximum open single-GOP duration (4 seconds) before declaring a runaway keyframe-starved GOP and dropping it.
pub const MAX_SINGLE_GOP_DURATION_HNS: i64 = 4 * HNS_PER_SEC;
/// Maximum tolerated audio lag behind video (200 ms) before video eviction proceeds without waiting for audio.
pub const MAX_AUDIO_LAG_HNS: i64 = 2_000_000;
/// Number of AAC packets (~21.33 ms each) grouped into each sealed `Arc<SealedAudioBlock>` (~1.0 second per block).
const AUDIO_BLOCK_PACKET_COUNT: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_bps: u32,
    /// H.264 Annex-B SPS/PPS sequence header (`MF_MT_MPEG_SEQUENCE_HEADER`).
    pub sequence_header: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u32,
    /// AAC `MF_MT_USER_DATA` (`HEAACWAVEINFO` + `AudioSpecificConfig`).
    pub user_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Arc<[u8]>,
    pub pts_hns: i64,
    pub duration_hns: i64,
    pub is_keyframe: bool,
}

impl EncodedPacket {
    #[inline]
    pub fn end_pts_hns(&self) -> i64 {
        self.pts_hns.saturating_add(self.duration_hns.max(1))
    }

    #[inline]
    pub fn charge_size(&self) -> usize {
        self.data
            .len()
            .saturating_add(BOOKKEEPING_BYTES_PER_PACKET as usize)
    }
}

#[inline]
fn combine_privacy_revisions(existing: Option<u64>, candidate: u64) -> Option<u64> {
    match existing {
        None => Some(candidate),
        Some(prev) => {
            if prev == 0 || candidate == 0 {
                Some(0)
            } else {
                Some(prev.min(candidate))
            }
        }
    }
}

/// Packet paired with a shared `Arc<ChargeLease>` and the `privacy_revision` active when it was recorded,
/// so live ring blocks, open tails, and detached snapshots charge `BudgetTracker` **strictly once**
/// and preserve exact per-packet privacy provenance.
#[derive(Debug, Clone)]
pub struct LeasedPacket {
    pub pkt: EncodedPacket,
    pub privacy_revision: u64,
    lease: Arc<ChargeLease>,
}

impl LeasedPacket {
    fn new(pkt: EncodedPacket, lease: ChargeLease, privacy_revision: u64) -> Self {
        Self {
            pkt,
            privacy_revision,
            lease: Arc::new(lease),
        }
    }

    pub fn charged_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// Immutable sealed GOP block shared via `Arc<SealedGopSegment>` between the live ring and snapshots.
/// Cloning an `Arc<SealedGopSegment>` under the ring mutex is `O(1)` (zero packet cloning!), and dropping it
/// during streaming MP4 muxing immediately frees its `ChargeLease` if already evicted from the live ring.
#[derive(Debug)]
pub struct SealedGopSegment {
    pub epoch: u64,
    pub privacy_revision: u64,
    pub game_name: Arc<str>,
    pub start_pts_hns: i64,
    pub end_pts_hns: i64,
    pub payload_bytes: usize,
    pub charged_bytes: usize,
    pub packets: Vec<LeasedPacket>,
}

/// Mutable in-progress GOP currently accumulating delta frames after an IDR keyframe.
#[derive(Debug)]
struct OpenGopSegment {
    epoch: u64,
    privacy_revision: u64,
    game_name: Arc<str>,
    start_pts_hns: i64,
    end_pts_hns: i64,
    payload_bytes: usize,
    charged_bytes: usize,
    packets: Vec<LeasedPacket>,
}

impl OpenGopSegment {
    fn new(epoch: u64, game_name: Arc<str>, keyframe: LeasedPacket) -> Self {
        debug_assert!(keyframe.pkt.is_keyframe);
        let start = keyframe.pkt.pts_hns;
        let end = keyframe.pkt.end_pts_hns();
        let payload = keyframe.pkt.data.len();
        let charged = keyframe.charged_bytes();
        let priv_rev = keyframe.privacy_revision;
        Self {
            epoch,
            privacy_revision: priv_rev,
            game_name,
            start_pts_hns: start,
            end_pts_hns: end,
            payload_bytes: payload,
            charged_bytes: charged,
            packets: vec![keyframe],
        }
    }

    fn push_delta(&mut self, delta: LeasedPacket) {
        self.privacy_revision =
            combine_privacy_revisions(Some(self.privacy_revision), delta.privacy_revision)
                .unwrap_or(0);
        self.end_pts_hns = self.end_pts_hns.max(delta.pkt.end_pts_hns());
        self.payload_bytes += delta.pkt.data.len();
        self.charged_bytes += delta.charged_bytes();
        self.packets.push(delta);
    }

    fn into_sealed(self) -> Arc<SealedGopSegment> {
        Arc::new(SealedGopSegment {
            epoch: self.epoch,
            privacy_revision: self.privacy_revision,
            game_name: self.game_name,
            start_pts_hns: self.start_pts_hns,
            end_pts_hns: self.end_pts_hns,
            payload_bytes: self.payload_bytes,
            charged_bytes: self.charged_bytes,
            packets: self.packets,
        })
    }
}

/// Immutable ~1-second block of AAC packets shared via `Arc<SealedAudioBlock>`.
#[derive(Debug)]
pub struct SealedAudioBlock {
    pub epoch: u64,
    pub privacy_revision: u64,
    pub start_pts_hns: i64,
    pub end_pts_hns: i64,
    pub payload_bytes: usize,
    pub charged_bytes: usize,
    pub packets: Vec<LeasedPacket>,
}

#[derive(Debug, Default)]
struct OpenAudioTail {
    epoch: u64,
    privacy_revision: u64,
    start_pts_hns: i64,
    end_pts_hns: i64,
    payload_bytes: usize,
    charged_bytes: usize,
    packets: Vec<LeasedPacket>,
}

impl OpenAudioTail {
    fn push(&mut self, epoch: u64, pkt: LeasedPacket) {
        if self.packets.is_empty() {
            self.epoch = epoch;
            self.privacy_revision = pkt.privacy_revision;
            self.start_pts_hns = pkt.pkt.pts_hns;
            self.end_pts_hns = pkt.pkt.end_pts_hns();
        } else {
            self.privacy_revision =
                combine_privacy_revisions(Some(self.privacy_revision), pkt.privacy_revision)
                    .unwrap_or(0);
            self.end_pts_hns = self.end_pts_hns.max(pkt.pkt.end_pts_hns());
        }
        self.payload_bytes += pkt.pkt.data.len();
        self.charged_bytes += pkt.charged_bytes();
        self.packets.push(pkt);
    }

    fn recompute_privacy_revision(&mut self) {
        let mut rev = None;
        for lp in &self.packets {
            rev = combine_privacy_revisions(rev, lp.privacy_revision);
        }
        self.privacy_revision = rev.unwrap_or(0);
    }

    fn clear(&mut self) {
        self.packets.clear();
        self.privacy_revision = 0;
        self.payload_bytes = 0;
        self.charged_bytes = 0;
        self.start_pts_hns = 0;
        self.end_pts_hns = 0;
    }

    fn seal(&mut self) -> Option<Arc<SealedAudioBlock>> {
        if self.packets.is_empty() {
            return None;
        }
        let pkts = std::mem::take(&mut self.packets);
        let block = Arc::new(SealedAudioBlock {
            epoch: self.epoch,
            privacy_revision: self.privacy_revision,
            start_pts_hns: self.start_pts_hns,
            end_pts_hns: self.end_pts_hns,
            payload_bytes: self.payload_bytes,
            charged_bytes: self.charged_bytes,
            packets: pkts,
        });
        self.privacy_revision = 0;
        self.payload_bytes = 0;
        self.charged_bytes = 0;
        self.start_pts_hns = 0;
        self.end_pts_hns = 0;
        Some(block)
    }
}

/// Zero-copy block-handle snapshot captured in microseconds under the ring mutex.
/// The save worker normalizes timestamps and drops `VecDeque` blocks oldest-first while streaming to disk!
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub epoch: u64,
    /// Oldest (minimum) `privacy_revision` across every video GOP/packet and audio block/packet included in this snapshot.
    pub effective_privacy_revision: u64,
    pub game_name: String,
    pub video_config: VideoCodecConfig,
    pub audio_config: Option<AudioCodecConfig>,
    /// Start PTS of the first IDR keyframe in epoch coordinates (normalization base).
    pub base_pts_hns: i64,
    /// Inclusive end PTS of the selected window in epoch coordinates.
    pub selection_end_pts_hns: i64,
    /// Extra IDR preroll (in `hns` relative to `0` of the normalized snapshot) before the user's exact `quick_seconds` cut start.
    /// `0` for `FullReplay`; `>= 0` (typically `< 1s`) for `QuickDiscord` so the transcoder trims exact boundaries during decode!
    pub trim_preroll_hns: i64,
    /// Intended post-trim cut duration in `hns` (`selection_end_pts_hns - requested_cut_start_pts_hns`).
    pub target_cut_duration_hns: i64,
    /// Full stream-copy duration including any IDR preroll (`(selection_end_pts_hns - base_pts_hns) / 1e7`).
    pub duration_secs: f64,
    /// Intended post-trim duration in seconds (`target_cut_duration_hns / 1e7`).
    pub target_cut_duration_secs: f64,
    pub total_payload_bytes: usize,
    pub video_blocks: VecDeque<Arc<SealedGopSegment>>,
    pub video_tail: Vec<LeasedPacket>,
    pub audio_blocks: VecDeque<Arc<SealedAudioBlock>>,
    pub audio_tail: Vec<LeasedPacket>,
}

impl ReplaySnapshot {
    /// Computes the clip's effective privacy stamp from its actual recorded video & audio contents,
    /// forcing `0` (clipboard copy suppressed) if a pending privacy tightening has not yet flushed/applied.
    pub fn effective_privacy_stamp(
        &self,
        requested_revision: u64,
        pending_privacy_tightening: bool,
    ) -> u64 {
        if pending_privacy_tightening
            || self.effective_privacy_revision == 0
            || requested_revision == 0
        {
            0
        } else {
            self.effective_privacy_revision.min(requested_revision)
        }
    }

    pub fn video_packet_count(&self) -> usize {
        let mut n = 0usize;
        for b in &self.video_blocks {
            for lp in &b.packets {
                if lp.pkt.pts_hns >= self.base_pts_hns
                    && lp.pkt.pts_hns < self.selection_end_pts_hns
                {
                    n += 1;
                }
            }
        }
        for lp in &self.video_tail {
            if lp.pkt.pts_hns >= self.base_pts_hns && lp.pkt.pts_hns < self.selection_end_pts_hns {
                n += 1;
            }
        }
        n
    }

    /// Materializes normalized video packets (useful in unit tests; production `muxer.rs` streams block-by-block and drops blocks as it goes).
    pub fn collect_normalized_video_packets(&self) -> Vec<EncodedPacket> {
        let mut out = Vec::with_capacity(self.video_packet_count());
        for b in &self.video_blocks {
            for lp in &b.packets {
                if lp.pkt.pts_hns >= self.base_pts_hns
                    && lp.pkt.pts_hns < self.selection_end_pts_hns
                {
                    out.push(self.normalize_video_pkt(&lp.pkt));
                }
            }
        }
        for lp in &self.video_tail {
            if lp.pkt.pts_hns >= self.base_pts_hns && lp.pkt.pts_hns < self.selection_end_pts_hns {
                out.push(self.normalize_video_pkt(&lp.pkt));
            }
        }
        out
    }

    /// Materializes normalized whole AAC packets strictly inside `[base_pts_hns, selection_end_pts_hns]` with zero clamping overlap.
    pub fn collect_normalized_audio_packets(&self) -> Vec<EncodedPacket> {
        if self.audio_config.is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for b in &self.audio_blocks {
            for lp in &b.packets {
                if let Some(norm) = self.try_normalize_whole_audio_pkt(&lp.pkt) {
                    out.push(norm);
                }
            }
        }
        for lp in &self.audio_tail {
            if let Some(norm) = self.try_normalize_whole_audio_pkt(&lp.pkt) {
                out.push(norm);
            }
        }
        out
    }

    #[inline]
    pub fn normalize_video_pkt(&self, pkt: &EncodedPacket) -> EncodedPacket {
        let norm_pts = pkt.pts_hns - self.base_pts_hns;
        let max_dur = (self.selection_end_pts_hns - pkt.pts_hns).max(1);
        EncodedPacket {
            data: Arc::clone(&pkt.data),
            pts_hns: norm_pts.max(0),
            duration_hns: pkt.duration_hns.min(max_dur).max(1),
            is_keyframe: pkt.is_keyframe,
        }
    }

    /// Keeps ONLY whole AAC units completely inside `[base_pts_hns, selection_end_pts_hns]` so two AAC packets NEVER clamp to 0 and overlap!
    #[inline]
    pub fn try_normalize_whole_audio_pkt(&self, pkt: &EncodedPacket) -> Option<EncodedPacket> {
        if pkt.pts_hns >= self.base_pts_hns && pkt.end_pts_hns() <= self.selection_end_pts_hns {
            Some(EncodedPacket {
                data: Arc::clone(&pkt.data),
                pts_hns: pkt.pts_hns - self.base_pts_hns,
                duration_hns: pkt.duration_hns.max(1),
                is_keyframe: true,
            })
        } else {
            None
        }
    }
}

/// Multi-minute GOP-aligned circular RAM buffer backed by sealed `Arc` blocks and shared `BudgetTracker` leases.
pub struct ReplayRingBuffer {
    epoch: u64,
    current_privacy_revision: u64,
    current_game_name: Arc<str>,
    sealed_gops: VecDeque<Arc<SealedGopSegment>>,
    open_gop: Option<OpenGopSegment>,
    sealed_audio: VecDeque<Arc<SealedAudioBlock>>,
    open_audio: OpenAudioTail,
    max_duration_hns: i64,
    live_target_bytes: usize,
    budget_tracker: Arc<BudgetTracker>,
    live_video_payload_bytes: usize,
    live_video_charged_bytes: usize,
    live_audio_payload_bytes: usize,
    live_audio_charged_bytes: usize,
    video_config: Option<VideoCodecConfig>,
    audio_config: Option<AudioCodecConfig>,
    paused: bool,
    frozen_end_pts_hns: Option<i64>,
    awaiting_clean_idr: bool,
    audio_lag_fault: bool,
    dropped_due_to_pressure: u64,
}

impl ReplayRingBuffer {
    pub fn new(max_duration_secs: u32, live_target_bytes: usize) -> Self {
        let hard_cap = live_target_bytes.max(1024 * 1024);
        let tracker = BudgetTracker::new(hard_cap);
        Self::with_tracker(0, max_duration_secs, hard_cap, tracker)
    }

    pub fn with_tracker(
        epoch: u64,
        max_duration_secs: u32,
        live_target_bytes: usize,
        budget_tracker: Arc<BudgetTracker>,
    ) -> Self {
        Self {
            epoch,
            current_privacy_revision: 1,
            current_game_name: Arc::from("Desktop"),
            sealed_gops: VecDeque::with_capacity(512),
            open_gop: None,
            sealed_audio: VecDeque::with_capacity(512),
            open_audio: OpenAudioTail::default(),
            max_duration_hns: (max_duration_secs.max(1) as i64) * HNS_PER_SEC,
            live_target_bytes: live_target_bytes.max(1024 * 1024),
            budget_tracker,
            live_video_payload_bytes: 0,
            live_video_charged_bytes: 0,
            live_audio_payload_bytes: 0,
            live_audio_charged_bytes: 0,
            video_config: None,
            audio_config: None,
            paused: false,
            frozen_end_pts_hns: None,
            awaiting_clean_idr: true,
            audio_lag_fault: false,
            dropped_due_to_pressure: 0,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn privacy_revision(&self) -> u64 {
        self.current_privacy_revision
    }

    pub fn set_privacy_revision(&mut self, privacy_revision: u64) {
        self.current_privacy_revision = privacy_revision.max(1);
    }

    pub fn budget_tracker(&self) -> &Arc<BudgetTracker> {
        &self.budget_tracker
    }

    pub fn set_current_game_name(&mut self, game_name: &str) {
        if self.current_game_name.as_ref() != game_name {
            self.current_game_name = Arc::from(game_name);
        }
    }

    pub fn current_game_name(&self) -> &str {
        &self.current_game_name
    }

    pub fn video_config(&self) -> Option<&VideoCodecConfig> {
        self.video_config.as_ref()
    }

    pub fn audio_config(&self) -> Option<&AudioCodecConfig> {
        self.audio_config.as_ref()
    }

    /// Starts a fresh isolated epoch: purges unsaved live blocks (any detached snapshot keeps its own `Arc` leases)
    /// and requires a fresh IDR + immutable headers before admitting packets.
    pub fn start_new_epoch(
        &mut self,
        new_epoch: u64,
        video_cfg: Option<VideoCodecConfig>,
        audio_cfg: Option<AudioCodecConfig>,
        game_name: &str,
    ) {
        let priv_rev = self.current_privacy_revision;
        self.start_new_epoch_with_privacy(new_epoch, priv_rev, video_cfg, audio_cfg, game_name);
    }

    pub fn start_new_epoch_with_privacy(
        &mut self,
        new_epoch: u64,
        privacy_revision: u64,
        video_cfg: Option<VideoCodecConfig>,
        audio_cfg: Option<AudioCodecConfig>,
        game_name: &str,
    ) {
        self.clear_packets();
        self.epoch = new_epoch;
        self.current_privacy_revision = privacy_revision.max(1);
        self.current_game_name = Arc::from(game_name);
        self.video_config = video_cfg;
        self.audio_config = audio_cfg;
        self.frozen_end_pts_hns = None;
        self.awaiting_clean_idr = true;
        self.audio_lag_fault = false;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Freezes the replay end boundary at the last common A/V timestamp when leaving Active Game focus
    /// (so intervening desktop frames/sounds never enter the saved clip, while existing history remains saveable!).
    pub fn freeze_at_current_boundary(&mut self) {
        if self.frozen_end_pts_hns.is_none() {
            self.frozen_end_pts_hns = self.latest_common_end_pts_hns();
        }
    }

    pub fn unfreeze_requiring_idr(&mut self) {
        self.frozen_end_pts_hns = None;
        self.awaiting_clean_idr = true;
    }

    pub fn frozen_end_pts_hns(&self) -> Option<i64> {
        self.frozen_end_pts_hns
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen_end_pts_hns.is_some()
    }

    pub fn is_awaiting_clean_idr(&self) -> bool {
        self.awaiting_clean_idr
    }

    /// Updates duration AND byte limits together (growing forward or evicting immediately by whole GOP when shrinking).
    pub fn set_limits(&mut self, max_duration_secs: u32, live_target_bytes: usize) {
        self.max_duration_hns = (max_duration_secs.max(1) as i64) * HNS_PER_SEC;
        self.live_target_bytes = live_target_bytes.max(1024 * 1024);
        if self.budget_tracker.hard_cap_bytes() < self.live_target_bytes {
            self.budget_tracker
                .set_hard_cap_bytes(self.live_target_bytes);
        }
        self.evict_if_needed();
    }

    pub fn set_limits_with_hard_cap(
        &mut self,
        max_duration_secs: u32,
        live_target_bytes: usize,
        hard_cap_bytes: usize,
    ) {
        self.max_duration_hns = (max_duration_secs.max(1) as i64) * HNS_PER_SEC;
        self.live_target_bytes = live_target_bytes.max(1024 * 1024);
        self.budget_tracker
            .set_hard_cap_bytes(hard_cap_bytes.max(self.live_target_bytes));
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
        let incompatible = self.video_config.as_ref().is_some_and(|prev| {
            prev.width != cfg.width
                || prev.height != cfg.height
                || (!prev.sequence_header.is_empty()
                    && !cfg.sequence_header.is_empty()
                    && prev.sequence_header != cfg.sequence_header)
        });
        if incompatible {
            self.clear_packets();
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.video_config = Some(cfg);
    }

    /// Populates `sequence_header` if initially empty before the first IDR; returns `false` if headers changed
    /// underneath already-buffered packets (signaling the supervisor to advance to a new epoch instead of mutating old history!).
    pub fn try_bind_sequence_header(&mut self, seq_hdr: Vec<u8>) -> bool {
        if seq_hdr.is_empty() {
            return true;
        }
        let empty_gops = self.gop_count() == 0;
        let Some(ref mut cfg) = self.video_config else {
            return true;
        };
        if cfg.sequence_header.is_empty() {
            cfg.sequence_header = seq_hdr;
            true
        } else if cfg.sequence_header == seq_hdr {
            true
        } else if empty_gops {
            cfg.sequence_header = seq_hdr;
            true
        } else {
            false
        }
    }

    pub fn update_sequence_header(&mut self, seq_hdr: Vec<u8>) {
        if !self.try_bind_sequence_header(seq_hdr.clone()) {
            // Never mutate headers under existing packets: start a clean epoch!
            let next_epoch = self.epoch.wrapping_add(1);
            if let Some(mut vcfg) = self.video_config.clone() {
                vcfg.sequence_header = seq_hdr;
                let acfg = self.audio_config.clone();
                let g = self.current_game_name.to_string();
                self.start_new_epoch(next_epoch, Some(vcfg), acfg, &g);
            }
        }
    }

    pub fn set_audio_config(&mut self, cfg: Option<AudioCodecConfig>) {
        self.audio_config = cfg;
    }

    pub fn clear_packets(&mut self) {
        self.sealed_gops.clear();
        self.open_gop = None;
        self.sealed_audio.clear();
        self.open_audio.clear();
        self.live_video_payload_bytes = 0;
        self.live_video_charged_bytes = 0;
        self.live_audio_payload_bytes = 0;
        self.live_audio_charged_bytes = 0;
        self.awaiting_clean_idr = true;
    }

    /// Payload bytes currently held in the live ring (excluding bookkeeping overhead and already-evicted snapshot pins).
    pub fn total_bytes(&self) -> usize {
        self.live_video_payload_bytes + self.live_audio_payload_bytes
    }

    /// Charged bytes (payload + 128 B/pkt bookkeeping) currently held by the live ring.
    pub fn live_charged_bytes(&self) -> usize {
        self.live_video_charged_bytes + self.live_audio_charged_bytes
    }

    /// Unique total bytes charged across the live ring AND any detached active save snapshots.
    pub fn global_charged_bytes(&self) -> usize {
        self.budget_tracker.charged_bytes()
    }

    pub fn dropped_due_to_pressure(&self) -> u64 {
        self.dropped_due_to_pressure
    }

    pub fn audio_lag_fault(&self) -> bool {
        self.audio_lag_fault
    }

    pub fn gop_count(&self) -> usize {
        self.sealed_gops.len() + usize::from(self.open_gop.is_some())
    }

    pub fn oldest_video_pts_hns(&self) -> Option<i64> {
        self.sealed_gops
            .front()
            .map(|g| g.start_pts_hns)
            .or_else(|| self.open_gop.as_ref().map(|g| g.start_pts_hns))
    }

    pub fn latest_video_end_pts_hns(&self) -> Option<i64> {
        self.open_gop
            .as_ref()
            .map(|g| g.end_pts_hns)
            .or_else(|| self.sealed_gops.back().map(|g| g.end_pts_hns))
    }

    pub fn latest_audio_end_pts_hns(&self) -> Option<i64> {
        if !self.open_audio.packets.is_empty() {
            Some(self.open_audio.end_pts_hns)
        } else {
            self.sealed_audio.back().map(|b| b.end_pts_hns)
        }
    }

    /// Computes the latest common complete A/V boundary (or video-only boundary if audio is disabled or lagging > 200 ms).
    pub fn latest_common_end_pts_hns(&self) -> Option<i64> {
        let v_end = self.latest_video_end_pts_hns()?;
        if self.audio_config.is_none() {
            return Some(v_end);
        }
        match self.latest_audio_end_pts_hns() {
            Some(a_end) if (v_end - a_end) <= MAX_AUDIO_LAG_HNS => Some(v_end.min(a_end)),
            Some(_) => Some(v_end), // Audio stalled > 200 ms: don't freeze video eviction/timeline
            None => Some(v_end),
        }
    }

    fn snapshot_end_pts_hns(&self) -> Option<i64> {
        self.frozen_end_pts_hns
            .or_else(|| self.latest_common_end_pts_hns())
    }

    /// Report the time available to Full Replay, including normal AAC encoder lag.
    pub fn buffered_duration_secs(&self) -> f64 {
        let Some(start) = self.oldest_video_pts_hns() else {
            return 0.0;
        };
        let end = self.snapshot_end_pts_hns().unwrap_or(start);
        ((end - start).max(0) as f64) / (HNS_PER_SEC as f64)
    }

    /// Recent measured bitrate (bytes/sec) across buffered video + audio for rate-control overshoot diagnostics.
    pub fn measured_bytes_per_sec(&self) -> f64 {
        let dur = self.buffered_duration_secs();
        if dur < 1.0 {
            0.0
        } else {
            (self.total_bytes() as f64) / dur
        }
    }

    /// Epoch-checked video packet ingestion with pre-reservation against `BudgetTracker`,
    /// orphan-delta rejection, and single runaway GOP protection.
    pub fn push_video_packet_epoch(&mut self, epoch: u64, pkt: EncodedPacket) -> bool {
        if epoch != self.epoch || self.paused || self.frozen_end_pts_hns.is_some() {
            return false;
        }
        self.push_video_packet_inner(pkt)
    }

    pub fn push_video_packet(&mut self, pkt: EncodedPacket) {
        let ep = self.epoch;
        let _ = self.push_video_packet_epoch(ep, pkt);
    }

    fn push_video_packet_inner(&mut self, pkt: EncodedPacket) -> bool {
        let needed_charge = pkt.charge_size();
        if needed_charge > self.live_target_bytes {
            self.drop_open_gop_and_require_idr();
            self.dropped_due_to_pressure += 1;
            return false;
        }

        // Reject orphan delta frames until a clean IDR arrives (on startup, after pressure drop, or after runaway GOP loss).
        if !pkt.is_keyframe && (self.awaiting_clean_idr || self.open_gop.is_none()) {
            return false;
        }

        // Evict oldest GOPs proactively if live ring + new packet exceeds live_target_bytes OR global tracker is full:
        self.make_room_for_charge(needed_charge);

        let Some(lease) = self.budget_tracker.try_charge(needed_charge) else {
            // Hard cap still full (e.g. a stalled/slow save snapshot is pinning old GOPs!):
            // Drop incoming data cleanly and require a fresh IDR once capacity returns.
            self.awaiting_clean_idr = true;
            self.dropped_due_to_pressure += 1;
            return false;
        };

        let leased = LeasedPacket::new(pkt, lease, self.current_privacy_revision);
        if leased.pkt.is_keyframe {
            self.awaiting_clean_idr = false;
            if let Some(prev_open) = self.open_gop.take() {
                self.sealed_gops.push_back(prev_open.into_sealed());
            }
            self.live_video_payload_bytes += leased.pkt.data.len();
            self.live_video_charged_bytes += leased.charged_bytes();
            self.open_gop = Some(OpenGopSegment::new(
                self.epoch,
                Arc::clone(&self.current_game_name),
                leased,
            ));
        } else if let Some(ref mut open) = self.open_gop {
            self.live_video_payload_bytes += leased.pkt.data.len();
            self.live_video_charged_bytes += leased.charged_bytes();
            open.push_delta(leased);

            // Guard against a single runaway keyframe-starved GOP (> 4 seconds without an IDR or > live_target_bytes):
            let open_span = open.end_pts_hns - open.start_pts_hns;
            if open_span > MAX_SINGLE_GOP_DURATION_HNS
                || open.charged_bytes > self.live_target_bytes
            {
                self.drop_open_gop_and_require_idr();
                return false;
            }
        }

        self.evict_if_needed();
        true
    }

    pub fn push_audio_packet_epoch(&mut self, epoch: u64, pkt: EncodedPacket) -> bool {
        if epoch != self.epoch || self.paused || self.frozen_end_pts_hns.is_some() {
            return false;
        }
        self.push_audio_packet_inner(pkt)
    }

    pub fn push_audio_packet(&mut self, pkt: EncodedPacket) {
        let ep = self.epoch;
        let _ = self.push_audio_packet_epoch(ep, pkt);
    }

    fn push_audio_packet_inner(&mut self, pkt: EncodedPacket) -> bool {
        let needed_charge = pkt.charge_size();
        if needed_charge > self.live_target_bytes / 2 {
            return false;
        }

        // Bound audio-only lead before first video IDR to <= 2 seconds so audio alone can never fill RAM.
        if self.gop_count() == 0
            && let Some(first_a) = self
                .sealed_audio
                .front()
                .map(|b| b.start_pts_hns)
                .or_else(|| self.open_audio.packets.first().map(|p| p.pkt.pts_hns))
            && (pkt.end_pts_hns() - first_a) > 2 * HNS_PER_SEC
        {
            self.trim_audio_lead(pkt.end_pts_hns() - HNS_PER_SEC);
        }

        self.make_room_for_charge(needed_charge);
        let Some(lease) = self.budget_tracker.try_charge(needed_charge) else {
            self.dropped_due_to_pressure += 1;
            return false;
        };

        let leased = LeasedPacket::new(pkt, lease, self.current_privacy_revision);
        self.live_audio_payload_bytes += leased.pkt.data.len();
        self.live_audio_charged_bytes += leased.charged_bytes();
        self.open_audio.push(self.epoch, leased);

        if self.open_audio.packets.len() >= AUDIO_BLOCK_PACKET_COUNT
            && let Some(block) = self.open_audio.seal()
        {
            self.sealed_audio.push_back(block);
        }

        self.evict_if_needed();
        true
    }

    fn drop_open_gop_and_require_idr(&mut self) {
        if let Some(open) = self.open_gop.take() {
            self.live_video_payload_bytes = self
                .live_video_payload_bytes
                .saturating_sub(open.payload_bytes);
            self.live_video_charged_bytes = self
                .live_video_charged_bytes
                .saturating_sub(open.charged_bytes);
        }
        self.awaiting_clean_idr = true;
    }

    fn pop_oldest_sealed_gop(&mut self) -> bool {
        if let Some(removed) = self.sealed_gops.pop_front() {
            self.live_video_payload_bytes = self
                .live_video_payload_bytes
                .saturating_sub(removed.payload_bytes);
            self.live_video_charged_bytes = self
                .live_video_charged_bytes
                .saturating_sub(removed.charged_bytes);
            true
        } else {
            false
        }
    }

    fn make_room_for_charge(&mut self, incoming_charge: usize) {
        let hard_cap = self.budget_tracker.hard_cap_bytes();
        while !self.sealed_gops.is_empty()
            && (self.live_charged_bytes().saturating_add(incoming_charge) > self.live_target_bytes
                || self
                    .budget_tracker
                    .charged_bytes()
                    .saturating_add(incoming_charge)
                    > hard_cap)
        {
            self.pop_oldest_sealed_gop();
            self.trim_audio_to_oldest_video();
        }
    }

    fn evict_if_needed(&mut self) {
        // Check audio lag health:
        if self.audio_config.is_some()
            && let Some(v_end) = self.latest_video_end_pts_hns()
        {
            let a_end = self.latest_audio_end_pts_hns().unwrap_or(0);
            self.audio_lag_fault = (v_end - a_end) > MAX_AUDIO_LAG_HNS;
        } else {
            self.audio_lag_fault = false;
        }

        // 1. Duration-based whole-GOP eviction from the latest common A/V boundary (retaining the GOP spanning `cutoff_pts`):
        if let Some(boundary_end) = self.latest_common_end_pts_hns() {
            let cutoff_pts = boundary_end - self.max_duration_hns;
            while self.gop_count() > 1 {
                let evict_front = self
                    .sealed_gops
                    .front()
                    .is_some_and(|oldest| oldest.end_pts_hns <= cutoff_pts);
                if evict_front {
                    self.pop_oldest_sealed_gop();
                } else {
                    break;
                }
            }
        }

        // 2. Live RAM target & global hard-cap whole-GOP eviction:
        let hard_cap = self.budget_tracker.hard_cap_bytes();
        while !self.sealed_gops.is_empty()
            && (self.live_charged_bytes() > self.live_target_bytes
                || self.budget_tracker.charged_bytes() > hard_cap)
        {
            self.pop_oldest_sealed_gop();
            self.trim_audio_to_oldest_video();
        }

        // If no sealed GOPs remain and the single open GOP alone exceeds live_target_bytes, drop it and wait for next IDR:
        if self.sealed_gops.is_empty() && self.live_charged_bytes() > self.live_target_bytes {
            self.trim_audio_to_oldest_video();
            if self.live_charged_bytes() > self.live_target_bytes {
                self.drop_open_gop_and_require_idr();
            }
        }

        // 3. Trim audio blocks ending at or before oldest surviving video GOP start:
        self.trim_audio_to_oldest_video();
    }

    fn trim_audio_to_oldest_video(&mut self) {
        if let Some(oldest_v_start) = self.oldest_video_pts_hns() {
            while let Some(front_block) = self.sealed_audio.front() {
                if front_block.end_pts_hns <= oldest_v_start {
                    let removed = self.sealed_audio.pop_front().unwrap();
                    self.live_audio_payload_bytes = self
                        .live_audio_payload_bytes
                        .saturating_sub(removed.payload_bytes);
                    self.live_audio_charged_bytes = self
                        .live_audio_charged_bytes
                        .saturating_sub(removed.charged_bytes);
                } else {
                    break;
                }
            }

            // If sealed_audio is empty, also trim individual packets from open_audio strictly before oldest_v_start:
            if self.sealed_audio.is_empty() && !self.open_audio.packets.is_empty() {
                let mut drop_count = 0usize;
                let mut drop_payload = 0usize;
                let mut drop_charged = 0usize;
                for lp in &self.open_audio.packets {
                    if lp.pkt.end_pts_hns() <= oldest_v_start {
                        drop_count += 1;
                        drop_payload += lp.pkt.data.len();
                        drop_charged += lp.charged_bytes();
                    } else {
                        break;
                    }
                }
                if drop_count > 0 {
                    self.open_audio.packets.drain(0..drop_count);
                    self.open_audio.payload_bytes =
                        self.open_audio.payload_bytes.saturating_sub(drop_payload);
                    self.open_audio.charged_bytes =
                        self.open_audio.charged_bytes.saturating_sub(drop_charged);
                    self.live_audio_payload_bytes =
                        self.live_audio_payload_bytes.saturating_sub(drop_payload);
                    self.live_audio_charged_bytes =
                        self.live_audio_charged_bytes.saturating_sub(drop_charged);
                    if let Some(first) = self.open_audio.packets.first() {
                        self.open_audio.start_pts_hns = first.pkt.pts_hns;
                        self.open_audio.recompute_privacy_revision();
                    } else {
                        self.open_audio.clear();
                    }
                }
            }
        }
    }

    fn trim_audio_lead(&mut self, keep_after_pts: i64) {
        while let Some(front) = self.sealed_audio.front() {
            if front.end_pts_hns <= keep_after_pts {
                let removed = self.sealed_audio.pop_front().unwrap();
                self.live_audio_payload_bytes = self
                    .live_audio_payload_bytes
                    .saturating_sub(removed.payload_bytes);
                self.live_audio_charged_bytes = self
                    .live_audio_charged_bytes
                    .saturating_sub(removed.charged_bytes);
            } else {
                break;
            }
        }
    }

    /// Snapshots the entire retained replay window (`Alt+F10` Full Replay) in `O(blocks)` time.
    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        self.snapshot_internal(None, None)
    }

    /// Snapshots only the last `tail_seconds` (`F8` Quick Discord) up to `pressed_end_pts_hns` (or frozen/current boundary),
    /// starting cleanly on the latest IDR at or before `end - tail_seconds` and recording exact `trim_preroll_hns`.
    pub fn snapshot_tail(
        &self,
        pressed_end_pts_hns: Option<i64>,
        tail_seconds: u32,
    ) -> Option<ReplaySnapshot> {
        self.snapshot_internal(pressed_end_pts_hns, Some(tail_seconds.max(1)))
    }

    fn snapshot_internal(
        &self,
        pressed_end_pts_hns: Option<i64>,
        tail_seconds_opt: Option<u32>,
    ) -> Option<ReplaySnapshot> {
        let video_config = self.video_config.clone()?;
        if self.gop_count() == 0 {
            return None;
        }

        // Determine inclusive end boundary:
        let available_end = self.snapshot_end_pts_hns()?;
        let selection_end_pts_hns = match pressed_end_pts_hns {
            Some(p) if p > 0 => available_end.min(p),
            _ => available_end,
        };

        let oldest_start = self.oldest_video_pts_hns()?;
        if selection_end_pts_hns <= oldest_start {
            return None;
        }

        let requested_cut_start = match tail_seconds_opt {
            Some(secs) => (selection_end_pts_hns - (secs as i64) * HNS_PER_SEC).max(oldest_start),
            None => oldest_start,
        };

        // Find the latest GOP (IDR keyframe) starting at or before `requested_cut_start` (or oldest available IDR):
        let mut chosen_sealed_idx: Option<usize> = None;
        for (idx, gop) in self.sealed_gops.iter().enumerate() {
            if gop.start_pts_hns >= selection_end_pts_hns {
                break;
            }
            if gop.start_pts_hns <= requested_cut_start {
                chosen_sealed_idx = Some(idx);
            } else if chosen_sealed_idx.is_none() {
                chosen_sealed_idx = Some(idx);
                break;
            }
        }

        let mut video_blocks = VecDeque::new();
        let mut video_tail = Vec::new();
        let mut total_payload_bytes = 0usize;
        let mut base_pts_hns_opt: Option<i64> = None;
        let mut attributed_game: Option<Arc<str>> = None;
        let mut effective_priv_rev_opt: Option<u64> = None;

        // Preserve the most recent non-"Desktop" gameplay attribution in the selected window so clicking
        // the taskbar/tray menu right before Save never relabels a gameplay clip to "Desktop"!
        let update_attribution = |slot: &mut Option<Arc<str>>, candidate: &Arc<str>| {
            let cand_is_desktop = candidate.as_ref().eq_ignore_ascii_case("Desktop");
            match slot {
                None => *slot = Some(Arc::clone(candidate)),
                Some(existing) => {
                    let existing_is_desktop = existing.as_ref().eq_ignore_ascii_case("Desktop");
                    if !cand_is_desktop || existing_is_desktop {
                        *slot = Some(Arc::clone(candidate));
                    }
                }
            }
        };

        // Check if `open_gop` itself is the latest IDR at or before `requested_cut_start`!
        let start_directly_in_open = self.open_gop.as_ref().is_some_and(|open| {
            open.start_pts_hns <= requested_cut_start && open.start_pts_hns < selection_end_pts_hns
        });

        if start_directly_in_open {
            if let Some(ref open) = self.open_gop {
                base_pts_hns_opt = Some(open.start_pts_hns);
                update_attribution(&mut attributed_game, &open.game_name);
                effective_priv_rev_opt =
                    combine_privacy_revisions(effective_priv_rev_opt, open.privacy_revision);
                for lp in &open.packets {
                    if lp.pkt.pts_hns < selection_end_pts_hns {
                        effective_priv_rev_opt =
                            combine_privacy_revisions(effective_priv_rev_opt, lp.privacy_revision);
                        total_payload_bytes += lp.pkt.data.len();
                        video_tail.push(lp.clone());
                    }
                }
            }
        } else if let Some(start_idx) = chosen_sealed_idx {
            for gop in self.sealed_gops.iter().skip(start_idx) {
                if gop.start_pts_hns >= selection_end_pts_hns {
                    break;
                }
                if base_pts_hns_opt.is_none() {
                    base_pts_hns_opt = Some(gop.start_pts_hns);
                }
                update_attribution(&mut attributed_game, &gop.game_name);
                effective_priv_rev_opt =
                    combine_privacy_revisions(effective_priv_rev_opt, gop.privacy_revision);
                total_payload_bytes += gop.payload_bytes;
                video_blocks.push_back(Arc::clone(gop));
            }
            if let Some(ref open) = self.open_gop
                && open.start_pts_hns < selection_end_pts_hns
            {
                update_attribution(&mut attributed_game, &open.game_name);
                effective_priv_rev_opt =
                    combine_privacy_revisions(effective_priv_rev_opt, open.privacy_revision);
                for lp in &open.packets {
                    if lp.pkt.pts_hns < selection_end_pts_hns {
                        effective_priv_rev_opt =
                            combine_privacy_revisions(effective_priv_rev_opt, lp.privacy_revision);
                        total_payload_bytes += lp.pkt.data.len();
                        video_tail.push(lp.clone());
                    }
                }
            }
        } else if let Some(ref open) = self.open_gop
            && open.start_pts_hns < selection_end_pts_hns
        {
            base_pts_hns_opt = Some(open.start_pts_hns);
            update_attribution(&mut attributed_game, &open.game_name);
            effective_priv_rev_opt =
                combine_privacy_revisions(effective_priv_rev_opt, open.privacy_revision);
            for lp in &open.packets {
                if lp.pkt.pts_hns < selection_end_pts_hns {
                    effective_priv_rev_opt =
                        combine_privacy_revisions(effective_priv_rev_opt, lp.privacy_revision);
                    total_payload_bytes += lp.pkt.data.len();
                    video_tail.push(lp.clone());
                }
            }
        }

        let base_pts_hns = base_pts_hns_opt?;
        if video_blocks.is_empty() && video_tail.is_empty() {
            return None;
        }

        // Guarantee first video packet is an IDR keyframe:
        let first_is_idr = video_blocks
            .front()
            .and_then(|b| b.packets.first())
            .or_else(|| video_tail.first())
            .is_some_and(|lp| lp.pkt.is_keyframe);
        if !first_is_idr {
            return None;
        }

        let mut audio_blocks = VecDeque::new();
        let mut audio_tail = Vec::new();
        if self.audio_config.is_some() {
            for ab in &self.sealed_audio {
                if ab.end_pts_hns > base_pts_hns && ab.start_pts_hns < selection_end_pts_hns {
                    effective_priv_rev_opt =
                        combine_privacy_revisions(effective_priv_rev_opt, ab.privacy_revision);
                    for lp in &ab.packets {
                        if lp.pkt.end_pts_hns() > base_pts_hns
                            && lp.pkt.pts_hns < selection_end_pts_hns
                        {
                            effective_priv_rev_opt = combine_privacy_revisions(
                                effective_priv_rev_opt,
                                lp.privacy_revision,
                            );
                        }
                    }
                    total_payload_bytes += ab.payload_bytes;
                    audio_blocks.push_back(Arc::clone(ab));
                }
            }
            for lp in &self.open_audio.packets {
                if lp.pkt.pts_hns >= base_pts_hns && lp.pkt.end_pts_hns() <= selection_end_pts_hns {
                    effective_priv_rev_opt =
                        combine_privacy_revisions(effective_priv_rev_opt, lp.privacy_revision);
                    total_payload_bytes += lp.pkt.data.len();
                    audio_tail.push(lp.clone());
                }
            }
        }

        let trim_preroll_hns = if tail_seconds_opt.is_some() {
            (requested_cut_start - base_pts_hns).max(0)
        } else {
            0
        };
        let total_span_hns = (selection_end_pts_hns - base_pts_hns).max(1);
        let target_cut_duration_hns = (total_span_hns - trim_preroll_hns).max(1);

        let game_name = attributed_game
            .as_deref()
            .unwrap_or(self.current_game_name.as_ref())
            .to_string();

        let effective_privacy_revision = effective_priv_rev_opt.unwrap_or(0);

        Some(ReplaySnapshot {
            epoch: self.epoch,
            effective_privacy_revision,
            game_name,
            video_config,
            audio_config: self.audio_config.clone(),
            base_pts_hns,
            selection_end_pts_hns,
            trim_preroll_hns,
            target_cut_duration_hns,
            duration_secs: (total_span_hns as f64) / (HNS_PER_SEC as f64),
            target_cut_duration_secs: (target_cut_duration_hns as f64) / (HNS_PER_SEC as f64),
            total_payload_bytes,
            video_blocks,
            video_tail,
            audio_blocks,
            audio_tail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_video_cfg() -> VideoCodecConfig {
        VideoCodecConfig {
            width: 2560,
            height: 1440,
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
        let mut rb = ReplayRingBuffer::new(45, 96 * 1024 * 1024);
        rb.set_video_config(dummy_video_cfg());

        rb.push_video_packet(make_pkt(1024, 0.0, 0.016, false));
        rb.push_video_packet(make_pkt(1024, 0.016, 0.016, false));
        assert_eq!(rb.gop_count(), 0);
        assert!(rb.snapshot().is_none());

        rb.push_video_packet(make_pkt(4096, 1.0, 0.5, true));
        rb.push_video_packet(make_pkt(2048, 1.5, 0.5, false));

        let snap = rb.snapshot().expect("snapshot should exist");
        let v_pkts = snap.collect_normalized_video_packets();
        assert_eq!(v_pkts.len(), 2);
        assert!(v_pkts[0].is_keyframe);
        assert_eq!(v_pkts[0].pts_hns, 0);
        assert_eq!(v_pkts[1].pts_hns, 5_000_000);
        assert!((snap.duration_secs - 1.0).abs() < 1e-3);
    }

    #[test]
    fn test_multi_minute_grow_shrink_and_snapshot_tail() {
        let mut rb = ReplayRingBuffer::new(45, 700 * 1024 * 1024);
        rb.set_video_config(dummy_video_cfg());
        rb.set_audio_config(Some(dummy_audio_cfg()));
        rb.set_current_game_name("Counter-Strike_2");

        // Grow live from 45s -> 300s (5 minutes) without restart:
        rb.set_limits(300, 617 * 1024 * 1024);

        for sec in 0..320 {
            let t = sec as f64;
            rb.push_video_packet(make_pkt(10_000, t, 0.5, true));
            rb.push_video_packet(make_pkt(5_000, t + 0.5, 0.5, false));
            rb.push_audio_packet(make_pkt(1_000, t, 0.5, true));
            rb.push_audio_packet(make_pkt(1_000, t + 0.5, 0.5, true));
        }

        assert_eq!(rb.gop_count(), 300);
        let full_snap = rb.snapshot().unwrap();
        assert!((full_snap.duration_secs - 300.0).abs() < 0.05);
        assert_eq!(full_snap.game_name, "Counter-Strike_2");

        // Snapshot last 20s Quick Discord tail from the 5-minute buffer:
        let quick_snap = rb.snapshot_tail(None, 20).unwrap();
        assert!((quick_snap.target_cut_duration_secs - 20.0).abs() < 0.05);
        let q_v = quick_snap.collect_normalized_video_packets();
        assert!(q_v[0].is_keyframe);
        assert_eq!(q_v[0].pts_hns, 0);

        // Shrink 300s -> 30s immediately:
        rb.set_limits(30, 66 * 1024 * 1024);
        assert_eq!(rb.gop_count(), 30);
    }

    #[test]
    fn test_split_aac_boundary_never_clamps_or_overlaps() {
        let mut rb = ReplayRingBuffer::new(30, 64 * 1024 * 1024);
        rb.set_video_config(dummy_video_cfg());
        rb.set_audio_config(Some(dummy_audio_cfg()));

        rb.push_video_packet(make_pkt(4096, 1.0, 1.0, true));
        // Push an AAC packet straddling t = 1.0s (starts at 0.99s, ends at 1.01s) and next at 1.01s..1.03s:
        rb.push_audio_packet(make_pkt(512, 0.99, 0.02, true));
        rb.push_audio_packet(make_pkt(512, 1.01, 0.02, true));
        rb.push_audio_packet(make_pkt(512, 1.03, 0.02, true));

        let snap = rb.snapshot().unwrap();
        let a_pkts = snap.collect_normalized_audio_packets();
        // Straddling packet at 0.99..1.01 must be omitted rather than clamped to 0, preventing overlap with 1.01!
        assert_eq!(a_pkts.len(), 2);
        assert_eq!(a_pkts[0].pts_hns, 100_000);
        assert_eq!(a_pkts[1].pts_hns, 300_000);
    }
}
