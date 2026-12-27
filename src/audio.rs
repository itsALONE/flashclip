use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use parking_lot::{Condvar as ParkingCondvar, Mutex as ParkingMutex};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_ACCESSDENIED, FILETIME, PROPERTYKEY, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, EDataFlow, ERole, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows_core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, Ref, implement};

use crate::config::AudioMode;
use crate::encoder::AudioAacEncoder;
use crate::mixer::{RealTimeAudioMixer, decode_raw_bytes_to_stereo_f32};
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket};
use crate::runtime::{
    AppMfGuard, ComThreadGuard, EffectiveAudioRoute, EffectiveMicStatus, OwnedHandle,
};
use crate::timeline::qpc_now_hns;

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;
pub const TARGET_BITS_PER_SAMPLE: u16 = 16;

const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const DISCORD_RESCAN_INTERVAL: Duration = Duration::from_secs(2);

static ACTIVATION_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_PRIVACY_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Allocates a strictly positive, monotonically increasing sequence ID for `AudioControlEvent::PrivacyRouteChanged`.
#[inline]
pub fn next_privacy_event_seq() -> u64 {
    NEXT_PRIVACY_EVENT_SEQ.fetch_add(1, Ordering::AcqRel)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopFenceWaitResult {
    /// Outgoing audio worker session confirmed teardown up to `fence_seq` within the wait budget.
    Confirmed { fence_seq: u64 },
    /// Outgoing audio worker session has not yet confirmed `fence_seq` before `timeout` elapsed.
    TimedOut { fence_seq: u64 },
}

impl StopFenceWaitResult {
    #[inline]
    pub fn fence_seq(self) -> u64 {
        match self {
            Self::Confirmed { fence_seq } | Self::TimedOut { fence_seq } => fence_seq,
        }
    }

    #[inline]
    pub fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessNode {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
    pub creation_time_100ns: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordRootResolution {
    SingleRoot { pid: u32, creation_time_100ns: u64 },
    NotRunning,
    MultipleRoots { pids: Vec<u32> },
    Unverifiable { reason: String },
}

fn is_discord_exe_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("Discord.exe")
        || name.eq_ignore_ascii_case("DiscordPTB.exe")
        || name.eq_ignore_ascii_case("DiscordCanary.exe")
}

/// Pure, unit-testable Discord root resolver implementing strict privacy validation:
/// - Accepts ONLY a single unambiguous root Discord tree with a verified process creation timestamp.
/// - Returns `NotRunning`, `MultipleRoots`, or `Unverifiable` otherwise so `ExcludeDiscord` mutes safely rather than broadening capture.
pub fn resolve_single_discord_root(processes: &[ProcessNode]) -> DiscordRootResolution {
    let mut discord_map: HashMap<u32, &ProcessNode> = HashMap::new();
    for p in processes {
        if p.pid != 0 && is_discord_exe_name(p.exe_name.trim()) {
            discord_map.insert(p.pid, p);
        }
    }

    if discord_map.is_empty() {
        return DiscordRootResolution::NotRunning;
    }

    let mut roots: Vec<&ProcessNode> = discord_map
        .values()
        .copied()
        .filter(|node| !discord_map.contains_key(&node.parent_pid))
        .collect();
    roots.sort_by_key(|n| n.pid);

    match roots.as_slice() {
        [] => DiscordRootResolution::Unverifiable {
            reason: "Discord process tree cycle could not identify root".to_string(),
        },
        [root] => match root.creation_time_100ns {
            Some(ct) if ct > 0 => DiscordRootResolution::SingleRoot {
                pid: root.pid,
                creation_time_100ns: ct,
            },
            _ => DiscordRootResolution::Unverifiable {
                reason: format!(
                    "Cannot verify process creation time for Discord PID {}",
                    root.pid
                ),
            },
        },
        many => DiscordRootResolution::MultipleRoots {
            pids: many.iter().map(|n| n.pid).collect(),
        },
    }
}

pub fn query_process_creation_time_100ns(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let _guard = OwnedHandle::new(handle)?;
        let mut create_ft = FILETIME::default();
        let mut exit_ft = FILETIME::default();
        let mut kernel_ft = FILETIME::default();
        let mut user_ft = FILETIME::default();
        GetProcessTimes(
            handle,
            &mut create_ft,
            &mut exit_ft,
            &mut kernel_ft,
            &mut user_ft,
        )
        .ok()?;
        let ticks = ((create_ft.dwHighDateTime as u64) << 32) | (create_ft.dwLowDateTime as u64);
        if ticks > 0 { Some(ticks) } else { None }
    }
}

/// Pure fail-closed validator ensuring both `expected_creation_100ns` and `live_creation_100ns` are strictly non-zero
/// and identical, and the process has not exited (`exit_time_100ns == 0`).
#[inline]
pub fn verify_live_process_times(
    pid: u32,
    expected_creation_100ns: u64,
    live_creation_100ns: u64,
    exit_time_100ns: u64,
) -> bool {
    pid != 0
        && expected_creation_100ns != 0
        && live_creation_100ns != 0
        && live_creation_100ns == expected_creation_100ns
        && exit_time_100ns == 0
}

pub fn is_process_still_alive_with_creation_time(pid: u32, expected_creation_100ns: u64) -> bool {
    if pid == 0 || expected_creation_100ns == 0 {
        return false;
    }
    unsafe {
        let Ok(h_sync) = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        ) else {
            // If SYNCHRONIZE isn't granted, fall back to strict non-zero creation time + exit_ft == 0 check.
            return query_process_alive_via_times(pid, expected_creation_100ns);
        };
        let Some(guard) = OwnedHandle::new(h_sync) else {
            return false;
        };
        if WaitForSingleObject(guard.raw(), 0) == WAIT_OBJECT_0 {
            return false; // Process signaled exit!
        }
        query_process_alive_via_times(pid, expected_creation_100ns)
    }
}

fn query_process_alive_via_times(pid: u32, expected_creation_100ns: u64) -> bool {
    if pid == 0 || expected_creation_100ns == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let Some(_guard) = OwnedHandle::new(handle) else {
            return false;
        };
        let mut create_ft = FILETIME::default();
        let mut exit_ft = FILETIME::default();
        let mut kernel_ft = FILETIME::default();
        let mut user_ft = FILETIME::default();
        if GetProcessTimes(
            handle,
            &mut create_ft,
            &mut exit_ft,
            &mut kernel_ft,
            &mut user_ft,
        )
        .is_err()
        {
            return false;
        }
        let ct = ((create_ft.dwHighDateTime as u64) << 32) | (create_ft.dwLowDateTime as u64);
        let et = ((exit_ft.dwHighDateTime as u64) << 32) | (exit_ft.dwLowDateTime as u64);
        verify_live_process_times(pid, expected_creation_100ns, ct, et)
    }
}

pub fn scan_live_discord_root() -> DiscordRootResolution {
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return DiscordRootResolution::Unverifiable {
                reason: "Toolhelp snapshot unavailable".to_string(),
            };
        };
        let Some(_snap_guard) = OwnedHandle::new(snap) else {
            return DiscordRootResolution::Unverifiable {
                reason: "Invalid Toolhelp handle".to_string(),
            };
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let mut nodes = Vec::new();
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul_pos = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                if is_discord_exe_name(exe_name.trim()) {
                    let ct = query_process_creation_time_100ns(entry.th32ProcessID);
                    nodes.push(ProcessNode {
                        pid: entry.th32ProcessID,
                        parent_pid: entry.th32ParentProcessID,
                        exe_name,
                        creation_time_100ns: ct,
                    });
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }

        resolve_single_discord_root(&nodes)
    }
}

/// Generation-tagged completion handler that ONLY signals readiness; `GetActivateResult` is retrieved
/// strictly ONCE on the owning audio worker thread (ignoring late completions after timeout).
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct GenerationActivationHandler {
    generation: u64,
    shared: Arc<(Mutex<Option<u64>>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for GenerationActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(self.generation);
            cvar.notify_all();
        }
        Ok(())
    }
}

/// Notification client detecting default render/capture audio endpoint switches and hot-unplug events.
#[implement(IMMNotificationClient)]
struct EndpointChangeMonitor {
    render_changed_flag: Arc<AtomicBool>,
    mic_change_seq: Arc<AtomicU64>,
}

impl IMMNotificationClient_Impl for EndpointChangeMonitor_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        self.render_changed_flag.store(true, Ordering::Release);
        self.mic_change_seq.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        self.mic_change_seq.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        self.render_changed_flag.store(true, Ordering::Release);
        self.mic_change_seq.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        if role == eConsole {
            if flow == eRender {
                self.render_changed_flag.store(true, Ordering::Release);
            } else if flow == eCapture {
                self.mic_change_seq.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

fn target_pcm_waveformat() -> WAVEFORMATEX {
    let block_align = TARGET_CHANNELS * (TARGET_BITS_PER_SAMPLE / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: TARGET_CHANNELS,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: TARGET_BITS_PER_SAMPLE,
        cbSize: 0,
    }
}

fn activate_process_loopback_client(
    target_pid: u32,
    mode: PROCESS_LOOPBACK_MODE,
) -> Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            ..Default::default()
        };
        params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: target_pid,
            ProcessLoopbackMode: mode,
        };

        let blob_size = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
        let blob_ptr = CoTaskMemAlloc(blob_size);
        if blob_ptr.is_null() {
            bail!("CoTaskMemAlloc failed for AUDIOCLIENT_ACTIVATION_PARAMS");
        }
        ptr::write_unaligned(blob_ptr as *mut AUDIOCLIENT_ACTIVATION_PARAMS, params);

        let mut propvar = PROPVARIANT::default();
        {
            let inner = &mut *propvar.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob.cbSize = blob_size as u32;
            inner.Anonymous.blob.pBlobData = blob_ptr.cast();
        }

        let generation = ACTIVATION_GENERATION.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new((Mutex::new(None), Condvar::new()));
        let handler: IActivateAudioInterfaceCompletionHandler = GenerationActivationHandler {
            generation,
            shared: Arc::clone(&shared),
        }
        .into();

        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&propvar),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync failed")?;

        let (lock, cvar) = &*shared;
        let guard = lock
            .lock()
            .map_err(|_| anyhow!("Activation mutex poisoned"))?;
        let (guard, timeout) = cvar
            .wait_timeout_while(guard, Duration::from_millis(1500), |done_gen| {
                *done_gen != Some(generation)
            })
            .map_err(|_| anyhow!("Activation condvar poisoned"))?;

        if timeout.timed_out() || *guard != Some(generation) {
            bail!("Process loopback activation timed out");
        }
        drop(guard);

        // Retrieve GetActivateResult strictly ONCE on this owning audio worker thread:
        let mut activate_hr = HRESULT(0);
        let mut activated_unk = None;
        op.GetActivateResult(&mut activate_hr, &mut activated_unk)
            .context("IActivateAudioInterfaceAsyncOperation::GetActivateResult failed")?;
        activate_hr
            .ok()
            .context("Process loopback activation returned inner failure HRESULT")?;

        let unk = activated_unk.context("GetActivateResult returned null interface")?;
        unk.cast::<IAudioClient>()
            .context("Failed casting activated interface to IAudioClient")
    }
}

#[derive(Clone, Copy, Debug)]
enum SourceSampleKind {
    I16,
    F32,
}

#[derive(Clone, Copy, Debug)]
struct SourceAudioFormat {
    sample_rate: u32,
    channels: usize,
    bytes_per_frame: usize,
    kind: SourceSampleKind,
}

fn parse_waveformat(wf: *const WAVEFORMATEX) -> Result<SourceAudioFormat> {
    unsafe {
        let base = ptr::read_unaligned(wf);
        let tag = base.wFormatTag as u32;
        let channels = base.nChannels as usize;
        let sample_rate = base.nSamplesPerSec;
        let bits = base.wBitsPerSample;
        let bytes_per_frame = base.nBlockAlign as usize;

        if channels == 0 || sample_rate == 0 || bytes_per_frame == 0 {
            bail!("Invalid WAVEFORMATEX dimensions");
        }

        let kind = if tag == WAVE_FORMAT_PCM && bits == 16 {
            SourceSampleKind::I16
        } else if tag == 3 && bits == 32 {
            SourceSampleKind::F32
        } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
            let ext = ptr::read_unaligned(wf as *const WAVEFORMATEXTENSIBLE);
            let sub = ext.SubFormat;
            if sub == SUBTYPE_IEEE_FLOAT && bits == 32 {
                SourceSampleKind::F32
            } else if sub == SUBTYPE_PCM && bits == 16 {
                SourceSampleKind::I16
            } else {
                bail!("Unsupported WAVEFORMATEXTENSIBLE subtype/bits ({bits})");
            }
        } else {
            bail!("Unsupported WAVEFORMATEX tag={tag} bits={bits}");
        };

        Ok(SourceAudioFormat {
            sample_rate,
            channels,
            bytes_per_frame,
            kind,
        })
    }
}

fn decode_raw_to_stereo_f32(raw: &[u8], frames: usize, fmt: SourceAudioFormat) -> Vec<f32> {
    decode_raw_bytes_to_stereo_f32(
        raw,
        frames,
        fmt.bytes_per_frame,
        fmt.channels,
        matches!(fmt.kind, SourceSampleKind::F32),
    )
}

struct ActiveWasapiStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    fmt: SourceAudioFormat,
    event: OwnedHandle,
    watched_pid: Option<(u32, u64)>,
    uses_default_endpoint: bool,
    opened_endpoint_id: Option<String>,
}

impl Drop for ActiveWasapiStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn initialize_started_process_client(
    client: IAudioClient,
    watched_pid: Option<(u32, u64)>,
) -> Result<ActiveWasapiStream> {
    unsafe {
        let raw_ev = CreateEventW(None, false, false, None)
            .context("CreateEventW for WASAPI loopback failed")?;
        let event = OwnedHandle::new(raw_ev)
            .ok_or_else(|| anyhow!("CreateEventW returned invalid HANDLE"))?;

        let desired_fmt = target_pcm_waveformat();
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                200_000, // 20 ms buffer in hns
                0,
                &desired_fmt,
                None,
            )
            .context("Process Loopback IAudioClient::Initialize failed")?;
        client
            .SetEventHandle(event.raw())
            .context("Process Loopback SetEventHandle failed")?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .context("Process Loopback GetService<IAudioCaptureClient> failed")?;

        // Explicitly confirm Start() before reporting route active!
        client
            .Start()
            .context("Process Loopback IAudioClient::Start failed")?;

        Ok(ActiveWasapiStream {
            client,
            capture,
            fmt: SourceAudioFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as usize,
                bytes_per_frame: 4,
                kind: SourceSampleKind::I16,
            },
            event,
            watched_pid,
            uses_default_endpoint: false,
            opened_endpoint_id: None,
        })
    }
}

