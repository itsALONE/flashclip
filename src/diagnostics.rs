//! Local, allow-listed diagnostics. Never serialize a runtime snapshot, a
//! user-provided identifier, or the text of a Windows error.
use crate::runtime::{
    EffectiveAudioRoute as Route, EffectiveMicStatus as Mic, RuntimePhase as Phase,
    RuntimeStatusSnapshot,
};
use windows::Win32::{
    Graphics::Dxgi::*,
    System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::{GetCurrentProcess, GetProcessHandleCount},
    },
};

#[derive(Clone, Copy, Default, Debug)]
pub struct FrameStats {
    pub fresh: u64,
    pub duplicates: u64,
    pub submitted: u64,
    pub encoded: u64,
    pub last_fresh_ms: Option<u64>,
    pub first_idr_ms: Option<u64>,
    pub idr_interval_ms: Option<u64>,
    pub gpu_bytes: Option<[u64; 2]>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessStats {
    pub private_bytes: Option<usize>,
    pub working_set: Option<usize>,
    pub handles: Option<u32>,
}

impl ProcessStats {
    pub fn sample() -> Self {
        unsafe {
            let process = GetCurrentProcess();
            let mut handles = 0;
            let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let mut mem = PROCESS_MEMORY_COUNTERS_EX {
                cb: size,
                ..Default::default()
            };
            let measured = K32GetProcessMemoryInfo(process, (&raw mut mem).cast(), size).as_bool();
            Self {
                handles: GetProcessHandleCount(process, &mut handles)
                    .ok()
                    .map(|_| handles),
                private_bytes: measured.then_some(mem.PrivateUsage),
                working_set: measured.then_some(mem.WorkingSetSize),
            }
        }
    }
}

pub(crate) fn gpu_usage(adapter: &IDXGIAdapter3) -> Option<[u64; 2]> {
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    unsafe {
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
            .ok()?;
        let local = info.CurrentUsage;
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut info)
            .ok()?;
        Some([local, info.CurrentUsage])
    }
}

fn phase(p: &Phase) -> &'static str {
    match p {
        Phase::Starting => "starting",
        Phase::Warming => "warming",
        Phase::Ready => "ready",
        Phase::Paused(_) => "paused",
        Phase::WaitingForDisplay(_) => "waiting",
        Phase::Recovering { .. } => "recovering",
        Phase::Faulted(_) => "faulted",
        Phase::Stopping => "stopping",
    }
}

fn route(r: &Route) -> &'static str {
    match r {
        Route::Initializing => "initializing",
        Route::ExcludingDiscord { .. } => "exclude_discord",
        Route::MutedExclusionUnavailable { .. } => "muted_exclusion_unavailable",
        Route::IncludingAllExcludingSelf => "include_all",
        Route::DefaultEndpointLoopback => "default_endpoint",
        Route::GameOnly { .. } => "game_only",
        Route::WaitingForPinnedGame { .. } => "waiting_for_pin",
        Route::WaitingForGameAudio => "waiting_for_game",
        Route::VideoOnly => "video_only",
    }
}

fn mic(m: &Mic) -> &'static str {
    match m {
        Mic::Off => "off",
        Mic::Initializing => "initializing",
        Mic::Active { muted: true, .. } => "muted",
        Mic::Active { .. } => "active",
        Mic::Unavailable { .. } => "unavailable",
    }
}

fn value<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(|| "unavailable".into(), |n| n.to_string())
}

