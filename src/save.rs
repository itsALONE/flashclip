use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;
use crossbeam_channel::{Receiver, Sender, bounded};
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::HSTRING;

use crate::capture::create_d3d11_device;
use crate::config::sanitize_game_name;
use crate::control_window::UiWakeHandle;
use crate::muxer::mux_snapshot_streaming_to_mp4;
use crate::ring_buffer::{HNS_PER_SEC, ReplaySnapshot};
use crate::runtime::{
    AppMfGuard, ClipboardStatus, ComThreadGuard, SaveErrorReport, SaveKind, SaveOutcome, UiEvent,
    next_export_job_id,
};
use crate::transcoder::{is_valid_discord_file_size, probe_mp4_file, transcode_for_discord_range};

static SAVE_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Minimum extra disk cushion (32 MiB) required above estimated clip payload before starting a write.
const MIN_FREE_DISK_CUSHION_BYTES: u64 = 32 * 1024 * 1024;

pub struct SaveJob {
    pub kind: SaveKind,
    pub privacy_revision: u64,
    pub snapshot: ReplaySnapshot,
    pub output_root: PathBuf,
    pub clipboard_seq: u32,
    pub play_chime_on_success: bool,
}

pub struct TrimExportJob {
    pub source_path: PathBuf,
    pub trim_start_hns: i64,
    pub trim_end_hns: i64,
    pub output_root: PathBuf,
    pub privacy_revision: u64,
    pub clipboard_seq: u32,
    pub play_chime_on_success: bool,
}

enum WorkerMsg {
    Run {
        job_id: u64,
        job: Box<SaveJob>,
    },
    RunTrim {
        job_id: u64,
        job: Box<TrimExportJob>,
    },
    Shutdown,
}

struct BusyFlagGuard {
    busy: Arc<AtomicBool>,
    active_job_id: Arc<AtomicU64>,
}

impl Drop for BusyFlagGuard {
    fn drop(&mut self) {
        self.active_job_id.store(0, Ordering::Release);
        self.busy.store(false, Ordering::Release);
    }
}

pub(crate) fn check_disk_space_available(dir: &Path, required_bytes: u64) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed creating output directory {}", dir.display()))?;
    unsafe {
        let dir_h = HSTRING::from(dir.as_os_str());
        let mut free_avail = 0u64;
        if GetDiskFreeSpaceExW(&dir_h, Some(&mut free_avail), None, None).is_ok() {
            let needed = required_bytes.saturating_add(MIN_FREE_DISK_CUSHION_BYTES);
            if free_avail < needed {
                bail!(
                    "Insufficient free disk space in {} ({} MiB available, {} MiB required)",
                    dir.display(),
                    free_avail / (1024 * 1024),
                    needed / (1024 * 1024)
                );
            }
        }
    }
    Ok(())
}

/// Allocates a unique same-directory temporary `*.partial.mp4` path owned exclusively by this save job.
fn allocate_unique_partial_path(dir: &Path, tag: &str) -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    let pid = std::process::id();
    let seq = SAVE_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".clip_{ts}_{tag}_{pid}_{seq}.partial.mp4"))
}

/// RAII guard for temporary `*.partial.mp4` export files.
/// Automatically deletes the temporary file on drop (covering early/late cancellation, transcode error,
/// verification failure, or atomic `MoveFileExW` publish failure) and is disarmed ONLY after atomic publish succeeds.
pub struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    #[inline]
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempCleanupOutcome {
    Removed,
    AlreadyAbsent,
    RemovedAfterRetry { attempts: u32 },
    Failed { last_error: String },
}