fn initialize_default_endpoint_stream() -> Result<ActiveWasapiStream> {
    unsafe {
        let raw_ev = CreateEventW(None, false, false, None)
            .context("CreateEventW for endpoint loopback failed")?;
        let event = OwnedHandle::new(raw_ev)
            .ok_or_else(|| anyhow!("CreateEventW returned invalid HANDLE"))?;

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let endpoint = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("No default audio render endpoint")?;

        let desired_fmt = target_pcm_waveformat();
        let autoconvert_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
        if client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                autoconvert_flags,
                200_000,
                0,
                &desired_fmt,
                None,
            )
            .is_ok()
            && client.SetEventHandle(event.raw()).is_ok()
            && let Ok(capture) = client.GetService::<IAudioCaptureClient>()
            && client.Start().is_ok()
        {
            return Ok(ActiveWasapiStream {
                client,
                capture,
                fmt: SourceAudioFormat {
                    sample_rate: TARGET_SAMPLE_RATE,
                    channels: TARGET_CHANNELS as usize,
                    bytes_per_frame: 4,
                    kind: SourceSampleKind::I16,
                },
                event,
                watched_pid: None,
                uses_default_endpoint: true,
                opened_endpoint_id: None,
            });
        }

        // Native MixFormat fallback with continuous fractional resampler:
        let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
        let mix_ptr = client.GetMixFormat()?;
        let fmt_res = parse_waveformat(mix_ptr);
        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            200_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr.cast()));

        let fmt = fmt_res?;
        init_res.context("Endpoint MixFormat Initialize failed")?;
        client.SetEventHandle(event.raw())?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;

        Ok(ActiveWasapiStream {
            client,
            capture,
            fmt,
            event,
            watched_pid: None,
            uses_default_endpoint: true,
            opened_endpoint_id: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameAudioTarget {
    pub pid: u32,
    pub create_time_100ns: u64,
    pub exe_stem: String,
    pub game_name: String,
}

impl GameAudioTarget {
    #[inline]
    pub fn is_verified(&self) -> bool {
        self.pid != 0 && self.create_time_100ns != 0
    }
}

/// Fail-closed verifier for `AudioMode::GameOnly` targets:
/// - Rejects `pid == 0` or `create_time_100ns == 0` unconditionally (never matches an unverified process).
/// - When `pinned_exe_stem` is `Some(pin)`, rejects any target whose `exe_stem` does not match `pin`.
/// - Requires `query_live_ct(pid)` to return a non-zero timestamp identical to `target.create_time_100ns`.
pub fn verify_game_audio_target_with<F>(
    target: Option<&GameAudioTarget>,
    pinned_exe_stem: Option<&str>,
    query_live_ct: F,
) -> Option<(u32, u64, String)>
where
    F: FnOnce(u32) -> Option<u64>,
{
    let t = target?;
    if !t.is_verified() {
        return None;
    }
    if let Some(pin) = pinned_exe_stem.map(str::trim).filter(|s| !s.is_empty())
        && !t.exe_stem.trim().eq_ignore_ascii_case(pin)
    {
        return None;
    }
    let live_ct = query_live_ct(t.pid)?;
    if live_ct == 0 || live_ct != t.create_time_100ns {
        return None;
    }
    Some((t.pid, live_ct, t.game_name.clone()))
}

/// Opens the requested `AudioMode` strictly adhering to the Section 2.4 privacy rules:
/// - `ExcludeDiscord` NEVER falls back to unrestricted endpoint capture; if Discord is closed, ambiguous, or activation fails, render audio is muted (`MutedExclusionUnavailable`).
/// - `IncludeAll` prefers process loopback excluding FlashClip's own PID (capturing across playback devices while omitting FlashClip's chime), with labeled `DefaultEndpointLoopback` fallback.
/// - `GameOnly` captures ONLY the verified non-zero `(pid, create_time_100ns)` game tree (and strictly respects `pinned_exe_stem`), failing closed when absent or mismatched.
/// - `VideoOnly` opens no audio devices.
fn open_route(
    mode: AudioMode,
    game_target: Option<&GameAudioTarget>,
    pinned_exe_stem: Option<&str>,
) -> (Option<ActiveWasapiStream>, EffectiveAudioRoute) {
    match mode {
        AudioMode::VideoOnly => (None, EffectiveAudioRoute::VideoOnly),
        AudioMode::ExcludeDiscord => match scan_live_discord_root() {
            DiscordRootResolution::SingleRoot {
                pid,
                creation_time_100ns,
            } => {
                match activate_process_loopback_client(
                    pid,
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                )
                .and_then(|c| {
                    initialize_started_process_client(c, Some((pid, creation_time_100ns)))
                }) {
                    Ok(stream) => (Some(stream), EffectiveAudioRoute::ExcludingDiscord { pid }),
                    Err(e) => {
                        log::warn!("Discord exclusion activation failed (muting render): {e:#}");
                        (
                            None,
                            EffectiveAudioRoute::MutedExclusionUnavailable {
                                reason: "Exclusion activation failed".to_string(),
                            },
                        )
                    }
                }
            }
            DiscordRootResolution::NotRunning => (
                None,
                EffectiveAudioRoute::MutedExclusionUnavailable {
                    reason: "Discord not running".to_string(),
                },
            ),
            DiscordRootResolution::MultipleRoots { .. } => (
                None,
                EffectiveAudioRoute::MutedExclusionUnavailable {
                    reason: "Multiple Discord roots".to_string(),
                },
            ),
            DiscordRootResolution::Unverifiable { reason } => (
                None,
                EffectiveAudioRoute::MutedExclusionUnavailable { reason },
            ),
        },
        AudioMode::IncludeAll => {
            let self_pid = std::process::id();
            if let Ok(client) = activate_process_loopback_client(
                self_pid,
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            ) && let Ok(stream) = initialize_started_process_client(client, None)
            {
                return (Some(stream), EffectiveAudioRoute::IncludingAllExcludingSelf);
            }
            match initialize_default_endpoint_stream() {
                Ok(stream) => (Some(stream), EffectiveAudioRoute::DefaultEndpointLoopback),
                Err(_) => (
                    None,
                    EffectiveAudioRoute::MutedExclusionUnavailable {
                        reason: "No playback device".to_string(),
                    },
                ),
            }
        }
        AudioMode::GameOnly => {
            if let Some((pid, verified_ct, game_name)) = verify_game_audio_target_with(
                game_target,
                pinned_exe_stem,
                query_process_creation_time_100ns,
            ) && let Ok(client) = activate_process_loopback_client(
                pid,
                PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            ) && is_process_still_alive_with_creation_time(pid, verified_ct)
                && let Ok(stream) =
                    initialize_started_process_client(client, Some((pid, verified_ct)))
            {
                return (
                    Some(stream),
                    EffectiveAudioRoute::GameOnly { pid, game_name },
                );
            }
            let waiting_route = match pinned_exe_stem.map(str::trim).filter(|s| !s.is_empty()) {
                Some(pin) => EffectiveAudioRoute::WaitingForPinnedGame {
                    pinned_stem: pin.to_string(),
                },
                None => EffectiveAudioRoute::WaitingForGameAudio,
            };
            (None, waiting_route)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicEndpointCandidate {
    pub endpoint_id: String,
    pub friendly_name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MicSessionSpec {
    pub enabled: bool,
    pub muted: bool,
    pub endpoint_id: String,
    pub system_gain: f32,
    pub mic_gain: f32,
}

impl Default for MicSessionSpec {
    fn default() -> Self {
        Self {
            enabled: false,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        }
    }
}

fn read_imm_device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id_pwstr = device.GetId().ok()?;
        if id_pwstr.is_null() {
            return None;
        }
        let s = id_pwstr.to_string().ok();
        CoTaskMemFree(Some(id_pwstr.0.cast()));
        s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    }
}

fn read_imm_device_friendly_name(device: &IMMDevice) -> String {
    unsafe {
        if let Ok(store) = device.OpenPropertyStore(STGM_READ)
            && let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName)
        {
            let inner = &*prop.Anonymous.Anonymous;
            if inner.vt == VT_LPWSTR {
                let pwsz = inner.Anonymous.pwszVal;
                if !pwsz.is_null()
                    && let Ok(name) = pwsz.to_string()
                {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    "Microphone".to_string()
}

/// Enumerates active WASAPI `eCapture` microphone endpoints with friendly display labels.
pub fn enumerate_mic_endpoints() -> Vec<MicEndpointCandidate> {
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED);
    let mut out = Vec::new();
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };
        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|d| read_imm_device_id(&d));

        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = collection.GetCount().unwrap_or(0);
        for idx in 0..count {
            if let Ok(dev) = collection.Item(idx)
                && let Some(id) = read_imm_device_id(&dev)
            {
                let friendly_name = read_imm_device_friendly_name(&dev);
                let is_default = default_id
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&id));
                out.push(MicEndpointCandidate {
                    endpoint_id: id,
                    friendly_name,
                    is_default,
                });
            }
        }
    }
    out
}

/// Pure policy helper classifying microphone failure reasons without ever silently broadening to another private input.
pub fn classify_mic_open_error(explicit_endpoint_selected: bool, hr: HRESULT) -> String {
    if hr == E_ACCESSDENIED {
        "Mic access denied".to_string()
    } else if explicit_endpoint_selected {
        "Selected mic disconnected".to_string()
    } else {
        "No microphone available".to_string()
    }
}

/// Opens the user-opted-in WASAPI shared-mode `eCapture` microphone stream:
/// - When `!spec.enabled`, immediately returns `(None, EffectiveMicStatus::Off)` without touching `eCapture`.
/// - When `spec.endpoint_id` is explicit (non-empty), opens ONLY that exact `IMMDevice` (verifying `DEVICE_STATE_ACTIVE`)
///   and NEVER silently falls back to a different private microphone!
fn open_mic_stream(spec: &MicSessionSpec) -> (Option<ActiveWasapiStream>, EffectiveMicStatus) {
    if !spec.enabled {
        return (None, EffectiveMicStatus::Off);
    }

    let explicit_id = spec.endpoint_id.trim();
    let is_explicit = !explicit_id.is_empty();

    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return (
                None,
                EffectiveMicStatus::Unavailable {
                    reason: "Audio enumerator unavailable".to_string(),
                },
            );
        };

        let endpoint_res = if is_explicit {
            let id_h = HSTRING::from(explicit_id);
            match enumerator.GetDevice(&id_h) {
                Ok(dev) => match dev.GetState() {
                    Ok(state) if state == DEVICE_STATE_ACTIVE => Ok(dev),
                    _ => Err(windows_core::Error::from_hresult(HRESULT(
                        0x80070490u32 as i32,
                    ))),
                },
                Err(e) => Err(e),
            }
        } else {
            enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)
        };

        let endpoint = match endpoint_res {
            Ok(ep) => ep,
            Err(e) => {
                return (
                    None,
                    EffectiveMicStatus::Unavailable {
                        reason: classify_mic_open_error(is_explicit, e.code()),
                    },
                );
            }
        };

        let friendly_label = read_imm_device_friendly_name(&endpoint);
        let opened_endpoint_id = read_imm_device_id(&endpoint);
        let Ok(raw_ev) = CreateEventW(None, false, false, None) else {
            return (
                None,
                EffectiveMicStatus::Unavailable {
                    reason: "Event creation failed".to_string(),
                },
            );
        };
        let Some(event) = OwnedHandle::new(raw_ev) else {
            return (
                None,
                EffectiveMicStatus::Unavailable {
                    reason: "Invalid event handle".to_string(),
                },
            );
        };

        // 1. Prefer native shared MixFormat so mono/44.1kHz/48kHz/96kHz USB mics open natively without APO rejection:
        let client_res = endpoint.Activate::<IAudioClient>(CLSCTX_ALL, None);
        let client = match client_res {
            Ok(c) => c,
            Err(e) => {
                return (
                    None,
                    EffectiveMicStatus::Unavailable {
                        reason: classify_mic_open_error(is_explicit, e.code()),
                    },
                );
            }
        };

        if let Ok(mix_ptr) = client.GetMixFormat() {
            let fmt_res = parse_waveformat(mix_ptr);
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                200_000, // 20 ms
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr.cast()));

            if let (Ok(fmt), Ok(())) = (fmt_res, init_res)
                && client.SetEventHandle(event.raw()).is_ok()
                && let Ok(capture) = client.GetService::<IAudioCaptureClient>()
            {
                match client.Start() {
                    Ok(()) => {
                        return (
                            Some(ActiveWasapiStream {
                                client,
                                capture,
                                fmt,
                                event,
                                watched_pid: None,
                                uses_default_endpoint: !is_explicit,
                                opened_endpoint_id: opened_endpoint_id.clone(),
                            }),
                            EffectiveMicStatus::Active {
                                device_label: friendly_label,
                                muted: spec.muted,
                            },
                        );
                    }
                    Err(e) => {
                        return (
                            None,
                            EffectiveMicStatus::Unavailable {
                                reason: classify_mic_open_error(is_explicit, e.code()),
                            },
                        );
                    }
                }
            }
        }

        // 2. Fallback: 48 kHz PCM shared-mode autoconvert:
        if let Ok(client2) = endpoint.Activate::<IAudioClient>(CLSCTX_ALL, None) {
            let desired_fmt = target_pcm_waveformat();
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if let Err(e) = client2.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                200_000,
                0,
                &desired_fmt,
                None,
            ) {
                return (
                    None,
                    EffectiveMicStatus::Unavailable {
                        reason: classify_mic_open_error(is_explicit, e.code()),
                    },
                );
            }
            if client2.SetEventHandle(event.raw()).is_ok()
                && let Ok(capture) = client2.GetService::<IAudioCaptureClient>()
            {
                match client2.Start() {
                    Ok(()) => {
                        return (
                            Some(ActiveWasapiStream {
                                client: client2,
                                capture,
                                fmt: SourceAudioFormat {
                                    sample_rate: TARGET_SAMPLE_RATE,
                                    channels: TARGET_CHANNELS as usize,
                                    bytes_per_frame: 4,
                                    kind: SourceSampleKind::I16,
                                },
                                event,
                                watched_pid: None,
                                uses_default_endpoint: !is_explicit,
                                opened_endpoint_id: opened_endpoint_id.clone(),
                            }),
                            EffectiveMicStatus::Active {
                                device_label: friendly_label,
                                muted: spec.muted,
                            },
                        );
                    }
                    Err(e) => {
                        return (
                            None,
                            EffectiveMicStatus::Unavailable {
                                reason: classify_mic_open_error(is_explicit, e.code()),
                            },
                        );
                    }
                }
            }
        }

        (
            None,
            EffectiveMicStatus::Unavailable {
                reason: "Mic initialization failed".to_string(),
            },
        )
    }
}