pub fn report(status: Option<&RuntimeStatusSnapshot>) -> String {
    let p = ProcessStats::sample();
    let mut text = format!(
        "FlashClip {} x64 | redacted diagnostics v1\nprivate_bytes={} working_set={} handles={}\n",
        env!("CARGO_PKG_VERSION"),
        value(p.private_bytes),
        value(p.working_set),
        value(p.handles)
    );
    let Some(s) = status else {
        text.push_str("scope=standalone_probe\n");
        for d in crate::display::enumerate_displays() {
            text.push_str(&format!(
                "display={}x{} hz={} primary={} hdr_active={} hdr_metadata={}\n",
                d.width,
                d.height,
                d.refresh_hz_rounded(),
                d.is_primary,
                d.hdr_active,
                d.hdr_profile.is_some()
            ));
        }
        return text;
    };
    let f = s.frames;
    let failure = match s.last_error.as_deref() {
        Some(e) if e.contains("HDR unsupported") => "hdr_unsupported",
        Some(e) if e.contains("GPU device lost") => "device_lost",
        Some(e) if e.contains("H.264") => "video_encoder",
        Some(e) if e.contains("AAC") => "audio_encoder",
        Some(_) => "other",
        None => "none",
    };
    text.push_str(&format!(
        "phase={} epoch={} saving={} last_failure={failure}\n",
        phase(&s.phase),
        s.epoch,
        s.saving_active
    ));
    text.push_str(&format!(
        "source={:?} {}x{} output={}x{} target_fps={} encoded_fps={:.2} hardware={} hdr_mapped={}\n",
        s.monitor_mode, s.source_width, s.source_height, s.output_width, s.output_height,
        s.target_fps, s.encoded_fps, s.is_hardware_encoder, s.hdr_warning
    ));
    text.push_str(&format!(
        "audio_requested={:?} effective={} mic={}\n",
        s.audio_mode,
        route(&s.audio_route),
        mic(&s.mic_status)
    ));
    text.push_str(&format!(
        "fresh={} duplicate={} submitted={} encoded={} dropped={} fresh_age_ms={} first_idr_ms={} idr_interval_ms={}\n",
        f.fresh, f.duplicates, f.submitted, f.encoded, s.dropped_video_ticks,
        value(f.last_fresh_ms), value(f.first_idr_ms), value(f.idr_interval_ms)
    ));
    text.push_str(&format!(
        "retained_s={:.3} requested_s={} gops={} charged_bytes={} detached_pins={} cap_bytes={} pressure_drops={}\n",
        s.buffered_secs, s.requested_secs, s.gop_count, s.charged_bytes, s.detached_bytes, s.cap_bytes, s.pressure_drops
    ));
    text.push_str(&format!(
        "gpu_local_bytes={} gpu_nonlocal_bytes={}\n",
        value(f.gpu_bytes.map(|g| g[0])),
        value(f.gpu_bytes.map(|g| g[1]))
    ));
    text
}

/// Compare like-for-like samples after the warm-up period.
pub fn check_growth(
    start: ProcessStats,
    end: ProcessStats,
    first: Option<[u64; 2]>,
    last: Option<[u64; 2]>,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    let (a, b) = start
        .handles
        .zip(end.handles)
        .context("Handle counters unavailable")?;
    ensure!(
        b.saturating_sub(a) <= 5,
        "Settled handle growth exceeds five"
    );
    let (gpu0, gpu1) = first.zip(last).context("GPU counters unavailable")?;
    let total = |gpu: [u64; 2]| gpu[0].saturating_add(gpu[1]);
    ensure!(
        total(gpu1).saturating_sub(total(gpu0)) <= 16 * 1024 * 1024,
        "Settled GPU growth exceeds 16 MiB"
    );
    Ok(())
}

/// Compare slot deltas after the first Ready sample. Startup losses remain
/// visible in the report but never dilute or inflate the steady-state rate.
pub fn check_steady_capture(
    start: &RuntimeStatusSnapshot,
    end: &RuntimeStatusSnapshot,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    ensure!(
        start.epoch == end.epoch && start.phase == Phase::Ready && end.phase == Phase::Ready,
        "Capture changed during sampling"
    );
    let submitted = end
        .frames
        .submitted
        .checked_sub(start.frames.submitted)
        .context("Submission counter reset")?;
    let dropped = end
        .dropped_video_ticks
        .checked_sub(start.dropped_video_ticks)
        .context("Drop counter reset")?;
    ensure!(
        end.frames.fresh > 0 && end.frames.encoded > start.frames.encoded && submitted > 0,
        "Missing video output"
    );
    let slots = u128::from(submitted) + u128::from(dropped);
    ensure!(
        u128::from(dropped) * 100 < slots,
        "Dropped {dropped} of {slots} steady slots (>=1%)"
    );
    Ok(())
}