/// Deletes a temporary export file with brief bounded retries for transient Win32 sharing contention.
/// Ignores ONLY `io::ErrorKind::NotFound`; logs a clear diagnostic warning and returns `TempCleanupOutcome::Failed`
/// on any persistent non-`NotFound` deletion failure so failed cleanup is never silently hidden.
pub fn remove_temp_file_with_retry_using<F>(
    path: &Path,
    max_attempts: u32,
    retry_delay: Duration,
    mut remove_fn: F,
) -> TempCleanupOutcome
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let attempts = max_attempts.max(1);
    let mut last_err_msg = String::new();
    for attempt in 1..=attempts {
        match remove_fn(path) {
            Ok(()) => {
                return if attempt == 1 {
                    TempCleanupOutcome::Removed
                } else {
                    TempCleanupOutcome::RemovedAfterRetry { attempts: attempt }
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return TempCleanupOutcome::AlreadyAbsent;
            }
            Err(e) => {
                last_err_msg =
                    format!("{e} (kind={:?}, os_error={:?})", e.kind(), e.raw_os_error());
                if attempt < attempts && !retry_delay.is_zero() {
                    thread::sleep(retry_delay);
                }
            }
        }
    }
    log::warn!(
        "Failed deleting temporary export file '{}' after {} attempt(s): {}",
        path.display(),
        attempts,
        last_err_msg
    );
    TempCleanupOutcome::Failed {
        last_error: last_err_msg,
    }
}

pub fn cleanup_temp_export_file(path: &Path) -> TempCleanupOutcome {
    remove_temp_file_with_retry_using(path, 3, Duration::from_millis(8), |p| fs::remove_file(p))
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed && !self.path.as_os_str().is_empty() {
            let _ = cleanup_temp_export_file(&self.path);
        }
    }
}

#[inline]
pub fn ensure_export_not_cancelled(cancel_flag: Option<&AtomicBool>) -> Result<()> {
    if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
        bail!("Export cancelled before atomic publish");
    }
    Ok(())
}

/// Atomically publishes `partial_path` to a unique final filename in `dir` WITHOUT replacing any pre-existing file!
pub fn publish_partial_without_overwrite(
    partial_path: &Path,
    dir: &Path,
    stem_base: &str,
    suffix: &str,
) -> Result<PathBuf> {
    publish_partial_without_overwrite_with_limit(
        partial_path,
        dir,
        stem_base,
        suffix,
        None,
        1000,
        |_| {},
    )
}

fn publish_partial_without_overwrite_with_limit<F>(
    partial_path: &Path,
    dir: &Path,
    stem_base: &str,
    suffix: &str,
    cancel_flag: Option<&AtomicBool>,
    max_attempts: u32,
    mut on_before_attempt: F,
) -> Result<PathBuf>
where
    F: FnMut(u32),
{
    ensure_export_not_cancelled(cancel_flag)?;
    unsafe {
        let src_h = HSTRING::from(partial_path.as_os_str());
        for disambig in 0..max_attempts {
            on_before_attempt(disambig);
            // Re-check cancellation inside the retry loop immediately before EVERY candidate check & MoveFileExW!
            ensure_export_not_cancelled(cancel_flag)?;

            let file_name = if disambig == 0 {
                format!("{stem_base}{suffix}.mp4")
            } else {
                format!("{stem_base}{suffix}_{disambig}.mp4")
            };
            let dst = dir.join(file_name);
            if dst.exists() {
                continue;
            }

            ensure_export_not_cancelled(cancel_flag)?;
            let dst_h = HSTRING::from(dst.as_os_str());
            // Notice: NO MOVEFILE_REPLACE_EXISTING flag — Win32 guarantees existing files are never overwritten!
            match MoveFileExW(&src_h, &dst_h, MOVEFILE_WRITE_THROUGH) {
                Ok(()) => return Ok(dst),
                Err(_) if dst.exists() => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed publishing {} -> {}",
                            partial_path.display(),
                            dst.display()
                        )
                    });
                }
            }
        }
    }
    bail!("Exhausted filename disambiguators in {}", dir.display())
}