fn query_default_mic_endpoint_id() -> Option<String> {
    unsafe {
        let enumerator =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .ok()?;
        let dev = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()?;
        read_imm_device_id(&dev)
    }
}

/// Pure generation/epoch guard certifying whether a microphone capture stream is still permitted to open or remain attached.
/// Prevents a slow `IMMDevice::Activate` / `IAudioClient::Initialize` from opening or keeping a microphone alive
/// after the user disabled/stopped the stream or rotated to a new privacy epoch/generation!
#[inline]
pub fn should_admit_mic_open_for_token(
    stop_flag: bool,
    stream_enabled: bool,
    live_epoch: u64,
    expected_epoch: u64,
    live_generation: u64,
    expected_generation: u64,
    live_mic_enabled: bool,
) -> bool {
    !stop_flag
        && stream_enabled
        && expected_epoch != 0
        && live_epoch == expected_epoch
        && live_generation == expected_generation
        && live_mic_enabled
}

#[derive(Debug, Clone)]
pub enum AudioWorkerCmd {
    StartEpoch {
        epoch: u64,
        mode: AudioMode,
        bitrate_bps: u32,
        game_target: Option<GameAudioTarget>,
        pinned_exe_stem: Option<String>,
    },
    StartEpochWithMix {
        epoch: u64,
        mode: AudioMode,
        bitrate_bps: u32,
        game_target: Option<GameAudioTarget>,
        pinned_exe_stem: Option<String>,
        mic: MicSessionSpec,
    },
    UpdateMixParams {
        system_gain: f32,
        mic_gain: f32,
        mic_muted: bool,
    },
    SetVideoOrigin {
        epoch: u64,
        origin_qpc_hns: i64,
    },
    SetFocusGracePaused {
        epoch: u64,
        paused: bool,
        added_paused_delta_hns: i64,
    },
    SimulateRouteInvalidated {
        epoch: u64,
        reason: String,
    },
    SimulateMicDisconnected {
        epoch: u64,
        reason: String,
    },
    SimulateDefaultMicChanged {
        epoch: u64,
        reason: String,
    },
    /// Test hook triggering BOTH `render_endpoint_changed = true` AND `capture_endpoint_changed = true`
    /// in the same audio-worker iteration with an active default mic switching to `new_default_mic_id`.
    SimulateSimultaneousRenderAndMicChange {
        epoch: u64,
        new_default_mic_id: String,
    },
    /// Test hook simulating a default-mic change notification arriving in the race window AFTER the initial mic poll
    /// and RIGHT BEFORE the render-output endpoint invalidation/rebuild check runs in the same cycle.
    SimulateMicChangeRightBeforeRenderRebuild {
        epoch: u64,
        new_default_mic_id: String,
    },
    /// Test hook updating `WorkerMicPrivacyTracker`'s simulated default mic state (even while idle between
    /// `StopStream` and `StartEpochWithMix`) and optionally incrementing `mic_change_seq`.
    SimulateInjectMicNotification {
        new_default_mic_id: Option<String>,
        force_mic_open_failure: bool,
        bump_mic_change_seq: bool,
    },
    /// Test hook simulating a default-mic change notification (`mic_change_seq` bump + `new_default_mic_id`)
    /// arriving AFTER the pre-rebuild mic check (`1b`) and BEFORE the render-output rebuild completes.
    SimulateMicChangeBetweenPreCheckAndRenderRebuild {
        epoch: u64,
        previous_active_mic_id: Option<String>,
        new_default_mic_id: String,
    },
    /// Test hook emitting `PrivacyRouteChanged` for `epoch` while arming an `EncoderFailed` for `epoch`
    /// to fire during outgoing session teardown (after `PrivacyRouteChanged` is drained and before stop completes).
    SimulatePrivacyChangeWithLateStopEncodeFailure {
        epoch: u64,
        reason: String,
        encode_error: String,
    },
    /// Test hook emitting non-privacy `RouteInvalidated` for `epoch` while arming an `EncoderFailed` for `epoch`
    /// to fire during outgoing session teardown (verifying non-privacy pipeline rebuild retiring-epoch tracking).
    SimulateRouteInvalidatedWithLateStopEncodeFailure {
        epoch: u64,
        reason: String,
        encode_error: String,
    },
    /// Test hook simulating a default microphone present in Windows (`default_mic_id`) that repeatedly fails
    /// to open (`unavailable/denied`) across accelerated `retry_interval_ms` retry ticks.
    SimulatePersistentMicOpenFailure {
        epoch: u64,
        default_mic_id: String,
        retry_interval_ms: u64,
    },
    SimulateRuntimeEncodeFailure {
        epoch: u64,
        error: String,
    },
    StopStream,
    /// Stops the active audio stream AND resets the worker's default-mic privacy baseline because the supervisor
    /// has already rotated `privacy_revision` and flushed buffered history.
    StopStreamResetPrivacy,
    Shutdown,
}

/// High-volume compressed AAC audio packet message carried on its own bounded data queue.
#[derive(Debug, Clone)]
pub struct AudioPacketMsg {
    pub epoch: u64,
    pub packet: EncodedPacket,
}

/// Low-frequency audio control/state transitions delivered over a dedicated lossless `AudioControlMailbox`
/// completely decoupled from AAC packet backpressure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioControlEvent {
    EpochFormat {
        epoch: u64,
        config: Option<AudioCodecConfig>,
        route: EffectiveAudioRoute,
    },
    MicStatusChanged {
        epoch: u64,
        status: EffectiveMicStatus,
    },
    /// Emitted when an active default microphone device changes underneath an open session, requiring the supervisor
    /// to bump `privacy_revision` and rotate/flush the replay epoch so prior mic recordings are isolated!
    /// Carries a monotonic `privacy_event_seq` so the supervisor honors it even if `*epoch` already advanced
    /// for a non-privacy `RouteInvalidated` rebuild.
    PrivacyRouteChanged {
        epoch: u64,
        privacy_event_seq: u64,
        reason: String,
    },
    RouteInvalidated {
        epoch: u64,
        reason: String,
    },
    EncoderFailed {
        epoch: u64,
        error: String,
    },
}

impl AudioControlEvent {
    pub fn epoch(&self) -> u64 {
        match self {
            Self::EpochFormat { epoch, .. }
            | Self::MicStatusChanged { epoch, .. }
            | Self::PrivacyRouteChanged { epoch, .. }
            | Self::RouteInvalidated { epoch, .. }
            | Self::EncoderFailed { epoch, .. } => *epoch,
        }
    }
}

const MAX_RETAINED_FAILURE_REASONS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPrivacyRouteChange {
    epoch: u64,
    privacy_event_seq: u64,
    reason: String,
}

#[derive(Default)]
struct AudioControlMailboxState {
    /// Latest epoch for coalesceable routine health/route events (`EpochFormat`, `MicStatusChanged`, `RouteInvalidated`).
    /// Completely isolated from `pending_privacy_change` and `failed_epochs`.
    routine_epoch: u64,
    epoch_format: Option<AudioControlEvent>,
    mic_status: Option<AudioControlEvent>,
    route_invalidated: Option<AudioControlEvent>,
    /// Single strictly lossless O(1) slot holding the highest-sequence pending `PrivacyRouteChanged` event.
    /// Never calls `pop_front()` and never loses a privacy boundary regardless of burst size.
    pending_privacy_change: Option<PendingPrivacyRouteChange>,
    /// Exact set of undrained failed epoch IDs (one `u64` per failed epoch, zero cap-64 eviction, zero range approximation).
    failed_epochs: BTreeSet<u64>,
    /// Bounded diagnostic error messages for recent failed epochs, paired with `latest_failure_reason` fallback.
    failure_reasons: BTreeMap<u64, String>,
    latest_failure_reason: Option<String>,
}

impl AudioControlMailboxState {
    fn advance_routine_epoch_if_newer(&mut self, ev_epoch: u64) {
        if ev_epoch > self.routine_epoch {
            self.routine_epoch = ev_epoch;
            self.epoch_format = None;
            self.mic_status = None;
            self.route_invalidated = None;
        }
    }
}

/// Non-blocking, lossless control mailbox decoupling audio state transitions (`EpochFormat`,
/// `MicStatusChanged`, `PrivacyRouteChanged`, `RouteInvalidated`, `EncoderFailed`) from the bounded AAC packet queue.
/// - Retains the highest pending `privacy_event_seq` in a single lossless O(1) slot (`pending_privacy_change`).
/// - Tracks exact undrained failed epoch IDs in `failed_epochs: BTreeSet<u64>` isolated from routine events,
///   with explicit supervisor-driven pruning of provably retired epochs via `prune_stale_failures_below`.
pub struct AudioControlMailbox {
    state: ParkingMutex<AudioControlMailboxState>,
    wake_event: Option<Arc<OwnedHandle>>,
}

impl AudioControlMailbox {
    pub fn new(wake_event: Option<Arc<OwnedHandle>>) -> Arc<Self> {
        Arc::new(Self {
            state: ParkingMutex::new(AudioControlMailboxState::default()),
            wake_event,
        })
    }

    pub fn publish(&self, ev: AudioControlEvent) {
        {
            let mut st = self.state.lock();
            match ev {
                AudioControlEvent::EpochFormat { epoch, .. } => {
                    st.advance_routine_epoch_if_newer(epoch);
                    if epoch == st.routine_epoch {
                        st.epoch_format = Some(ev);
                    }
                }
                AudioControlEvent::MicStatusChanged { epoch, .. } => {
                    st.advance_routine_epoch_if_newer(epoch);
                    if epoch == st.routine_epoch {
                        st.mic_status = Some(ev);
                    }
                }
                AudioControlEvent::RouteInvalidated { epoch, .. } => {
                    st.advance_routine_epoch_if_newer(epoch);
                    if epoch == st.routine_epoch && st.route_invalidated.is_none() {
                        let masked_by_privacy = st
                            .pending_privacy_change
                            .as_ref()
                            .is_some_and(|p| p.epoch == epoch);
                        if !masked_by_privacy {
                            st.route_invalidated = Some(ev);
                        }
                    }
                }
                AudioControlEvent::PrivacyRouteChanged {
                    epoch,
                    privacy_event_seq,
                    reason,
                } => {
                    st.advance_routine_epoch_if_newer(epoch);
                    if epoch == st.routine_epoch {
                        // Remove any weaker same-epoch `RouteInvalidated` so a simultaneous output + mic change
                        // can never mask the privacy epoch rotation!
                        st.route_invalidated = None;
                    }
                    let should_update = st
                        .pending_privacy_change
                        .as_ref()
                        .is_none_or(|existing| privacy_event_seq > existing.privacy_event_seq);
                    if should_update {
                        st.pending_privacy_change = Some(PendingPrivacyRouteChange {
                            epoch,
                            privacy_event_seq,
                            reason,
                        });
                    }
                }
                AudioControlEvent::EncoderFailed { epoch, error } => {
                    if epoch != 0 {
                        st.advance_routine_epoch_if_newer(epoch);
                        if st.failed_epochs.insert(epoch) {
                            st.latest_failure_reason = Some(error.clone());
                            st.failure_reasons.insert(epoch, error);
                            while st.failure_reasons.len() > MAX_RETAINED_FAILURE_REASONS {
                                st.failure_reasons.pop_first();
                            }
                        }
                    }
                }
            }
        }

        if let Some(ref wake) = self.wake_event {
            unsafe {
                let _ = SetEvent(wake.raw());
            }
        }
    }

    /// Discards only provably retired/ineligible undrained failed epochs strictly `< min_relevant_epoch`
    /// (`min_relevant_epoch = min(current_epoch, oldest_unconfirmed_retiring_min_epoch)`),
    /// NEVER discarding any current or unconfirmed retiring epoch.
    pub fn prune_stale_failures_below(&self, min_relevant_epoch: u64) {
        if min_relevant_epoch <= 1 {
            return;
        }
        let mut st = self.state.lock();
        st.failed_epochs = st.failed_epochs.split_off(&min_relevant_epoch);
        st.failure_reasons = st.failure_reasons.split_off(&min_relevant_epoch);
        if st.failed_epochs.is_empty() {
            st.latest_failure_reason = None;
        }
    }

    pub fn drain(&self) -> Vec<AudioControlEvent> {
        let mut st = self.state.lock();
        let cap = usize::from(st.pending_privacy_change.is_some()) + st.failed_epochs.len() + 3;
        let mut out = Vec::with_capacity(cap);

        if let Some(priv_change) = st.pending_privacy_change.take() {
            out.push(AudioControlEvent::PrivacyRouteChanged {
                epoch: priv_change.epoch,
                privacy_event_seq: priv_change.privacy_event_seq,
                reason: priv_change.reason,
            });
        }

        let failed_epochs = std::mem::take(&mut st.failed_epochs);
        let mut reasons = std::mem::take(&mut st.failure_reasons);
        let fallback_reason = st.latest_failure_reason.take();
        for epoch in failed_epochs {
            let error = reasons
                .remove(&epoch)
                .or_else(|| fallback_reason.clone())
                .unwrap_or_else(|| "AAC encoder failed".to_string());
            out.push(AudioControlEvent::EncoderFailed { epoch, error });
        }

        if let Some(fmt_ev) = st.epoch_format.take() {
            out.push(fmt_ev);
        }
        if let Some(mic_ev) = st.mic_status.take() {
            out.push(mic_ev);
        }
        if let Some(route_ev) = st.route_invalidated.take() {
            out.push(route_ev);
        }
        st.routine_epoch = 0;
        out
    }
}

/// Strictly lossless, non-blocking command mailbox + atomic token block driving the audio worker thread.
/// Eliminates bounded-channel `try_send` command drops under storm/saturation while keeping `O(1)` memory
/// via in-place per-epoch command coalescing and waking `WaitForMultipleObjects` immediately via Win32 event.
#[derive(Default)]
struct TestTeardownHoldState {
    hold_fence_completion: bool,
    allow_emit_failure_while_held: bool,
}

pub struct AudioCommandMailbox {
    stop_flag: AtomicBool,
    worker_exited: AtomicBool,
    stream_enabled: AtomicBool,
    reset_mic_privacy_requested: AtomicBool,
    active_epoch: AtomicU64,
    generation: AtomicU64,
    mic_enabled: AtomicBool,
    mic_muted: AtomicBool,
    system_gain_bits: AtomicU32,
    mic_gain_bits: AtomicU32,
    stop_fence_requested: AtomicU64,
    stop_fence_completed: ParkingMutex<u64>,
    stop_fence_cvar: ParkingCondvar,
    test_teardown_hold_active: AtomicBool,
    test_teardown_hold: ParkingMutex<TestTeardownHoldState>,
    test_teardown_cvar: ParkingCondvar,
    queue: ParkingMutex<VecDeque<(u64, AudioWorkerCmd)>>,
    cvar: ParkingCondvar,
    worker_wake_event: Option<OwnedHandle>,
}

impl AudioCommandMailbox {
    pub fn new() -> Arc<Self> {
        let worker_wake_event = unsafe {
            CreateEventW(None, false, false, None)
                .ok()
                .and_then(OwnedHandle::new)
        };
        Arc::new(Self {
            stop_flag: AtomicBool::new(false),
            worker_exited: AtomicBool::new(false),
            stream_enabled: AtomicBool::new(false),
            reset_mic_privacy_requested: AtomicBool::new(false),
            active_epoch: AtomicU64::new(0),
            generation: AtomicU64::new(1),
            mic_enabled: AtomicBool::new(false),
            mic_muted: AtomicBool::new(false),
            system_gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            mic_gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            stop_fence_requested: AtomicU64::new(0),
            stop_fence_completed: ParkingMutex::new(0),
            stop_fence_cvar: ParkingCondvar::new(),
            test_teardown_hold_active: AtomicBool::new(false),
            test_teardown_hold: ParkingMutex::new(TestTeardownHoldState::default()),
            test_teardown_cvar: ParkingCondvar::new(),
            queue: ParkingMutex::new(VecDeque::with_capacity(8)),
            cvar: ParkingCondvar::new(),
            worker_wake_event,
        })
    }

    #[inline]
    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    #[inline]
    pub fn active_epoch(&self) -> u64 {
        self.active_epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_mic_enabled(&self) -> bool {
        self.mic_enabled.load(Ordering::Acquire)
    }

    #[inline]
    pub fn system_gain(&self) -> f32 {
        f32::from_bits(self.system_gain_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub fn mic_gain(&self) -> f32 {
        f32::from_bits(self.mic_gain_bits.load(Ordering::Acquire))
    }

    #[inline]
    pub fn is_epoch_live(&self, epoch: u64) -> bool {
        !self.is_stopped()
            && self.stream_enabled.load(Ordering::Acquire)
            && self.active_epoch.load(Ordering::Acquire) == epoch
    }

    #[inline]
    pub fn can_open_mic(&self, expected_epoch: u64, expected_generation: u64) -> bool {
        should_admit_mic_open_for_token(
            self.is_stopped(),
            self.stream_enabled.load(Ordering::Acquire),
            self.active_epoch(),
            expected_epoch,
            self.current_generation(),
            expected_generation,
            self.is_mic_enabled(),
        )
    }

    pub fn push(&self, cmd: AudioWorkerCmd) {
        if self.is_stopped() && !matches!(cmd, AudioWorkerCmd::Shutdown) {
            return;
        }
        {
            let mut q = self.queue.lock();
            if self.is_stopped() && !matches!(cmd, AudioWorkerCmd::Shutdown) {
                return;
            }
            match &cmd {
                AudioWorkerCmd::Shutdown => {
                    self.stop_flag.store(true, Ordering::Release);
                    self.stream_enabled.store(false, Ordering::Release);
                    self.mic_enabled.store(false, Ordering::Release);
                    self.mic_muted.store(true, Ordering::Release);
                    self.active_epoch.store(0, Ordering::Release);
                    self.test_teardown_hold_active
                        .store(false, Ordering::Release);
                    {
                        let mut hold = self.test_teardown_hold.lock();
                        hold.hold_fence_completion = false;
                        hold.allow_emit_failure_while_held = true;
                    }
                    self.test_teardown_cvar.notify_all();
                    let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    q.clear();
                    q.push_back((g, AudioWorkerCmd::Shutdown));
                }
                AudioWorkerCmd::StopStream => {
                    self.stream_enabled.store(false, Ordering::Release);
                    self.mic_enabled.store(false, Ordering::Release);
                    self.mic_muted.store(true, Ordering::Release);
                    self.active_epoch.store(0, Ordering::Release);
                    let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    q.clear();
                    q.push_back((g, AudioWorkerCmd::StopStream));
                }
                AudioWorkerCmd::StopStreamResetPrivacy => {
                    self.stream_enabled.store(false, Ordering::Release);
                    self.mic_enabled.store(false, Ordering::Release);
                    self.mic_muted.store(true, Ordering::Release);
                    self.active_epoch.store(0, Ordering::Release);
                    self.reset_mic_privacy_requested
                        .store(true, Ordering::Release);
                    let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    q.clear();
                    q.push_back((g, AudioWorkerCmd::StopStreamResetPrivacy));
                }
                AudioWorkerCmd::StartEpoch { epoch, mode, .. } => {
                    self.active_epoch.store(*epoch, Ordering::Release);
                    self.stream_enabled
                        .store(mode.has_audio(), Ordering::Release);
                    self.mic_enabled.store(false, Ordering::Release);
                    self.mic_muted.store(false, Ordering::Release);
                    self.system_gain_bits
                        .store(1.0_f32.to_bits(), Ordering::Release);
                    self.mic_gain_bits
                        .store(1.0_f32.to_bits(), Ordering::Release);
                    let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    q.retain(|(_, existing)| {
                        matches!(
                            existing,
                            AudioWorkerCmd::SimulateInjectMicNotification { .. }
                        )
                    });
                    q.push_back((g, cmd));
                }
                AudioWorkerCmd::StartEpochWithMix {
                    epoch, mode, mic, ..
                } => {
                    self.active_epoch.store(*epoch, Ordering::Release);
                    self.stream_enabled
                        .store(mode.has_audio(), Ordering::Release);
                    self.mic_enabled
                        .store(mode.has_audio() && mic.enabled, Ordering::Release);
                    self.mic_muted.store(mic.muted, Ordering::Release);
                    self.system_gain_bits
                        .store(mic.system_gain.to_bits(), Ordering::Release);
                    self.mic_gain_bits
                        .store(mic.mic_gain.to_bits(), Ordering::Release);
                    let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    q.retain(|(_, existing)| {
                        matches!(
                            existing,
                            AudioWorkerCmd::SimulateInjectMicNotification { .. }
                        )
                    });
                    q.push_back((g, cmd));
                }
                AudioWorkerCmd::UpdateMixParams {
                    system_gain,
                    mic_gain,
                    mic_muted,
                } => {
                    self.mic_muted.store(*mic_muted, Ordering::Release);
                    self.system_gain_bits
                        .store(system_gain.to_bits(), Ordering::Release);
                    self.mic_gain_bits
                        .store(mic_gain.to_bits(), Ordering::Release);
                    let g = if *mic_muted {
                        self.generation.fetch_add(1, Ordering::AcqRel) + 1
                    } else {
                        self.generation.load(Ordering::Acquire)
                    };
                    if let Some(slot) = q.iter_mut().find(|(_, existing)| {
                        matches!(existing, AudioWorkerCmd::UpdateMixParams { .. })
                    }) {
                        *slot = (g, cmd);
                    } else {
                        q.push_back((g, cmd));
                    }
                }
                AudioWorkerCmd::SetVideoOrigin { .. } => {
                    let g = self.generation.load(Ordering::Acquire);
                    if let Some(slot) = q.iter_mut().find(|(_, existing)| {
                        matches!(existing, AudioWorkerCmd::SetVideoOrigin { .. })
                    }) {
                        *slot = (g, cmd);
                    } else {
                        q.push_back((g, cmd));
                    }
                }
                AudioWorkerCmd::SetFocusGracePaused { .. } => {
                    let g = self.generation.load(Ordering::Acquire);
                    // Preserve all sequential `SetFocusGracePaused` transitions in strict FIFO order
                    // so intermediate pause/unpause intervals (`added_paused_delta_hns`) are never lost!
                    q.push_back((g, cmd));
                }
                _ => {
                    let g = self.generation.load(Ordering::Acquire);
                    q.push_back((g, cmd));
                }
            }
        }

        self.cvar.notify_all();
        if let Some(ref ev) = self.worker_wake_event {
            unsafe {
                let _ = SetEvent(ev.raw());
            }
        }
    }

    fn pop_front(&self) -> Option<(u64, AudioWorkerCmd)> {
        self.queue.lock().pop_front()
    }

    #[inline]
    fn take_mic_privacy_reset_requested(&self) -> bool {
        self.reset_mic_privacy_requested
            .swap(false, Ordering::AcqRel)
    }

    fn request_stop_fence(&self, reset_privacy: bool) -> u64 {
        let fence_seq;
        {
            let mut q = self.queue.lock();
            if self.is_stopped() {
                return self.stop_fence_requested.load(Ordering::Acquire);
            }
            self.stream_enabled.store(false, Ordering::Release);
            self.mic_enabled.store(false, Ordering::Release);
            self.mic_muted.store(true, Ordering::Release);
            self.active_epoch.store(0, Ordering::Release);
            if reset_privacy {
                self.reset_mic_privacy_requested
                    .store(true, Ordering::Release);
            }
            let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
            q.clear();
            q.push_back((
                g,
                if reset_privacy {
                    AudioWorkerCmd::StopStreamResetPrivacy
                } else {
                    AudioWorkerCmd::StopStream
                },
            ));
            fence_seq = self.stop_fence_requested.fetch_add(1, Ordering::AcqRel) + 1;
        }
        self.cvar.notify_all();
        if let Some(ref ev) = self.worker_wake_event {
            unsafe {
                let _ = SetEvent(ev.raw());
            }
        }
        fence_seq
    }

    fn complete_latest_stop_fences(&self) {
        let seq = self.stop_fence_requested.load(Ordering::Acquire);
        if seq == 0 {
            return;
        }
        let mut done = self.stop_fence_completed.lock();
        if *done < seq {
            *done = seq;
            self.stop_fence_cvar.notify_all();
        }
    }

    fn mark_worker_exited(&self) {
        self.worker_exited.store(true, Ordering::Release);
        let latest = self.stop_fence_requested.load(Ordering::Acquire);
        let mut done = self.stop_fence_completed.lock();
        if *done < latest {
            *done = latest;
        }
        self.stop_fence_cvar.notify_all();
    }

    fn wait_for_stop_fence(&self, target_seq: u64, timeout: Duration) -> StopFenceWaitResult {
        if target_seq == 0 {
            return StopFenceWaitResult::Confirmed { fence_seq: 0 };
        }
        let deadline = Instant::now() + timeout;
        let mut done = self.stop_fence_completed.lock();
        while *done < target_seq && !self.worker_exited.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return StopFenceWaitResult::TimedOut {
                    fence_seq: target_seq,
                };
            }
            let wait_res = self.stop_fence_cvar.wait_for(&mut done, deadline - now);
            if wait_res.timed_out()
                && *done < target_seq
                && !self.worker_exited.load(Ordering::Acquire)
            {
                return StopFenceWaitResult::TimedOut {
                    fence_seq: target_seq,
                };
            }
        }
        StopFenceWaitResult::Confirmed {
            fence_seq: target_seq,
        }
    }

    pub fn is_stop_fence_completed(&self, target_seq: u64) -> bool {
        if target_seq == 0 || self.worker_exited.load(Ordering::Acquire) {
            return true;
        }
        *self.stop_fence_completed.lock() >= target_seq
    }

    pub fn set_teardown_hold_for_test(&self, hold: bool) {
        {
            let mut st = self.test_teardown_hold.lock();
            st.hold_fence_completion = hold;
            if hold {
                st.allow_emit_failure_while_held = false;
            }
            self.test_teardown_hold_active
                .store(hold, Ordering::Release);
        }
        self.test_teardown_cvar.notify_all();
    }

    pub fn allow_held_teardown_failure_emit_for_test(&self) {
        {
            let mut st = self.test_teardown_hold.lock();
            st.allow_emit_failure_while_held = true;
        }
        self.test_teardown_cvar.notify_all();
    }

    fn wait_teardown_emit_stage_if_held(&self) {
        if !self.test_teardown_hold_active.load(Ordering::Acquire) {
            return;
        }
        let mut st = self.test_teardown_hold.lock();
        while st.hold_fence_completion && !st.allow_emit_failure_while_held && !self.is_stopped() {
            self.test_teardown_cvar.wait(&mut st);
        }
    }

    fn wait_teardown_fence_stage_if_held(&self) {
        if !self.test_teardown_hold_active.load(Ordering::Acquire) {
            return;
        }
        let mut st = self.test_teardown_hold.lock();
        while st.hold_fence_completion && !self.is_stopped() {
            self.test_teardown_cvar.wait(&mut st);
        }
    }

    /// Drains all queued `(generation, AudioWorkerCmd)` entries in FIFO order (for deterministic unit/regression tests).
    pub fn drain_commands_for_test(&self) -> Vec<(u64, AudioWorkerCmd)> {
        self.queue.lock().drain(..).collect()
    }

    fn wait_for_cmd(&self, timeout: Duration) -> Option<(u64, AudioWorkerCmd)> {
        let mut q = self.queue.lock();
        if let Some(item) = q.pop_front() {
            return Some(item);
        }
        if self.is_stopped() {
            return Some((self.current_generation(), AudioWorkerCmd::Shutdown));
        }
        let _ = self.cvar.wait_for(&mut q, timeout);
        q.pop_front()
    }
}

pub struct AudioCaptureController {
    cmd_mailbox: Arc<AudioCommandMailbox>,
    control_mailbox: Arc<AudioControlMailbox>,
    handle: Option<JoinHandle<()>>,
}

impl AudioCaptureController {
    pub fn spawn(packet_tx: Sender<AudioPacketMsg>) -> Self {
        Self::spawn_with_wake(packet_tx, None)
    }

    pub fn spawn_with_wake(
        packet_tx: Sender<AudioPacketMsg>,
        wake_event: Option<Arc<OwnedHandle>>,
    ) -> Self {
        let cmd_mailbox = AudioCommandMailbox::new();
        let control_mailbox = AudioControlMailbox::new(wake_event);

        let cmd_clone = Arc::clone(&cmd_mailbox);
        let ctrl_clone = Arc::clone(&control_mailbox);

        let handle = thread::Builder::new()
            .name("flashclip-audio-worker".into())
            .spawn(move || {
                let _com = ComThreadGuard::init(COINIT_MULTITHREADED);
                let _mf = AppMfGuard::acquire();
                run_audio_worker(cmd_clone, packet_tx, ctrl_clone);
            })
            .expect("Failed spawning audio worker thread");

        Self {
            cmd_mailbox,
            control_mailbox,
            handle: Some(handle),
        }
    }