/// Re-checks `cancel_flag` before AND inside every retry iteration of atomic `MoveFileExW` publish.
/// On late/between-retry cancellation or any publish error, `temp_guard` drops armed and cleans up the temp file!
pub fn publish_guarded_partial_with_limit(
    temp_guard: TempFileGuard,
    dir: &Path,
    stem_base: &str,
    suffix: &str,
    cancel_flag: Option<&AtomicBool>,
    max_attempts: u32,
) -> Result<PathBuf> {
    publish_guarded_partial_with_hook(
        temp_guard,
        dir,
        stem_base,
        suffix,
        cancel_flag,
        max_attempts,
        |_| {},
    )
}

pub fn publish_guarded_partial_with_hook<F>(
    mut temp_guard: TempFileGuard,
    dir: &Path,
    stem_base: &str,
    suffix: &str,
    cancel_flag: Option<&AtomicBool>,
    max_attempts: u32,
    on_before_attempt: F,
) -> Result<PathBuf>
where
    F: FnMut(u32),
{
    let dst = publish_partial_without_overwrite_with_limit(
        temp_guard.path(),
        dir,
        stem_base,
        suffix,
        cancel_flag,
        max_attempts,
        on_before_attempt,
    )?;
    temp_guard.disarm();
    Ok(dst)
}

/// Executes a `SaveJob` synchronously (used both by the joinable MTA `SaveWorker` and by CLI smoke tests).
pub fn execute_save_job(job: SaveJob, cancel_flag: Option<&AtomicBool>) -> Result<SaveOutcome> {
    execute_save_job_with_id(next_export_job_id(), job, cancel_flag)
}