    pub fn drain_control_events(&self) -> Vec<AudioControlEvent> {
        self.control_mailbox.drain()
    }

    /// Discards provably retired/ineligible undrained failed epochs `< min_relevant_epoch` from `AudioControlMailbox`.
    pub fn prune_stale_failures_below(&self, min_relevant_epoch: u64) {
        self.control_mailbox
            .prune_stale_failures_below(min_relevant_epoch);
    }

    pub fn control_mailbox(&self) -> &Arc<AudioControlMailbox> {
        &self.control_mailbox
    }

    pub fn command_mailbox(&self) -> &Arc<AudioCommandMailbox> {
        &self.cmd_mailbox
    }

    /// Losslessly delivers `cmd` to the audio worker thread (never drops mute/stop/epoch commands and never blocks).
    pub fn send(&self, cmd: AudioWorkerCmd) {
        self.cmd_mailbox.push(cmd);
    }

    /// Stops the outgoing audio session on the worker thread and waits up to `timeout` for outgoing teardown
    /// to complete, returning explicit stop-fence confirmation state (`Confirmed` vs `TimedOut`).
    pub fn stop_stream_and_wait(
        &self,
        reset_privacy: bool,
        timeout: Duration,
    ) -> StopFenceWaitResult {
        let target_seq = self.cmd_mailbox.request_stop_fence(reset_privacy);
        self.cmd_mailbox.wait_for_stop_fence(target_seq, timeout)
    }

    /// Returns `true` iff the audio worker has fully completed outgoing session teardown up to `fence_seq`.
    pub fn is_stop_fence_completed(&self, fence_seq: u64) -> bool {
        self.cmd_mailbox.is_stop_fence_completed(fence_seq)
    }

    /// Test helper holding outgoing session teardown before stop-fence completion so `stop_stream_and_wait`
    /// timeout + late retiring-epoch `EncoderFailed` delivery can be verified deterministically.
    pub fn set_teardown_hold_for_test(&self, hold: bool) {
        self.cmd_mailbox.set_teardown_hold_for_test(hold);
    }

    /// Test helper releasing ONLY the `EncoderFailed` emission stage while keeping the stop fence unconfirmed
    /// until `set_teardown_hold_for_test(false)` is called.
    pub fn allow_held_teardown_failure_emit_for_test(&self) {
        self.cmd_mailbox.allow_held_teardown_failure_emit_for_test();
    }