pub fn execute_save_job_with_id(
    job_id: u64,
    job: SaveJob,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SaveOutcome> {
    let t0 = Instant::now();
    let game_name = sanitize_game_name(&job.snapshot.game_name);
    let game_dir = job.output_root.join(&game_name);
    let stem_base = format!("clip_{}", Local::now().format("%Y%m%d_%H%M%S_%3f"));
    let expect_audio = job.snapshot.audio_config.is_some();

    match job.kind {
        SaveKind::FullReplay => {
            check_disk_space_available(
                &game_dir,
                (job.snapshot.total_payload_bytes as u64) + 4_000_000,
            )?;
            let partial_guard = TempFileGuard::new(allocate_unique_partial_path(&game_dir, "full"));

            mux_snapshot_streaming_to_mp4(job.snapshot, partial_guard.path(), cancel_flag)
                .context("Full Replay MP4 stream-copy mux failed")?;

            let probe = probe_mp4_file(partial_guard.path())
                .context("Full Replay MP4 verification probe failed")?;
            if expect_audio && !probe.has_audio {
                bail!("Full Replay MP4 lost expected audio track");
            }

            let final_master = publish_guarded_partial_with_limit(
                partial_guard,
                &game_dir,
                &stem_base,
                "",
                cancel_flag,
                1000,
            )?;

            Ok(SaveOutcome {
                job_id,
                kind: SaveKind::FullReplay,
                privacy_revision: job.privacy_revision,
                game_name,
                master_path: Some(final_master),
                master_bytes: Some(probe.file_bytes),
                share_path: None,
                share_bytes: None,
                share_plan: None,
                duration_secs: probe.duration_secs,
                elapsed_ms: t0.elapsed().as_millis(),
                clipboard: ClipboardStatus::NotRequested,
                play_chime: job.play_chime_on_success,
                warning: None,
            })
        }
        SaveKind::QuickDiscord => {
            let trim_preroll_hns = job.snapshot.trim_preroll_hns;
            let target_cut_duration_hns = job.snapshot.target_cut_duration_hns;
            let fallback_dur_secs = job.snapshot.target_cut_duration_secs;
            let est_bytes = (job.snapshot.total_payload_bytes as u64) + 12_000_000;

            check_disk_space_available(&game_dir, est_bytes)?;
            let src_guard =
                TempFileGuard::new(allocate_unique_partial_path(&game_dir, "quick_src"));

            // 1. Stream-copy short tail intermediate AND immediately drop `job.snapshot` so zero RAM blocks stay pinned during transcode!
            mux_snapshot_streaming_to_mp4(job.snapshot, src_guard.path(), cancel_flag)
                .context("Quick Discord intermediate mux failed")?;

            let src_probe = probe_mp4_file(src_guard.path())
                .context("Quick Discord intermediate MP4 invalid")?;

            // Fast-path reuse: if no IDR preroll trim is needed (<= 1 frame = ~17 ms) AND the finalized short stream-copy
            // already satisfies `0 < bytes < 9,500,000` with verified audio/video, publish it directly without re-encoding!
            if trim_preroll_hns <= 170_000
                && is_valid_discord_file_size(src_probe.file_bytes)
                && (!expect_audio || src_probe.has_audio)
            {
                let final_share = publish_guarded_partial_with_limit(
                    src_guard,
                    &game_dir,
                    &stem_base,
                    "_discord",
                    cancel_flag,
                    1000,
                )?;
                return Ok(SaveOutcome {
                    job_id,
                    kind: SaveKind::QuickDiscord,
                    privacy_revision: job.privacy_revision,
                    game_name,
                    master_path: None,
                    master_bytes: None,
                    share_path: Some(final_share.clone()),
                    share_bytes: Some(src_probe.file_bytes),
                    share_plan: None,
                    duration_secs: src_probe.duration_secs,
                    elapsed_ms: t0.elapsed().as_millis(),
                    clipboard: ClipboardStatus::ReadyToCopy {
                        path: final_share,
                        press_seq: job.clipboard_seq,
                    },
                    play_chime: job.play_chime_on_success,
                    warning: None,
                });
            }

            // 2. Transcode exact intended `[trim_preroll_hns, trim_preroll_hns + target_cut_duration_hns)` cut to `< 9,500,000` bytes:
            let discord_guard =
                TempFileGuard::new(allocate_unique_partial_path(&game_dir, "discord"));
            let trim_range = if trim_preroll_hns > 0 {
                Some((trim_preroll_hns, trim_preroll_hns + target_cut_duration_hns))
            } else {
                None
            };
            let d3d_dev = create_d3d11_device().ok().map(|(dev, _)| dev);

            let transcode_res = transcode_for_discord_range(
                src_guard.path(),
                discord_guard.path(),
                trim_range,
                fallback_dur_secs,
                d3d_dev.as_ref(),
                cancel_flag,
            );

            match transcode_res {
                Ok(plan) => {
                    let probe_res = probe_mp4_file(discord_guard.path());
                    match probe_res {
                        Ok(d_probe)
                            if is_valid_discord_file_size(d_probe.file_bytes)
                                && (!expect_audio || d_probe.has_audio) =>
                        {
                            let final_share = publish_guarded_partial_with_limit(
                                discord_guard,
                                &game_dir,
                                &stem_base,
                                "_discord",
                                cancel_flag,
                                1000,
                            )?;
                            // `src_guard` drops armed at scope exit, deleting the short intermediate cleanly!
                            drop(src_guard);

                            Ok(SaveOutcome {
                                job_id,
                                kind: SaveKind::QuickDiscord,
                                privacy_revision: job.privacy_revision,
                                game_name,
                                master_path: None,
                                master_bytes: None,
                                share_path: Some(final_share.clone()),
                                share_bytes: Some(d_probe.file_bytes),
                                share_plan: Some(plan),
                                duration_secs: d_probe.duration_secs,
                                elapsed_ms: t0.elapsed().as_millis(),
                                clipboard: ClipboardStatus::ReadyToCopy {
                                    path: final_share,
                                    press_seq: job.clipboard_seq,
                                },
                                play_chime: job.play_chime_on_success,
                                warning: None,
                            })
                        }
                        other => {
                            drop(discord_guard);
                            ensure_export_not_cancelled(cancel_flag)?;
                            let recovery = publish_guarded_partial_with_limit(
                                src_guard,
                                &game_dir,
                                &stem_base,
                                "_recovery",
                                cancel_flag,
                                1000,
                            )
                            .ok();
                            let reason = match other {
                                Ok(p) => format!(
                                    "Share verification failed (bytes={}, has_audio={})",
                                    p.file_bytes, p.has_audio
                                ),
                                Err(e) => format!("Share verification probe failed: {e:#}"),
                            };
                            Err(anyhow!(
                                "{reason}. Preserved short local recovery clip at {:?}",
                                recovery
                            ))
                        }
                    }
                }
                Err(e) => {
                    drop(discord_guard);
                    if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                        drop(src_guard);
                        return Err(e).context("Quick Discord export cancelled");
                    }
                    // Preserve usable short original as local recovery clip (never auto-copy oversized substitute!):
                    let recovery = publish_guarded_partial_with_limit(
                        src_guard,
                        &game_dir,
                        &stem_base,
                        "_recovery",
                        cancel_flag,
                        1000,
                    )
                    .ok();
                    Err(anyhow!(
                        "Discord compression failed ({e:#}). Local recovery clip preserved at {:?}",
                        recovery
                    ))
                }
            }
        }
        SaveKind::TrimDiscord => {
            bail!("SaveKind::TrimDiscord must be executed via execute_trim_job")
        }
    }
}