    /// Signals atomic stop, invalidates active audio epoch/generation, and joins the worker thread cleanly.
    pub fn shutdown_and_join(&mut self) {
        self.cmd_mailbox.push(AudioWorkerCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioCaptureController {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

/// Publishes a control/status transition to the dedicated lossless `AudioControlMailbox` (never blocked or dropped by packet congestion).
/// Critical failure/privacy events (`EncoderFailed` / `PrivacyRouteChanged`) from an outgoing session are still delivered
/// even if `active_epoch` was concurrently zeroed/advanced by `StopStream`, provided the worker is not shutting down.
fn emit_control_event(
    mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
    ev_epoch: u64,
    ev: AudioControlEvent,
) {
    if cmd_mailbox.is_stopped() {
        return;
    }
    let allow_retiring_epoch_delivery = matches!(
        ev,
        AudioControlEvent::EncoderFailed { .. } | AudioControlEvent::PrivacyRouteChanged { .. }
    );
    if !allow_retiring_epoch_delivery && cmd_mailbox.active_epoch() != ev_epoch {
        return;
    }
    mailbox.publish(ev);
}

/// Emits a compressed AAC packet over the bounded high-volume data channel using non-blocking `try_send`.
fn emit_audio_packet(
    packet_tx: &Sender<AudioPacketMsg>,
    cmd_mailbox: &AudioCommandMailbox,
    ev_epoch: u64,
    packet: EncodedPacket,
) {
    if !cmd_mailbox.is_epoch_live(ev_epoch) {
        return;
    }
    let _ = packet_tx.try_send(AudioPacketMsg {
        epoch: ev_epoch,
        packet,
    });
}

/// Persistent worker-level default-microphone privacy tracker preserved across non-privacy render-output rebuilds.
/// Uses monotonic `mic_change_seq` so a default-mic switch arriving between the pre-rebuild check and the
/// render-output rebuild can NEVER be cleared or lost, while avoiding false positives when no mic was active.
#[derive(Default)]
struct WorkerMicPrivacyTracker {
    /// Endpoint ID of the default microphone that actually opened and was active under the current
    /// `privacy_revision` (`None` if no default microphone has been active since the last privacy boundary).
    last_active_mic_endpoint_id: Option<String>,
    /// Highest `mic_change_seq` value that has been compared against `last_active_mic_endpoint_id`.
    observed_mic_change_seq: u64,
    /// Optional test-injected live default capture endpoint ID, preserved across non-privacy render rebuilds.
    simulated_default_mic_id: Option<String>,
    /// Optional test-injected persistent mic open failure flag, preserved across non-privacy render rebuilds.
    force_mic_open_failure: bool,
}

impl WorkerMicPrivacyTracker {
    fn reset_for_privacy_boundary(&mut self, mic_change_seq: &AtomicU64) {
        self.last_active_mic_endpoint_id = None;
        self.observed_mic_change_seq = mic_change_seq.load(Ordering::Acquire);
    }
}

struct EpochAudioSession {
    epoch: u64,
    mode: AudioMode,
    stream: Option<ActiveWasapiStream>,
    route: EffectiveAudioRoute,
    mic_spec: MicSessionSpec,
    mic_stream: Option<ActiveWasapiStream>,
    mic_status: EffectiveMicStatus,
    last_mic_retry: Instant,
    mic_retry_interval: Duration,
    /// Test-only pending mic switch armed to fire right before the render-output check in `1b`.
    pending_race_mic_id_before_render: Option<String>,
    /// Test-only pending mic switch armed to fire right AFTER the pre-rebuild mic check in `1b`
    /// and BEFORE the render-output rebuild completes.
    pending_mic_change_after_pre_rebuild_check: Option<String>,
    /// Test-only flag allowing render-endpoint invalidation simulation even on headless machines without speakers.
    force_simulated_render_switch: bool,
    /// Test-only late `EncoderFailed` error emitted during outgoing session teardown before stop fence completes.
    emit_encode_failure_on_teardown: Option<String>,
    aac_encoder: Option<AudioAacEncoder>,
    mixer: RealTimeAudioMixer,
    origin_qpc_hns: Option<i64>,
    paused_accum_hns: i64,
    focus_paused: bool,
    pre_origin_sys: VecDeque<(Vec<f32>, i64, bool)>,
    pre_origin_sys_frames: usize,
    pre_origin_mic: VecDeque<(Vec<f32>, i64, bool)>,
    pre_origin_mic_frames: usize,
    last_discord_rescan: Instant,
    route_invalidated_sent: bool,
    privacy_route_changed_sent: bool,
}

fn teardown_epoch_session(
    session_opt: &mut Option<EpochAudioSession>,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
) {
    if let Some(mut old_sess) = session_opt.take() {
        cmd_mailbox.wait_teardown_emit_stage_if_held();
        if let Some(err) = old_sess.emit_encode_failure_on_teardown.take() {
            emit_control_event(
                control_mailbox,
                cmd_mailbox,
                old_sess.epoch,
                AudioControlEvent::EncoderFailed {
                    epoch: old_sess.epoch,
                    error: err,
                },
            );
        }
        cmd_mailbox.wait_teardown_fence_stage_if_held();
    } else {
        cmd_mailbox.wait_teardown_fence_stage_if_held();
    }
    cmd_mailbox.complete_latest_stop_fences();
}

/// Applies an ordered `SetFocusGracePaused` transition to an epoch's pause state and cumulative paused duration.
/// Never panics and never silently clamps to `i64::MAX`: returns `Err` when `paused_accum_hns + added_paused_delta_hns`
/// overflows `i64` so the audio worker can fault the epoch cleanly instead of corrupting A/V sync timestamps.
#[inline]
pub fn apply_focus_grace_pause_transition(
    focus_paused: &mut bool,
    paused_accum_hns: &mut i64,
    paused: bool,
    added_paused_delta_hns: i64,
) -> std::result::Result<i64, String> {
    if added_paused_delta_hns > 0 {
        let next_accum = paused_accum_hns
            .checked_add(added_paused_delta_hns)
            .ok_or_else(|| {
                format!(
                    "Focus-grace pause duration accumulator overflowed i64 ({} + {} hns)",
                    *paused_accum_hns, added_paused_delta_hns
                )
            })?;
        *paused_accum_hns = next_accum;
    }
    *focus_paused = paused;
    Ok(*paused_accum_hns)
}

/// Atomically checks whether an active default microphone switched underneath `sess` using the monotonic
/// `mic_change_seq` counter (advancing `observed_mic_change_seq` ONLY AFTER comparing the live default capture
/// endpoint ID against `last_active_mic_endpoint_id` and emitting `PrivacyRouteChanged` if an active mic changed).
fn check_and_emit_active_default_mic_privacy_change(
    sess: &mut EpochAudioSession,
    mic_privacy: &mut WorkerMicPrivacyTracker,
    mic_change_seq: &AtomicU64,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
    force_live_verify_before_rebuild: bool,
    reason: &str,
) -> bool {
    if !sess.mic_spec.enabled
        || !cmd_mailbox.is_mic_enabled()
        || sess.privacy_route_changed_sent
        || !sess.mic_spec.endpoint_id.trim().is_empty()
    {
        return false;
    }

    let current_seq = mic_change_seq.load(Ordering::Acquire);
    let seq_changed = current_seq != mic_privacy.observed_mic_change_seq;
    if !seq_changed && !force_live_verify_before_rebuild {
        return false;
    }

    let prev_active_id = sess
        .mic_stream
        .as_ref()
        .filter(|s| s.uses_default_endpoint)
        .and_then(|s| s.opened_endpoint_id.as_ref())
        .or(mic_privacy.last_active_mic_endpoint_id.as_ref())
        .cloned();

    let Some(prev_id) = prev_active_id else {
        // No default microphone was active previously under this privacy revision:
        // advance `observed_mic_change_seq` with zero false-positive `PrivacyRouteChanged`.
        mic_privacy.observed_mic_change_seq = current_seq;
        return false;
    };

    let cur_default_id = mic_privacy
        .simulated_default_mic_id
        .clone()
        .or_else(query_default_mic_endpoint_id);

    let actually_switched = match cur_default_id.as_deref() {
        Some(now) => !prev_id.eq_ignore_ascii_case(now),
        None => true,
    };

    if actually_switched {
        sess.privacy_route_changed_sent = true;
        sess.route_invalidated_sent = true;
        sess.mic_stream = None;
        sess.stream = None;
        mic_privacy.last_active_mic_endpoint_id = None;
        mic_privacy.observed_mic_change_seq = current_seq;
        emit_control_event(
            control_mailbox,
            cmd_mailbox,
            sess.epoch,
            AudioControlEvent::PrivacyRouteChanged {
                epoch: sess.epoch,
                privacy_event_seq: next_privacy_event_seq(),
                reason: reason.to_string(),
            },
        );
        true
    } else {
        mic_privacy.observed_mic_change_seq = current_seq;
        false
    }
}

/// Opens the microphone only if `(expected_epoch, expected_generation)` is STILL live both BEFORE and AFTER WASAPI activation!
fn open_mic_stream_guarded(
    spec: &MicSessionSpec,
    cmd_mailbox: &AudioCommandMailbox,
    expected_epoch: u64,
    expected_generation: u64,
) -> (Option<ActiveWasapiStream>, EffectiveMicStatus) {
    if !spec.enabled || !cmd_mailbox.can_open_mic(expected_epoch, expected_generation) {
        return (None, EffectiveMicStatus::Off);
    }
    let (stream_opt, mut status) = open_mic_stream(spec);
    if !cmd_mailbox.can_open_mic(expected_epoch, expected_generation) {
        drop(stream_opt);
        return (None, EffectiveMicStatus::Off);
    }
    let live_muted = cmd_mailbox.is_mic_muted();
    if let EffectiveMicStatus::Active {
        ref device_label, ..
    } = status
    {
        status = EffectiveMicStatus::Active {
            device_label: device_label.clone(),
            muted: live_muted,
        };
    }
    (stream_opt, status)
}

#[allow(clippy::too_many_arguments)]
fn start_new_audio_epoch_session(
    epoch: u64,
    cmd_generation: u64,
    mode: AudioMode,
    bitrate_bps: u32,
    game_target: Option<GameAudioTarget>,
    pinned_exe_stem: Option<String>,
    mut mic: MicSessionSpec,
    session_opt: &mut Option<EpochAudioSession>,
    mic_privacy: &mut WorkerMicPrivacyTracker,
    render_endpoint_changed: &AtomicBool,
    mic_change_seq: &AtomicU64,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
) {
    // Drop old streams BEFORE opening new routes — NEVER clear `mic_change_seq` or `mic_privacy.last_active_mic_endpoint_id`
    // across non-privacy render-output rebuilds!
    teardown_epoch_session(session_opt, control_mailbox, cmd_mailbox);
    render_endpoint_changed.store(false, Ordering::Release);
    if cmd_mailbox.take_mic_privacy_reset_requested() {
        mic_privacy.reset_for_privacy_boundary(mic_change_seq);
    }

    if mode == AudioMode::VideoOnly {
        mic_privacy.reset_for_privacy_boundary(mic_change_seq);
        emit_control_event(
            control_mailbox,
            cmd_mailbox,
            epoch,
            AudioControlEvent::EpochFormat {
                epoch,
                config: None,
                route: EffectiveAudioRoute::VideoOnly,
            },
        );
        emit_control_event(
            control_mailbox,
            cmd_mailbox,
            epoch,
            AudioControlEvent::MicStatusChanged {
                epoch,
                status: EffectiveMicStatus::Off,
            },
        );
        return;
    }

    if !cmd_mailbox.is_epoch_live(epoch) {
        return;
    }

    let aac_encoder = match AudioAacEncoder::new(bitrate_bps) {
        Ok(enc) => enc,
        Err(e) => {
            emit_control_event(
                control_mailbox,
                cmd_mailbox,
                epoch,
                AudioControlEvent::EncoderFailed {
                    epoch,
                    error: format!("AAC encoder initialization failed: {e:#}"),
                },
            );
            return;
        }
    };

    if !cmd_mailbox.is_epoch_live(epoch) {
        return;
    }

    let (stream, route) = open_route(mode, game_target.as_ref(), pinned_exe_stem.as_deref());
    if !cmd_mailbox.is_epoch_live(epoch) {
        drop(stream);
        return;
    }

    let sys_rate = stream
        .as_ref()
        .map(|s| s.fmt.sample_rate)
        .unwrap_or(TARGET_SAMPLE_RATE);

    mic.muted = cmd_mailbox.is_mic_muted();
    mic.system_gain = cmd_mailbox.system_gain();
    mic.mic_gain = cmd_mailbox.mic_gain();

    // Snapshot monotonic `mic_change_seq` BEFORE checking/opening default microphone so no change can slip by:
    let seq_before_mic = mic_change_seq.load(Ordering::Acquire);
    let default_mic_mode =
        mic.enabled && cmd_mailbox.is_mic_enabled() && mic.endpoint_id.trim().is_empty();

    if !default_mic_mode {
        mic_privacy.last_active_mic_endpoint_id = None;
        mic_privacy.observed_mic_change_seq = seq_before_mic;
    } else if let Some(prev_id) = mic_privacy.last_active_mic_endpoint_id.clone() {
        // An active default microphone previously recorded under this `privacy_revision`:
        // compare the live default capture endpoint ID against `prev_id` BEFORE advancing `observed_mic_change_seq`!
        let cur_default_id = mic_privacy
            .simulated_default_mic_id
            .clone()
            .or_else(query_default_mic_endpoint_id);
        let switched_during_rebuild = match cur_default_id.as_deref() {
            Some(now) => !prev_id.eq_ignore_ascii_case(now),
            None => true,
        };
        if switched_during_rebuild {
            drop(stream);
            mic_privacy.last_active_mic_endpoint_id = None;
            mic_privacy.observed_mic_change_seq = seq_before_mic;
            emit_control_event(
                control_mailbox,
                cmd_mailbox,
                epoch,
                AudioControlEvent::PrivacyRouteChanged {
                    epoch,
                    privacy_event_seq: next_privacy_event_seq(),
                    reason: "Default microphone changed during audio route rebuild".to_string(),
                },
            );
            return;
        }
    }

    let (mic_stream, mic_status) = if mic_privacy.force_mic_open_failure {
        (
            None,
            EffectiveMicStatus::Unavailable {
                reason: "Microphone access denied".to_string(),
            },
        )
    } else {
        open_mic_stream_guarded(&mic, cmd_mailbox, epoch, cmd_generation)
    };
    if !cmd_mailbox.is_epoch_live(epoch) {
        drop(mic_stream);
        drop(stream);
        return;
    }

    if default_mic_mode {
        if let Some(ref prev_id) = mic_privacy.last_active_mic_endpoint_id {
            // Also verify the actually opened default endpoint ID (when not using a simulated override):
            if mic_privacy.simulated_default_mic_id.is_none()
                && let Some(opened_id) = mic_stream
                    .as_ref()
                    .filter(|s| s.uses_default_endpoint)
                    .and_then(|s| s.opened_endpoint_id.as_deref())
                && !prev_id.eq_ignore_ascii_case(opened_id)
            {
                drop(mic_stream);
                drop(stream);
                mic_privacy.last_active_mic_endpoint_id = None;
                mic_privacy.observed_mic_change_seq = seq_before_mic;
                emit_control_event(
                    control_mailbox,
                    cmd_mailbox,
                    epoch,
                    AudioControlEvent::PrivacyRouteChanged {
                        epoch,
                        privacy_event_seq: next_privacy_event_seq(),
                        reason: "Default microphone switched during audio stream activation"
                            .to_string(),
                    },
                );
                return;
            }
        } else if !mic_privacy.force_mic_open_failure
            && (mic_stream.as_ref().is_some_and(|s| s.uses_default_endpoint)
                || mic_privacy.simulated_default_mic_id.is_some())
        {
            mic_privacy.last_active_mic_endpoint_id =
                mic_privacy.simulated_default_mic_id.clone().or_else(|| {
                    mic_stream
                        .as_ref()
                        .and_then(|s| s.opened_endpoint_id.clone())
                });
        }
        mic_privacy.observed_mic_change_seq = seq_before_mic;
    }

    let mic_rate = mic_stream
        .as_ref()
        .map(|s| s.fmt.sample_rate)
        .unwrap_or(TARGET_SAMPLE_RATE);

    let aac_cfg = aac_encoder.audio_codec_config();

    emit_control_event(
        control_mailbox,
        cmd_mailbox,
        epoch,
        AudioControlEvent::EpochFormat {
            epoch,
            config: Some(aac_cfg),
            route: route.clone(),
        },
    );
    emit_control_event(
        control_mailbox,
        cmd_mailbox,
        epoch,
        AudioControlEvent::MicStatusChanged {
            epoch,
            status: mic_status.clone(),
        },
    );

    let mixer =
        RealTimeAudioMixer::new(sys_rate, mic_rate, mic.system_gain, mic.mic_gain, mic.muted);

    *session_opt = Some(EpochAudioSession {
        epoch,
        mode,
        stream,
        route,
        mic_spec: mic,
        mic_stream,
        mic_status,
        last_mic_retry: Instant::now(),
        mic_retry_interval: Duration::from_secs(2),
        pending_race_mic_id_before_render: None,
        pending_mic_change_after_pre_rebuild_check: None,
        force_simulated_render_switch: false,
        emit_encode_failure_on_teardown: None,
        aac_encoder: Some(aac_encoder),
        mixer,
        origin_qpc_hns: None,
        paused_accum_hns: 0,
        focus_paused: false,
        pre_origin_sys: VecDeque::with_capacity(16),
        pre_origin_sys_frames: 0,
        pre_origin_mic: VecDeque::with_capacity(16),
        pre_origin_mic_frames: 0,
        last_discord_rescan: Instant::now(),
        route_invalidated_sent: false,
        privacy_route_changed_sent: false,
    });
}

/// Drains all available WASAPI packets from `capture` into `(stereo_f32, pkt_qpc_hns, is_discontinuity)` items.
fn drain_wasapi_capture_packets(
    capture: &IAudioCaptureClient,
    stream_fmt: SourceAudioFormat,
    focus_paused: bool,
    invalidated_out: &mut bool,
) -> Vec<(Vec<f32>, i64, bool)> {
    let mut packets = Vec::new();
    loop {
        let pkt_size_res = unsafe { capture.GetNextPacketSize() };
        match pkt_size_res {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                *invalidated_out = true;
                break;
            }
            Err(_) => break,
        }

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut num_frames = 0u32;
        let mut flags = 0u32;
        let mut device_pos = 0u64;
        let mut qpc_pos_hns = 0u64;

        let get_res = unsafe {
            capture.GetBuffer(
                &mut data_ptr,
                &mut num_frames,
                &mut flags,
                Some(&mut device_pos),
                Some(&mut qpc_pos_hns),
            )
        };
        if let Err(e) = get_res {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                *invalidated_out = true;
            }
            break;
        }

        let frames = num_frames as usize;
        let _ = device_pos;

        if frames > 0 && !focus_paused {
            let is_silent =
                (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
            let is_discont = (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
            let ts_error = (flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)) != 0;

            let stereo_f32 = if is_silent {
                vec![0.0_f32; frames * 2]
            } else {
                let raw_bytes = unsafe {
                    std::slice::from_raw_parts(data_ptr, frames * stream_fmt.bytes_per_frame)
                };
                decode_raw_to_stereo_f32(raw_bytes, frames, stream_fmt)
            };

            let _ = unsafe { capture.ReleaseBuffer(num_frames) };

            if !stereo_f32.is_empty() {
                let pkt_qpc_hns = if ts_error || qpc_pos_hns == 0 {
                    qpc_now_hns()
                } else {
                    qpc_pos_hns.min(i64::MAX as u64) as i64
                };
                packets.push((stereo_f32, pkt_qpc_hns, is_discont));
            }
        } else {
            let _ = unsafe { capture.ReleaseBuffer(num_frames) };
        }
    }
    packets
}

fn run_audio_worker(
    cmd_mailbox: Arc<AudioCommandMailbox>,
    packet_tx: Sender<AudioPacketMsg>,
    control_mailbox: Arc<AudioControlMailbox>,
) {
    let render_endpoint_changed = Arc::new(AtomicBool::new(false));
    let mic_change_seq = Arc::new(AtomicU64::new(0));
    let mut notif_enumerator: Option<(IMMDeviceEnumerator, IMMNotificationClient)> = None;
    unsafe {
        if let Ok(en) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            let client: IMMNotificationClient = EndpointChangeMonitor {
                render_changed_flag: Arc::clone(&render_endpoint_changed),
                mic_change_seq: Arc::clone(&mic_change_seq),
            }
            .into();
            if en.RegisterEndpointNotificationCallback(&client).is_ok() {
                notif_enumerator = Some((en, client));
            }
        }
    }

    let mut session_opt: Option<EpochAudioSession> = None;
    let mut mic_privacy = WorkerMicPrivacyTracker::default();

    while !cmd_mailbox.is_stopped() {
        // Process all pending lossless commands first:
        while let Some((cmd_gen, cmd)) = cmd_mailbox.pop_front() {
            if cmd_mailbox.is_stopped() && !matches!(cmd, AudioWorkerCmd::Shutdown) {
                break;
            }
            match cmd {
                AudioWorkerCmd::Shutdown => {
                    teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
                    mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
                    break;
                }
                AudioWorkerCmd::StopStream => {
                    teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
                }
                AudioWorkerCmd::StopStreamResetPrivacy => {
                    let _ = cmd_mailbox.take_mic_privacy_reset_requested();
                    teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
                    mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
                }
                AudioWorkerCmd::StartEpoch {
                    epoch,
                    mode,
                    bitrate_bps,
                    game_target,
                    pinned_exe_stem,
                } => {
                    start_new_audio_epoch_session(
                        epoch,
                        cmd_gen,
                        mode,
                        bitrate_bps,
                        game_target,
                        pinned_exe_stem,
                        MicSessionSpec::default(),
                        &mut session_opt,
                        &mut mic_privacy,
                        &render_endpoint_changed,
                        &mic_change_seq,
                        &control_mailbox,
                        &cmd_mailbox,
                    );
                }
                AudioWorkerCmd::StartEpochWithMix {
                    epoch,
                    mode,
                    bitrate_bps,
                    game_target,
                    pinned_exe_stem,
                    mic,
                } => {
                    start_new_audio_epoch_session(
                        epoch,
                        cmd_gen,
                        mode,
                        bitrate_bps,
                        game_target,
                        pinned_exe_stem,
                        mic,
                        &mut session_opt,
                        &mut mic_privacy,
                        &render_endpoint_changed,
                        &mic_change_seq,
                        &control_mailbox,
                        &cmd_mailbox,
                    );
                }
                AudioWorkerCmd::UpdateMixParams {
                    system_gain,
                    mic_gain,
                    mic_muted,
                } => {
                    if let Some(ref mut sess) = session_opt {
                        sess.mic_spec.system_gain = system_gain;
                        sess.mic_spec.mic_gain = mic_gain;
                        sess.mic_spec.muted = mic_muted;
                        sess.mixer
                            .update_mix_params(system_gain, mic_gain, mic_muted);
                        if mic_muted {
                            sess.pre_origin_mic.clear();
                            sess.pre_origin_mic_frames = 0;
                        }
                        if let EffectiveMicStatus::Active {
                            ref device_label, ..
                        } = sess.mic_status
                        {
                            let updated = EffectiveMicStatus::Active {
                                device_label: device_label.clone(),
                                muted: mic_muted,
                            };
                            sess.mic_status = updated.clone();
                            emit_control_event(
                                &control_mailbox,
                                &cmd_mailbox,
                                sess.epoch,
                                AudioControlEvent::MicStatusChanged {
                                    epoch: sess.epoch,
                                    status: updated,
                                },
                            );
                        }
                    }
                }
                AudioWorkerCmd::SetVideoOrigin {
                    epoch,
                    origin_qpc_hns,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && sess.origin_qpc_hns.is_none()
                    {
                        sess.origin_qpc_hns = Some(origin_qpc_hns);
                        let live_muted = cmd_mailbox.is_mic_muted();
                        if live_muted != sess.mixer.is_mic_muted() {
                            sess.mixer.update_mix_params(
                                cmd_mailbox.system_gain(),
                                cmd_mailbox.mic_gain(),
                                live_muted,
                            );
                        }
                        if live_muted {
                            sess.pre_origin_mic.clear();
                            sess.pre_origin_mic_frames = 0;
                        }
                        while let Some((stereo_f32, qpc_hns, discont)) =
                            sess.pre_origin_sys.pop_front()
                        {
                            sess.pre_origin_sys_frames = sess
                                .pre_origin_sys_frames
                                .saturating_sub(stereo_f32.len() / 2);
                            let rel_pts = qpc_hns - origin_qpc_hns - sess.paused_accum_hns;
                            sess.mixer
                                .push_system_stereo_f32(&stereo_f32, rel_pts, discont);
                        }
                        while let Some((stereo_f32, qpc_hns, discont)) =
                            sess.pre_origin_mic.pop_front()
                        {
                            sess.pre_origin_mic_frames = sess
                                .pre_origin_mic_frames
                                .saturating_sub(stereo_f32.len() / 2);
                            let rel_pts = qpc_hns - origin_qpc_hns - sess.paused_accum_hns;
                            sess.mixer
                                .push_mic_stereo_f32(&stereo_f32, rel_pts, discont);
                        }
                        let now_rel = qpc_now_hns() - origin_qpc_hns - sess.paused_accum_hns;
                        let _ = drain_mixer_and_encode(
                            sess,
                            now_rel,
                            &packet_tx,
                            &control_mailbox,
                            &cmd_mailbox,
                        );
                    }
                }
                AudioWorkerCmd::SetFocusGracePaused {
                    epoch,
                    paused,
                    added_paused_delta_hns,
                } => {
                    let overflow_err = if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        apply_focus_grace_pause_transition(
                            &mut sess.focus_paused,
                            &mut sess.paused_accum_hns,
                            paused,
                            added_paused_delta_hns,
                        )
                        .err()
                    } else {
                        None
                    };
                    if let Some(err) = overflow_err {
                        // Terminate active audio epoch cleanly instead of silently clamping A/V sync offset:
                        session_opt = None;
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::EncoderFailed { epoch, error: err },
                        );
                    }
                }
                AudioWorkerCmd::SimulateRouteInvalidated { epoch, reason } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && !sess.route_invalidated_sent
                    {
                        sess.route_invalidated_sent = true;
                        sess.stream = None;
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::RouteInvalidated { epoch, reason },
                        );
                    }
                }
                AudioWorkerCmd::SimulateMicDisconnected { epoch, reason } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        sess.mic_stream = None;
                        sess.mixer.reset_mic_track(TARGET_SAMPLE_RATE);
                        let status = EffectiveMicStatus::Unavailable { reason };
                        sess.mic_status = status.clone();
                        sess.last_mic_retry = Instant::now();
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::MicStatusChanged { epoch, status },
                        );
                    }
                }
                AudioWorkerCmd::SimulateDefaultMicChanged { epoch, reason } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && !sess.privacy_route_changed_sent
                    {
                        sess.privacy_route_changed_sent = true;
                        sess.route_invalidated_sent = true;
                        sess.mic_stream = None;
                        sess.stream = None;
                        mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::PrivacyRouteChanged {
                                epoch,
                                privacy_event_seq: next_privacy_event_seq(),
                                reason,
                            },
                        );
                    }
                }
                AudioWorkerCmd::SimulateSimultaneousRenderAndMicChange {
                    epoch,
                    new_default_mic_id,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        // Ensure an active default mic ID is recorded (even on CI/machines without a physical mic)
                        // and fire BOTH render and monotonic `mic_change_seq` simultaneously!
                        if mic_privacy.last_active_mic_endpoint_id.is_none() {
                            mic_privacy.last_active_mic_endpoint_id =
                                Some("simulated_active_default_mic_old".to_string());
                        }
                        if let Some(ref mut st) = sess.stream {
                            st.uses_default_endpoint = true;
                        }
                        if let Some(ref mut ms) = sess.mic_stream {
                            ms.uses_default_endpoint = true;
                            if ms.opened_endpoint_id.is_none() {
                                ms.opened_endpoint_id =
                                    Some("simulated_active_default_mic_old".to_string());
                            }
                        }
                        mic_privacy.simulated_default_mic_id = Some(new_default_mic_id);
                        sess.force_simulated_render_switch = true;
                        render_endpoint_changed.store(true, Ordering::Release);
                        mic_change_seq.fetch_add(1, Ordering::AcqRel);
                    }
                }
                AudioWorkerCmd::SimulateMicChangeRightBeforeRenderRebuild {
                    epoch,
                    new_default_mic_id,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        if mic_privacy.last_active_mic_endpoint_id.is_none() {
                            mic_privacy.last_active_mic_endpoint_id =
                                Some("simulated_active_default_mic_old".to_string());
                        }
                        if let Some(ref mut st) = sess.stream {
                            st.uses_default_endpoint = true;
                        }
                        if let Some(ref mut ms) = sess.mic_stream {
                            ms.uses_default_endpoint = true;
                            if ms.opened_endpoint_id.is_none() {
                                ms.opened_endpoint_id =
                                    Some("simulated_active_default_mic_old".to_string());
                            }
                        }
                        // Intentionally keep `observed_mic_change_seq == mic_change_seq` and old mic ID during `1a`,
                        // then flip `simulated_default_mic_id` + bump `mic_change_seq` right before `1b`!
                        mic_privacy.simulated_default_mic_id =
                            Some("simulated_active_default_mic_old".to_string());
                        mic_privacy.observed_mic_change_seq =
                            mic_change_seq.load(Ordering::Acquire);
                        sess.pending_race_mic_id_before_render = Some(new_default_mic_id);
                        sess.force_simulated_render_switch = true;
                        render_endpoint_changed.store(true, Ordering::Release);
                    }
                }
                AudioWorkerCmd::SimulateInjectMicNotification {
                    new_default_mic_id,
                    force_mic_open_failure,
                    bump_mic_change_seq,
                } => {
                    mic_privacy.simulated_default_mic_id = new_default_mic_id;
                    mic_privacy.force_mic_open_failure = force_mic_open_failure;
                    if bump_mic_change_seq {
                        mic_change_seq.fetch_add(1, Ordering::AcqRel);
                    }
                }
                AudioWorkerCmd::SimulateMicChangeBetweenPreCheckAndRenderRebuild {
                    epoch,
                    previous_active_mic_id,
                    new_default_mic_id,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        if let Some(prev_id) = previous_active_mic_id {
                            mic_privacy.force_mic_open_failure = false;
                            mic_privacy.last_active_mic_endpoint_id = Some(prev_id.clone());
                            mic_privacy.simulated_default_mic_id = Some(prev_id.clone());
                            if let Some(ref mut ms) = sess.mic_stream {
                                ms.uses_default_endpoint = true;
                                ms.opened_endpoint_id = Some(prev_id);
                            }
                        } else {
                            sess.mic_stream = None;
                            mic_privacy.force_mic_open_failure = true;
                            mic_privacy.last_active_mic_endpoint_id = None;
                            mic_privacy.simulated_default_mic_id =
                                Some("simulated_unopened_default_mic_old".to_string());
                        }
                        if let Some(ref mut st) = sess.stream {
                            st.uses_default_endpoint = true;
                        }
                        mic_privacy.observed_mic_change_seq =
                            mic_change_seq.load(Ordering::Acquire);
                        sess.pending_mic_change_after_pre_rebuild_check = Some(new_default_mic_id);
                        sess.force_simulated_render_switch = true;
                        render_endpoint_changed.store(true, Ordering::Release);
                    }
                }
                AudioWorkerCmd::SimulatePrivacyChangeWithLateStopEncodeFailure {
                    epoch,
                    reason,
                    encode_error,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && !sess.privacy_route_changed_sent
                    {
                        sess.privacy_route_changed_sent = true;
                        sess.route_invalidated_sent = true;
                        sess.mic_stream = None;
                        sess.stream = None;
                        sess.emit_encode_failure_on_teardown = Some(encode_error);
                        mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::PrivacyRouteChanged {
                                epoch,
                                privacy_event_seq: next_privacy_event_seq(),
                                reason,
                            },
                        );
                    }
                }
                AudioWorkerCmd::SimulateRouteInvalidatedWithLateStopEncodeFailure {
                    epoch,
                    reason,
                    encode_error,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && !sess.route_invalidated_sent
                    {
                        sess.route_invalidated_sent = true;
                        sess.mic_stream = None;
                        sess.stream = None;
                        sess.emit_encode_failure_on_teardown = Some(encode_error);
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::RouteInvalidated { epoch, reason },
                        );
                    }
                }
                AudioWorkerCmd::SimulatePersistentMicOpenFailure {
                    epoch,
                    default_mic_id,
                    retry_interval_ms,
                } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        sess.mic_stream = None;
                        mic_privacy.last_active_mic_endpoint_id = None;
                        mic_privacy.force_mic_open_failure = true;
                        mic_privacy.simulated_default_mic_id = Some(default_mic_id);
                        sess.mic_retry_interval = Duration::from_millis(retry_interval_ms.max(10));
                        sess.last_mic_retry =
                            Instant::now() - sess.mic_retry_interval - Duration::from_millis(5);
                        let unavail = EffectiveMicStatus::Unavailable {
                            reason: "Microphone access denied".to_string(),
                        };
                        sess.mic_status = unavail.clone();
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            epoch,
                            AudioControlEvent::MicStatusChanged {
                                epoch,
                                status: unavail,
                            },
                        );
                    }
                }
                AudioWorkerCmd::SimulateRuntimeEncodeFailure { epoch, error } => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && let Some(ref mut aac) = sess.aac_encoder
                    {
                        aac.inject_next_encode_error(error);
                    }
                }
            }
        }

        if cmd_mailbox.is_stopped() {
            break;
        }

        // If stream was atomically disabled/superseded, drop stale session immediately before touching WASAPI:
        if session_opt
            .as_ref()
            .is_some_and(|s| !cmd_mailbox.is_epoch_live(s.epoch))
        {
            if cmd_mailbox.take_mic_privacy_reset_requested() {
                mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
            }
            teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
        }

        let Some(ref mut sess) = session_opt else {
            if cmd_mailbox.take_mic_privacy_reset_requested() {
                mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
            }
            cmd_mailbox.complete_latest_stop_fences();
            if let Some((cmd_gen, cmd)) = cmd_mailbox.wait_for_cmd(Duration::from_millis(25)) {
                if matches!(cmd, AudioWorkerCmd::Shutdown) {
                    break;
                }
                handle_deferred_idle_cmd(
                    cmd_gen,
                    cmd,
                    &mut session_opt,
                    &mut mic_privacy,
                    &render_endpoint_changed,
                    &mic_change_seq,
                    &control_mailbox,
                    &cmd_mailbox,
                );
            }
            continue;
        };

        // Synchronize live atomic mute/gain state immediately before each WASAPI poll:
        let live_muted = cmd_mailbox.is_mic_muted();
        if live_muted != sess.mixer.is_mic_muted() {
            sess.mic_spec.muted = live_muted;
            sess.mixer.update_mix_params(
                cmd_mailbox.system_gain(),
                cmd_mailbox.mic_gain(),
                live_muted,
            );
            if live_muted {
                sess.pre_origin_mic.clear();
                sess.pre_origin_mic_frames = 0;
            }
        }

        // 1a. Check microphone default-device privacy isolation FIRST:
        if check_and_emit_active_default_mic_privacy_change(
            sess,
            &mut mic_privacy,
            &mic_change_seq,
            &control_mailbox,
            &cmd_mailbox,
            false,
            "Default microphone device changed",
        ) {
            continue;
        }

        // Quiet periodic retry when mic is unavailable/unplugged:
        // NEVER emit `PrivacyRouteChanged` or rebuild/wipe the replay ring buffer when opening the mic fails
        // (`unavailable/denied -> unavailable/denied`)! Only rotate privacy if a newly opened mic differs from
        // an earlier active mic that already recorded in this epoch.
        if sess.mic_spec.enabled
            && cmd_mailbox.is_mic_enabled()
            && !sess.privacy_route_changed_sent
            && sess.mic_stream.is_none()
            && !sess.route_invalidated_sent
            && sess.last_mic_retry.elapsed() >= sess.mic_retry_interval
        {
            sess.last_mic_retry = Instant::now();
            let snap_gen = cmd_mailbox.current_generation();
            let (new_mic, new_status) = if mic_privacy.force_mic_open_failure {
                (
                    None,
                    EffectiveMicStatus::Unavailable {
                        reason: "Microphone access denied".to_string(),
                    },
                )
            } else {
                open_mic_stream_guarded(&sess.mic_spec, &cmd_mailbox, sess.epoch, snap_gen)
            };

            if let Some(opened_mic) = new_mic {
                let candidate_id = mic_privacy
                    .simulated_default_mic_id
                    .clone()
                    .or_else(|| opened_mic.opened_endpoint_id.clone());
                let switched_active_device = sess.mic_spec.endpoint_id.trim().is_empty()
                    && match (&mic_privacy.last_active_mic_endpoint_id, &candidate_id) {
                        (Some(prev), Some(now)) => !prev.eq_ignore_ascii_case(now),
                        (Some(_), None) => true,
                        (None, _) => false,
                    };

                if switched_active_device {
                    drop(opened_mic);
                    sess.privacy_route_changed_sent = true;
                    sess.route_invalidated_sent = true;
                    sess.stream = None;
                    mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
                    emit_control_event(
                        &control_mailbox,
                        &cmd_mailbox,
                        sess.epoch,
                        AudioControlEvent::PrivacyRouteChanged {
                            epoch: sess.epoch,
                            privacy_event_seq: next_privacy_event_seq(),
                            reason: "Default microphone switched to a different device".to_string(),
                        },
                    );
                    continue;
                }

                if candidate_id.is_some() {
                    mic_privacy.last_active_mic_endpoint_id = candidate_id;
                }
                sess.mixer.reset_mic_track(opened_mic.fmt.sample_rate);
                sess.mic_stream = Some(opened_mic);
                sess.mic_status = new_status.clone();
                emit_control_event(
                    &control_mailbox,
                    &cmd_mailbox,
                    sess.epoch,
                    AudioControlEvent::MicStatusChanged {
                        epoch: sess.epoch,
                        status: new_status,
                    },
                );
            } else if new_status != sess.mic_status {
                sess.mic_status = new_status.clone();
                emit_control_event(
                    &control_mailbox,
                    &cmd_mailbox,
                    sess.epoch,
                    AudioControlEvent::MicStatusChanged {
                        epoch: sess.epoch,
                        status: new_status,
                    },
                );
            }
        }

        // Inject late mic-notification race right between `1a` and `1b` when armed by regression tests:
        if let Some(late_mic_id) = sess.pending_race_mic_id_before_render.take() {
            mic_privacy.simulated_default_mic_id = Some(late_mic_id);
            mic_change_seq.fetch_add(1, Ordering::AcqRel);
        }

        // 1b. Check watched PID exit/restart, render endpoint changes, & rescan Discord every 2 seconds.
        // Immediately before committing ANY output/route rebuild, atomically re-verify the active default mic
        // (`force_live_verify_before_rebuild = true`) so a mic change arriving after `1a` ALWAYS emits `PrivacyRouteChanged`!
        if !sess.route_invalidated_sent {
            let watched_exited = sess.stream.as_ref().and_then(|s| {
                s.watched_pid.and_then(|(pid, ct)| {
                    (!is_process_still_alive_with_creation_time(pid, ct)).then_some(pid)
                })
            });
            if let Some(pid) = watched_exited {
                if check_and_emit_active_default_mic_privacy_change(
                    sess,
                    &mut mic_privacy,
                    &mic_change_seq,
                    &control_mailbox,
                    &cmd_mailbox,
                    true,
                    "Default microphone changed during watched-process exit",
                ) {
                    continue;
                }
                sess.route_invalidated_sent = true;
                sess.stream = None;
                emit_control_event(
                    &control_mailbox,
                    &cmd_mailbox,
                    sess.epoch,
                    AudioControlEvent::RouteInvalidated {
                        epoch: sess.epoch,
                        reason: format!("Watched audio target PID {pid} exited"),
                    },
                );
                continue;
            }

            let render_switched = (sess
                .stream
                .as_ref()
                .is_some_and(|s| s.uses_default_endpoint)
                || std::mem::take(&mut sess.force_simulated_render_switch))
                && render_endpoint_changed.swap(false, Ordering::AcqRel);
            if render_switched {
                if check_and_emit_active_default_mic_privacy_change(
                    sess,
                    &mut mic_privacy,
                    &mic_change_seq,
                    &control_mailbox,
                    &cmd_mailbox,
                    true,
                    "Default microphone and render output changed",
                ) {
                    continue;
                }
                // Inject post-precheck mic notification race (`mic_change_seq` bump + new default mic ID
                // arriving AFTER the pre-rebuild mic check above and BEFORE the render-output rebuild completes!):
                if let Some(after_precheck_mic_id) =
                    sess.pending_mic_change_after_pre_rebuild_check.take()
                {
                    mic_privacy.simulated_default_mic_id = Some(after_precheck_mic_id);
                    mic_change_seq.fetch_add(1, Ordering::AcqRel);
                }
                sess.route_invalidated_sent = true;
                sess.stream = None;
                emit_control_event(
                    &control_mailbox,
                    &cmd_mailbox,
                    sess.epoch,
                    AudioControlEvent::RouteInvalidated {
                        epoch: sess.epoch,
                        reason: "Default render audio endpoint changed".to_string(),
                    },
                );
                continue;
            }

            if sess.mode == AudioMode::ExcludeDiscord
                && sess.last_discord_rescan.elapsed() >= DISCORD_RESCAN_INTERVAL
            {
                sess.last_discord_rescan = Instant::now();
                let scan = scan_live_discord_root();
                match (&sess.route, scan) {
                    (
                        EffectiveAudioRoute::ExcludingDiscord { pid: active_pid },
                        DiscordRootResolution::SingleRoot { pid: found_pid, .. },
                    ) if *active_pid == found_pid => {}
                    (
                        EffectiveAudioRoute::MutedExclusionUnavailable { .. },
                        DiscordRootResolution::SingleRoot { pid: new_pid, .. },
                    ) => {
                        if check_and_emit_active_default_mic_privacy_change(
                            sess,
                            &mut mic_privacy,
                            &mic_change_seq,
                            &control_mailbox,
                            &cmd_mailbox,
                            true,
                            "Default microphone changed alongside Discord launch",
                        ) {
                            continue;
                        }
                        sess.route_invalidated_sent = true;
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            sess.epoch,
                            AudioControlEvent::RouteInvalidated {
                                epoch: sess.epoch,
                                reason: format!(
                                    "Discord launched (PID {new_pid}); activating exclusion"
                                ),
                            },
                        );
                        continue;
                    }
                    (EffectiveAudioRoute::ExcludingDiscord { .. }, _other) => {
                        if check_and_emit_active_default_mic_privacy_change(
                            sess,
                            &mut mic_privacy,
                            &mic_change_seq,
                            &control_mailbox,
                            &cmd_mailbox,
                            true,
                            "Default microphone changed alongside Discord tree change",
                        ) {
                            continue;
                        }
                        sess.route_invalidated_sent = true;
                        sess.stream = None;
                        emit_control_event(
                            &control_mailbox,
                            &cmd_mailbox,
                            sess.epoch,
                            AudioControlEvent::RouteInvalidated {
                                epoch: sess.epoch,
                                reason: "Discord process tree changed; muting for privacy"
                                    .to_string(),
                            },
                        );
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // 2. Wait up to 10 ms on active WASAPI handles PLUS the lossless command wake event:
        let render_handles = sess
            .stream
            .as_ref()
            .map(|s| (s.capture.clone(), s.fmt, s.event.raw()));
        let mic_handles = sess
            .mic_stream
            .as_ref()
            .map(|s| (s.capture.clone(), s.fmt, s.event.raw()));
        let cmd_ev_opt = cmd_mailbox.worker_wake_event.as_ref().map(|h| h.raw());

        let mut wait_handles = Vec::with_capacity(3);
        if let Some((_, _, r_ev)) = render_handles.as_ref() {
            wait_handles.push(*r_ev);
        }
        if let Some((_, _, m_ev)) = mic_handles.as_ref() {
            wait_handles.push(*m_ev);
        }
        if let Some(c_ev) = cmd_ev_opt {
            wait_handles.push(c_ev);
        }

        if !wait_handles.is_empty() {
            unsafe {
                let _ = WaitForMultipleObjects(&wait_handles, false, 10);
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }

        // Immediately abort iteration if a lossless StopStream / Shutdown / epoch rotation arrived during wait!
        if !cmd_mailbox.is_epoch_live(sess.epoch) {
            if cmd_mailbox.take_mic_privacy_reset_requested() {
                mic_privacy.reset_for_privacy_boundary(&mic_change_seq);
            }
            teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
            continue;
        }

        // Re-check atomic mute right after wakeup BEFORE reading or pushing any mic packets:
        let live_muted_now = cmd_mailbox.is_mic_muted();
        if live_muted_now != sess.mixer.is_mic_muted() {
            sess.mic_spec.muted = live_muted_now;
            sess.mixer.update_mix_params(
                cmd_mailbox.system_gain(),
                cmd_mailbox.mic_gain(),
                live_muted_now,
            );
            if live_muted_now {
                sess.pre_origin_mic.clear();
                sess.pre_origin_mic_frames = 0;
            }
        }

        // 2a. Drain render stream packets:
        let mut render_invalidated = false;
        if let Some((ref r_cap, r_fmt, _)) = render_handles {
            let pkts = drain_wasapi_capture_packets(
                r_cap,
                r_fmt,
                sess.focus_paused,
                &mut render_invalidated,
            );
            if cmd_mailbox.is_epoch_live(sess.epoch) {
                for (stereo_f32, pkt_qpc_hns, is_discont) in pkts {
                    if let Some(origin) = sess.origin_qpc_hns {
                        let rel_pts = pkt_qpc_hns - origin - sess.paused_accum_hns;
                        sess.mixer
                            .push_system_stereo_f32(&stereo_f32, rel_pts, is_discont);
                    } else {
                        let f_count = stereo_f32.len() / 2;
                        sess.pre_origin_sys
                            .push_back((stereo_f32, pkt_qpc_hns, is_discont));
                        sess.pre_origin_sys_frames += f_count;
                        while sess.pre_origin_sys_frames > 4_800
                            && let Some((old, _, _)) = sess.pre_origin_sys.pop_front()
                        {
                            sess.pre_origin_sys_frames =
                                sess.pre_origin_sys_frames.saturating_sub(old.len() / 2);
                        }
                    }
                }
            }
        }

        if render_invalidated && !sess.route_invalidated_sent {
            if check_and_emit_active_default_mic_privacy_change(
                sess,
                &mut mic_privacy,
                &mic_change_seq,
                &control_mailbox,
                &cmd_mailbox,
                true,
                "Default microphone and output devices changed",
            ) {
                continue;
            }

            sess.route_invalidated_sent = true;
            sess.stream = None;
            emit_control_event(
                &control_mailbox,
                &cmd_mailbox,
                sess.epoch,
                AudioControlEvent::RouteInvalidated {
                    epoch: sess.epoch,
                    reason: "WASAPI audio endpoint invalidated".to_string(),
                },
            );
            continue;
        }

        // 2b. Drain microphone stream packets (gated atomically by `is_mic_enabled` & `!is_mic_muted`!):
        let mut mic_invalidated = false;
        if let Some((ref m_cap, m_fmt, _)) = mic_handles {
            let pkts =
                drain_wasapi_capture_packets(m_cap, m_fmt, sess.focus_paused, &mut mic_invalidated);
            if cmd_mailbox.is_epoch_live(sess.epoch)
                && cmd_mailbox.is_mic_enabled()
                && !cmd_mailbox.is_mic_muted()
            {
                for (stereo_f32, pkt_qpc_hns, is_discont) in pkts {
                    if cmd_mailbox.is_mic_muted() {
                        sess.mixer.update_mix_params(
                            cmd_mailbox.system_gain(),
                            cmd_mailbox.mic_gain(),
                            true,
                        );
                        sess.pre_origin_mic.clear();
                        sess.pre_origin_mic_frames = 0;
                        break;
                    }
                    if let Some(origin) = sess.origin_qpc_hns {
                        let rel_pts = pkt_qpc_hns - origin - sess.paused_accum_hns;
                        sess.mixer
                            .push_mic_stereo_f32(&stereo_f32, rel_pts, is_discont);
                    } else {
                        let f_count = stereo_f32.len() / 2;
                        sess.pre_origin_mic
                            .push_back((stereo_f32, pkt_qpc_hns, is_discont));
                        sess.pre_origin_mic_frames += f_count;
                        while sess.pre_origin_mic_frames > 4_800
                            && let Some((old, _, _)) = sess.pre_origin_mic.pop_front()
                        {
                            sess.pre_origin_mic_frames =
                                sess.pre_origin_mic_frames.saturating_sub(old.len() / 2);
                        }
                    }
                }
            } else if cmd_mailbox.is_mic_muted() {
                sess.mixer.update_mix_params(
                    cmd_mailbox.system_gain(),
                    cmd_mailbox.mic_gain(),
                    true,
                );
                sess.pre_origin_mic.clear();
                sess.pre_origin_mic_frames = 0;
            }
        }

        if mic_invalidated {
            sess.mic_stream = None;
            sess.mixer.reset_mic_track(TARGET_SAMPLE_RATE);
            let status = EffectiveMicStatus::Unavailable {
                reason: "Mic disconnected".to_string(),
            };
            sess.mic_status = status.clone();
            sess.last_mic_retry = Instant::now();
            emit_control_event(
                &control_mailbox,
                &cmd_mailbox,
                sess.epoch,
                AudioControlEvent::MicStatusChanged {
                    epoch: sess.epoch,
                    status,
                },
            );
        }

        // 3. Mix & encode ready 48 kHz chunks (gated atomically by `is_epoch_live` & live atomic `is_mic_muted`):
        if !sess.focus_paused
            && sess.aac_encoder.is_some()
            && cmd_mailbox.is_epoch_live(sess.epoch)
            && let Some(origin) = sess.origin_qpc_hns
        {
            if cmd_mailbox.is_mic_muted() && !sess.mixer.is_mic_muted() {
                sess.mixer.update_mix_params(
                    cmd_mailbox.system_gain(),
                    cmd_mailbox.mic_gain(),
                    true,
                );
            }
            let now_rel = qpc_now_hns() - origin - sess.paused_accum_hns;
            let _ =
                drain_mixer_and_encode(sess, now_rel, &packet_tx, &control_mailbox, &cmd_mailbox);
        }
    }

    teardown_epoch_session(&mut session_opt, &control_mailbox, &cmd_mailbox);
    cmd_mailbox.mark_worker_exited();
    if let Some((en, client)) = notif_enumerator.take() {
        unsafe {
            let _ = en.UnregisterEndpointNotificationCallback(&client);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_deferred_idle_cmd(
    cmd_gen: u64,
    cmd: AudioWorkerCmd,
    session_opt: &mut Option<EpochAudioSession>,
    mic_privacy: &mut WorkerMicPrivacyTracker,
    render_endpoint_changed: &AtomicBool,
    mic_change_seq: &AtomicU64,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
) {
    match cmd {
        AudioWorkerCmd::StopStream => {
            teardown_epoch_session(session_opt, control_mailbox, cmd_mailbox);
        }
        AudioWorkerCmd::StopStreamResetPrivacy => {
            let _ = cmd_mailbox.take_mic_privacy_reset_requested();
            teardown_epoch_session(session_opt, control_mailbox, cmd_mailbox);
            mic_privacy.reset_for_privacy_boundary(mic_change_seq);
        }
        AudioWorkerCmd::SimulateInjectMicNotification {
            new_default_mic_id,
            force_mic_open_failure,
            bump_mic_change_seq,
        } => {
            mic_privacy.simulated_default_mic_id = new_default_mic_id;
            mic_privacy.force_mic_open_failure = force_mic_open_failure;
            if bump_mic_change_seq {
                mic_change_seq.fetch_add(1, Ordering::AcqRel);
            }
        }
        AudioWorkerCmd::StartEpoch {
            epoch,
            mode,
            bitrate_bps,
            game_target,
            pinned_exe_stem,
        } => {
            start_new_audio_epoch_session(
                epoch,
                cmd_gen,
                mode,
                bitrate_bps,
                game_target,
                pinned_exe_stem,
                MicSessionSpec::default(),
                session_opt,
                mic_privacy,
                render_endpoint_changed,
                mic_change_seq,
                control_mailbox,
                cmd_mailbox,
            );
        }
        AudioWorkerCmd::StartEpochWithMix {
            epoch,
            mode,
            bitrate_bps,
            game_target,
            pinned_exe_stem,
            mic,
        } => {
            start_new_audio_epoch_session(
                epoch,
                cmd_gen,
                mode,
                bitrate_bps,
                game_target,
                pinned_exe_stem,
                mic,
                session_opt,
                mic_privacy,
                render_endpoint_changed,
                mic_change_seq,
                control_mailbox,
                cmd_mailbox,
            );
        }
        _ => {}
    }
}

fn drain_mixer_and_encode(
    sess: &mut EpochAudioSession,
    now_rel_pts_hns: i64,
    packet_tx: &Sender<AudioPacketMsg>,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
) -> bool {
    let chunks = sess.mixer.drain_ready_chunks(
        now_rel_pts_hns,
        sess.stream.is_some(),
        sess.mic_stream.is_some() && cmd_mailbox.is_mic_enabled() && !cmd_mailbox.is_mic_muted(),
    );
    for c in chunks {
        if !cmd_mailbox.is_epoch_live(sess.epoch) {
            break;
        }
        if !encode_and_send_grid_chunk(
            sess,
            &c.samples_i16,
            c.start_pts_hns,
            c.duration_hns,
            packet_tx,
            control_mailbox,
            cmd_mailbox,
        ) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn encode_and_send_grid_chunk(
    sess: &mut EpochAudioSession,
    samples_i16: &[i16],
    start_pts_hns: i64,
    duration_hns: i64,
    packet_tx: &Sender<AudioPacketMsg>,
    control_mailbox: &AudioControlMailbox,
    cmd_mailbox: &AudioCommandMailbox,
) -> bool {
    let Some(mut aac) = sess.aac_encoder.take() else {
        return false;
    };
    match aac.encode_grid_pcm(samples_i16, start_pts_hns, duration_hns) {
        Ok(pkts) => {
            sess.aac_encoder = Some(aac);
            for pkt in pkts {
                if !cmd_mailbox.is_epoch_live(sess.epoch) {
                    break;
                }
                emit_audio_packet(packet_tx, cmd_mailbox, sess.epoch, pkt);
            }
            true
        }
        Err(e) => {
            // Do not swallow runtime AAC encoding errors: close broken audio streams and wake supervisor losslessly!
            sess.stream = None;
            sess.mic_stream = None;
            sess.route_invalidated_sent = true;
            emit_control_event(
                control_mailbox,
                cmd_mailbox,
                sess.epoch,
                AudioControlEvent::EncoderFailed {
                    epoch: sess.epoch,
                    error: format!("AAC runtime encoding failed: {e:#}"),
                },
            );
            false
        }
    }
}