/// Executes a local file-to-Discord range trim synchronously (`IMFSourceReader` seek + decode preroll + PCM clip -> `< 9,500,000` byte MP4).
/// Strictly preserves `job.source_path` untouched on all success, cancellation, and failure paths.
pub fn execute_trim_job(
    job: TrimExportJob,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SaveOutcome> {
    execute_trim_job_with_id(next_export_job_id(), job, cancel_flag)
}

pub fn execute_trim_job_with_id(
    job_id: u64,
    job: TrimExportJob,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SaveOutcome> {
    let t0 = Instant::now();
    if !job.source_path.exists() {
        bail!(
            "Cannot trim missing source clip: {}",
            job.source_path.display()
        );
    }
    if job.trim_start_hns < 0 || job.trim_end_hns <= job.trim_start_hns {
        bail!(
            "Invalid trim range [{}, {}) hns",
            job.trim_start_hns,
            job.trim_end_hns
        );
    }

    let src_probe = probe_mp4_file(&job.source_path)
        .with_context(|| format!("Source MP4 cannot be read: {}", job.source_path.display()))?;

    let target_dir = job
        .source_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| job.output_root.join("Trimmed"));
    let game_name = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(sanitize_game_name)
        .unwrap_or_else(|| "Trimmed".to_string());

    check_disk_space_available(&target_dir, 16_000_000)?;
    let trim_guard = TempFileGuard::new(allocate_unique_partial_path(&target_dir, "trim_discord"));
    let cut_secs = ((job.trim_end_hns - job.trim_start_hns) as f64) / (HNS_PER_SEC as f64);
    let d3d_dev = create_d3d11_device().ok().map(|(dev, _)| dev);

    let plan = transcode_for_discord_range(
        &job.source_path,
        trim_guard.path(),
        Some((job.trim_start_hns, job.trim_end_hns)),
        cut_secs,
        d3d_dev.as_ref(),
        cancel_flag,
    )
    .context("Discord range trim failed (original clip preserved)")?;

    ensure_export_not_cancelled(cancel_flag)?;

    let d_probe =
        probe_mp4_file(trim_guard.path()).context("Trimmed Discord MP4 verification failed")?;

    if !is_valid_discord_file_size(d_probe.file_bytes) {
        bail!(
            "Trimmed MP4 exceeded strict <9,500,000 byte limit ({} bytes); choose a shorter cut",
            d_probe.file_bytes
        );
    }
    if src_probe.has_audio && !d_probe.has_audio {
        bail!("Trimmed Discord MP4 lost expected audio track");
    }

    let stem_base = format!("clip_{}", Local::now().format("%Y%m%d_%H%M%S_%3f"));
    let final_share = publish_guarded_partial_with_limit(
        trim_guard,
        &target_dir,
        &stem_base,
        "_trim_discord",
        cancel_flag,
        1000,
    )?;

    Ok(SaveOutcome {
        job_id,
        kind: SaveKind::TrimDiscord,
        privacy_revision: job.privacy_revision,
        game_name,
        master_path: Some(job.source_path),
        master_bytes: Some(src_probe.file_bytes),
        share_path: Some(final_share.clone()),
        share_bytes: Some(d_probe.file_bytes),
        share_plan: Some(plan),
        duration_secs: d_probe.duration_secs,
        elapsed_ms: t0.elapsed().as_millis(),
        clipboard: ClipboardStatus::ReadyToCopy {
            path: final_share,
            press_seq: job.clipboard_seq,
        },
        play_chime: job.play_chime_on_success,
        warning: None,
    })
}

/// Joinable single-flight MTA save worker admitting at most ONE export job at a time,
/// tracking the exact active `job_id` so targeted `request_cancel_job(job_id)` cancels only that job.
pub struct SaveWorker {
    tx: Sender<WorkerMsg>,
    busy_flag: Arc<AtomicBool>,
    active_job_id: Arc<AtomicU64>,
    pre_cancelled_job_id: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SaveWorker {
    pub fn spawn(ui_tx: Sender<UiEvent>, wake: Option<UiWakeHandle>) -> Self {
        let (tx, rx) = bounded::<WorkerMsg>(2);
        let busy_flag = Arc::new(AtomicBool::new(false));
        let active_job_id = Arc::new(AtomicU64::new(0));
        let pre_cancelled_job_id = Arc::new(AtomicU64::new(0));
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let busy_clone = Arc::clone(&busy_flag);
        let active_id_clone = Arc::clone(&active_job_id);
        let pre_cancel_clone = Arc::clone(&pre_cancelled_job_id);
        let cancel_clone = Arc::clone(&cancel_flag);

        let handle = thread::Builder::new()
            .name("flashclip-save-worker".into())
            .spawn(move || {
                let _com = ComThreadGuard::init(COINIT_MULTITHREADED);
                let _mf = AppMfGuard::acquire();
                run_save_loop(
                    rx,
                    busy_clone,
                    active_id_clone,
                    pre_cancel_clone,
                    cancel_clone,
                    ui_tx,
                    wake,
                );
            })
            .expect("Failed spawning joinable MTA save worker");

        Self {
            tx,
            busy_flag,
            active_job_id,
            pre_cancelled_job_id,
            cancel_flag,
            handle: Some(handle),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy_flag.load(Ordering::Acquire)
    }

    pub fn active_job_id(&self) -> u64 {
        self.active_job_id.load(Ordering::Acquire)
    }

    /// Attempts to admit a single save job. Rejects immediately without pinning a second snapshot if already busy!
    pub fn try_submit(&self, job: SaveJob) -> bool {
        self.try_submit_with_id(next_export_job_id(), job)
    }

    pub fn try_submit_with_id(&self, job_id: u64, job: SaveJob) -> bool {
        if self
            .busy_flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.active_job_id.store(job_id, Ordering::Release);
        self.cancel_flag.store(false, Ordering::Release);
        if self
            .tx
            .try_send(WorkerMsg::Run {
                job_id,
                job: Box::new(job),
            })
            .is_err()
        {
            self.active_job_id.store(0, Ordering::Release);
            self.busy_flag.store(false, Ordering::Release);
            return false;
        }
        true
    }

    /// Attempts to admit a single local-file trim export job under the same single-flight export cap.
    pub fn try_submit_trim(&self, job: TrimExportJob) -> bool {
        self.try_submit_trim_with_id(next_export_job_id(), job)
    }

    pub fn try_submit_trim_with_id(&self, job_id: u64, job: TrimExportJob) -> bool {
        if self
            .busy_flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.active_job_id.store(job_id, Ordering::Release);
        self.cancel_flag.store(false, Ordering::Release);
        if self
            .tx
            .try_send(WorkerMsg::RunTrim {
                job_id,
                job: Box::new(job),
            })
            .is_err()
        {
            self.active_job_id.store(0, Ordering::Release);
            self.busy_flag.store(false, Ordering::Release);
            return false;
        }
        true
    }

    pub fn request_cancel_active(&self) {
        self.cancel_flag.store(true, Ordering::Release);
    }

    /// Cancels strictly `target_job_id` (if currently active or queued before worker pickup),
    /// never cancelling an unrelated subsequent save job!
    pub fn request_cancel_job(&self, target_job_id: u64) -> bool {
        if target_job_id == 0 {
            return false;
        }
        self.pre_cancelled_job_id
            .store(target_job_id, Ordering::Release);
        if self.active_job_id.load(Ordering::Acquire) == target_job_id {
            self.cancel_flag.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn shutdown_and_join(&mut self, cancel_in_flight: bool) {
        if cancel_in_flight {
            self.cancel_flag.store(true, Ordering::Release);
        }
        let _ = self
            .tx
            .send_timeout(WorkerMsg::Shutdown, std::time::Duration::from_millis(250));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SaveWorker {
    fn drop(&mut self) {
        self.shutdown_and_join(false);
    }
}

fn run_save_loop(
    rx: Receiver<WorkerMsg>,
    busy_flag: Arc<AtomicBool>,
    active_job_id: Arc<AtomicU64>,
    pre_cancelled_job_id: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    ui_tx: Sender<UiEvent>,
    wake: Option<UiWakeHandle>,
) {
    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Shutdown => break,
            WorkerMsg::Run { job_id, job } => {
                let kind = job.kind;
                let outcome_res = {
                    let _busy_guard = BusyFlagGuard {
                        busy: Arc::clone(&busy_flag),
                        active_job_id: Arc::clone(&active_job_id),
                    };
                    if pre_cancelled_job_id.load(Ordering::Acquire) == job_id {
                        cancel_flag.store(true, Ordering::Release);
                    }
                    execute_save_job_with_id(job_id, *job, Some(&cancel_flag))
                        .map(Box::new)
                        .map_err(|e| SaveErrorReport {
                            job_id,
                            kind,
                            error: format!("{e:#}"),
                        })
                };
                let _ = ui_tx.send_timeout(
                    UiEvent::SaveCompleted(outcome_res),
                    std::time::Duration::from_millis(250),
                );
                if let Some(ref w) = wake {
                    w.wake();
                }
            }
            WorkerMsg::RunTrim { job_id, job } => {
                let outcome_res = {
                    let _busy_guard = BusyFlagGuard {
                        busy: Arc::clone(&busy_flag),
                        active_job_id: Arc::clone(&active_job_id),
                    };
                    if pre_cancelled_job_id.load(Ordering::Acquire) == job_id {
                        cancel_flag.store(true, Ordering::Release);
                    }
                    execute_trim_job_with_id(job_id, *job, Some(&cancel_flag))
                        .map(Box::new)
                        .map_err(|e| SaveErrorReport {
                            job_id,
                            kind: SaveKind::TrimDiscord,
                            error: format!("{e:#}"),
                        })
                };
                let _ = ui_tx.send_timeout(
                    UiEvent::SaveCompleted(outcome_res),
                    std::time::Duration::from_millis(250),
                );
                if let Some(ref w) = wake {
                    w.wake();
                }
            }
        }
    }
}
