use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use parking_lot::Mutex as ParkingMutex;
use windows::Win32::Foundation::{FILETIME, PROPERTYKEY, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, DEVICE_STATE, EDataFlow,
    ERole, IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{GUID, HRESULT, Interface, PCWSTR, Ref, implement};

use crate::config::AudioMode;
use crate::encoder::AudioAacEncoder;
use crate::ring_buffer::{AudioCodecConfig, EncodedPacket};
use crate::runtime::{AppMfGuard, ComThreadGuard, EffectiveAudioRoute, OwnedHandle};
use crate::timeline::{AudioSampleGrid, FractionalStereoResampler, qpc_now_hns};

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;
pub const TARGET_BITS_PER_SAMPLE: u16 = 16;

const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const DISCORD_RESCAN_INTERVAL: Duration = Duration::from_secs(2);

static ACTIVATION_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessNode {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
    pub creation_time_100ns: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordRootResolution {
    SingleRoot {
        pid: u32,
        creation_time_100ns: u64,
    },
    NotRunning,
    MultipleRoots {
        pids: Vec<u32>,
    },
    Unverifiable {
        reason: String,
    },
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
                reason: format!("Cannot verify process creation time for Discord PID {}", root.pid),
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

/// Notification client detecting default render audio endpoint switches so fallback loopback reopens cleanly.
#[implement(IMMNotificationClient)]
struct EndpointChangeMonitor {
    changed_flag: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for EndpointChangeMonitor_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        self.changed_flag.store(true, Ordering::Release);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        self.changed_flag.store(true, Ordering::Release);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        if flow == eRender && role == eConsole {
            self.changed_flag.store(true, Ordering::Release);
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
        let guard = lock.lock().map_err(|_| anyhow!("Activation mutex poisoned"))?;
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

fn decode_raw_to_stereo_i16(raw: &[u8], frames: usize, fmt: SourceAudioFormat) -> Vec<i16> {
    let mut stereo = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let frame_slice = &raw[f * fmt.bytes_per_frame..(f + 1) * fmt.bytes_per_frame];
        let (l, r) = match fmt.kind {
            SourceSampleKind::I16 => {
                let s0 = i16::from_le_bytes([frame_slice[0], frame_slice[1]]);
                let s1 = if fmt.channels >= 2 {
                    i16::from_le_bytes([frame_slice[2], frame_slice[3]])
                } else {
                    s0
                };
                (s0, s1)
            }
            SourceSampleKind::F32 => {
                let f0 = f32::from_le_bytes([
                    frame_slice[0],
                    frame_slice[1],
                    frame_slice[2],
                    frame_slice[3],
                ]);
                let f1 = if fmt.channels >= 2 {
                    f32::from_le_bytes([
                        frame_slice[4],
                        frame_slice[5],
                        frame_slice[6],
                        frame_slice[7],
                    ])
                } else {
                    f0
                };
                (
                    (f0.clamp(-1.0, 1.0) * 32767.0).round() as i16,
                    (f1.clamp(-1.0, 1.0) * 32767.0).round() as i16,
                )
            }
        };
        stereo.push(l);
        stereo.push(r);
    }
    stereo
}

struct ActiveWasapiStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    fmt: SourceAudioFormat,
    event: OwnedHandle,
    watched_pid: Option<(u32, u64)>,
    uses_default_endpoint: bool,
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
                .and_then(|c| initialize_started_process_client(c, Some((pid, creation_time_100ns))))
                {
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

#[derive(Debug, Clone)]
pub enum AudioWorkerCmd {
    StartEpoch {
        epoch: u64,
        mode: AudioMode,
        bitrate_bps: u32,
        game_target: Option<GameAudioTarget>,
        pinned_exe_stem: Option<String>,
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
    SimulateRuntimeEncodeFailure {
        epoch: u64,
        error: String,
    },
    StopStream,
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
            | Self::RouteInvalidated { epoch, .. }
            | Self::EncoderFailed { epoch, .. } => *epoch,
        }
    }
}

/// Non-blocking, lossless per-epoch control mailbox decoupling audio state transitions (`EpochFormat`,
/// `RouteInvalidated`, `EncoderFailed`) from the bounded AAC packet queue.
/// Even when the packet queue is 100% saturated, control events are never dropped and never block shutdown.
pub struct AudioControlMailbox {
    events: ParkingMutex<VecDeque<AudioControlEvent>>,
    wake_event: Option<Arc<OwnedHandle>>,
}

impl AudioControlMailbox {
    pub fn new(wake_event: Option<Arc<OwnedHandle>>) -> Arc<Self> {
        Arc::new(Self {
            events: ParkingMutex::new(VecDeque::with_capacity(4)),
            wake_event,
        })
    }

    pub fn publish(&self, ev: AudioControlEvent) {
        let ev_epoch = ev.epoch();
        {
            let mut q = self.events.lock();
            // Purge stale events from superseded epochs so memory stays strictly O(1):
            q.retain(|existing| existing.epoch() >= ev_epoch);

            // Coalesce same-epoch duplicate variants without ever losing distinct control transitions:
            match &ev {
                AudioControlEvent::EpochFormat { .. } => {
                    if let Some(slot) = q.iter_mut().find(|e| {
                        e.epoch() == ev_epoch && matches!(e, AudioControlEvent::EpochFormat { .. })
                    }) {
                        *slot = ev;
                    } else {
                        q.push_back(ev);
                    }
                }
                AudioControlEvent::RouteInvalidated { .. } => {
                    let already_queued = q.iter().any(|e| {
                        e.epoch() == ev_epoch
                            && matches!(e, AudioControlEvent::RouteInvalidated { .. })
                    });
                    if !already_queued {
                        q.push_back(ev);
                    }
                }
                AudioControlEvent::EncoderFailed { .. } => {
                    let already_queued = q.iter().any(|e| {
                        e.epoch() == ev_epoch
                            && matches!(e, AudioControlEvent::EncoderFailed { .. })
                    });
                    if !already_queued {
                        q.push_back(ev);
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

    pub fn drain(&self) -> Vec<AudioControlEvent> {
        let mut q = self.events.lock();
        q.drain(..).collect()
    }
}

pub struct AudioCaptureController {
    cmd_tx: Sender<AudioWorkerCmd>,
    control_mailbox: Arc<AudioControlMailbox>,
    stop_flag: Arc<AtomicBool>,
    active_epoch: Arc<AtomicU64>,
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
        let (cmd_tx, cmd_rx) = bounded::<AudioWorkerCmd>(64);
        let control_mailbox = AudioControlMailbox::new(wake_event);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let active_epoch = Arc::new(AtomicU64::new(0));

        let mailbox_clone = Arc::clone(&control_mailbox);
        let stop_clone = Arc::clone(&stop_flag);
        let epoch_clone = Arc::clone(&active_epoch);

        let handle = thread::Builder::new()
            .name("flashclip-audio-worker".into())
            .spawn(move || {
                let _com = ComThreadGuard::init(COINIT_MULTITHREADED);
                let _mf = AppMfGuard::acquire();
                run_audio_worker(cmd_rx, packet_tx, mailbox_clone, stop_clone, epoch_clone);
            })
            .expect("Failed spawning audio worker thread");

        Self {
            cmd_tx,
            control_mailbox,
            stop_flag,
            active_epoch,
            handle: Some(handle),
        }
    }

    pub fn drain_control_events(&self) -> Vec<AudioControlEvent> {
        self.control_mailbox.drain()
    }

    pub fn control_mailbox(&self) -> &Arc<AudioControlMailbox> {
        &self.control_mailbox
    }

    pub fn send(&self, cmd: AudioWorkerCmd) {
        if self.stop_flag.load(Ordering::Acquire) {
            return;
        }
        match &cmd {
            AudioWorkerCmd::StartEpoch { epoch, .. } => {
                // Immediately invalidate any older epoch so an audio thread waiting on `event_tx` aborts stale sends!
                self.active_epoch.store(*epoch, Ordering::Release);
            }
            AudioWorkerCmd::StopStream => {
                self.active_epoch.fetch_add(1, Ordering::AcqRel);
            }
            AudioWorkerCmd::Shutdown => {
                self.stop_flag.store(true, Ordering::Release);
                self.active_epoch.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
        // Bounded wait loop checking `stop_flag` so `send` can never deadlock even if `cmd_tx` is momentarily full:
        let mut pending = cmd;
        for _ in 0..50 {
            if self.stop_flag.load(Ordering::Acquire) && !matches!(pending, AudioWorkerCmd::Shutdown)
            {
                return;
            }
            match self.cmd_tx.try_send(pending) {
                Ok(()) => return,
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(returned)) => {
                    pending = returned;
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    /// Signals atomic stop, invalidates active audio epoch, and joins the worker thread without ever blocking on a full `event_tx`.
    pub fn shutdown_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.active_epoch.fetch_add(1, Ordering::AcqRel);
        let _ = self.cmd_tx.try_send(AudioWorkerCmd::Shutdown);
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
fn emit_control_event(
    mailbox: &AudioControlMailbox,
    stop_flag: &AtomicBool,
    active_epoch: &AtomicU64,
    ev_epoch: u64,
    ev: AudioControlEvent,
) {
    if stop_flag.load(Ordering::Acquire) || active_epoch.load(Ordering::Acquire) != ev_epoch {
        return;
    }
    mailbox.publish(ev);
}

/// Emits a compressed AAC packet over the bounded high-volume data channel using non-blocking `try_send`.
fn emit_audio_packet(
    packet_tx: &Sender<AudioPacketMsg>,
    stop_flag: &AtomicBool,
    active_epoch: &AtomicU64,
    ev_epoch: u64,
    packet: EncodedPacket,
) {
    if stop_flag.load(Ordering::Acquire) || active_epoch.load(Ordering::Acquire) != ev_epoch {
        return;
    }
    let _ = packet_tx.try_send(AudioPacketMsg {
        epoch: ev_epoch,
        packet,
    });
}

struct EpochAudioSession {
    epoch: u64,
    mode: AudioMode,
    stream: Option<ActiveWasapiStream>,
    route: EffectiveAudioRoute,
    aac_encoder: Option<AudioAacEncoder>,
    resampler: FractionalStereoResampler,
    grid: AudioSampleGrid,
    origin_qpc_hns: Option<i64>,
    paused_accum_hns: i64,
    focus_paused: bool,
    pre_origin_staging: VecDeque<(Vec<i16>, i64, bool)>,
    staging_frames: usize,
    last_discord_rescan: Instant,
    route_invalidated_sent: bool,
}

fn run_audio_worker(
    cmd_rx: Receiver<AudioWorkerCmd>,
    packet_tx: Sender<AudioPacketMsg>,
    control_mailbox: Arc<AudioControlMailbox>,
    stop_flag: Arc<AtomicBool>,
    active_epoch: Arc<AtomicU64>,
) {
    let endpoint_changed = Arc::new(AtomicBool::new(false));
    let mut notif_enumerator: Option<(IMMDeviceEnumerator, IMMNotificationClient)> = None;
    unsafe {
        if let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            let client: IMMNotificationClient = EndpointChangeMonitor {
                changed_flag: Arc::clone(&endpoint_changed),
            }
            .into();
            if en.RegisterEndpointNotificationCallback(&client).is_ok() {
                notif_enumerator = Some((en, client));
            }
        }
    }

    let mut session_opt: Option<EpochAudioSession> = None;

    while !stop_flag.load(Ordering::Acquire) {
        // Process all pending control messages first:
        loop {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            match cmd_rx.try_recv() {
                Ok(AudioWorkerCmd::Shutdown) => {
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                Ok(AudioWorkerCmd::StopStream) => {
                    session_opt = None;
                }
                Ok(AudioWorkerCmd::StartEpoch {
                    epoch,
                    mode,
                    bitrate_bps,
                    game_target,
                    pinned_exe_stem,
                }) => {
                    // Drop old stream BEFORE opening new route!
                    session_opt = None;
                    endpoint_changed.store(false, Ordering::Release);

                    if mode == AudioMode::VideoOnly {
                        emit_control_event(
                            &control_mailbox,
                            &stop_flag,
                            &active_epoch,
                            epoch,
                            AudioControlEvent::EpochFormat {
                                epoch,
                                config: None,
                                route: EffectiveAudioRoute::VideoOnly,
                            },
                        );
                        continue;
                    }

                    let aac_encoder = match AudioAacEncoder::new(bitrate_bps) {
                        Ok(enc) => enc,
                        Err(e) => {
                            emit_control_event(
                                &control_mailbox,
                                &stop_flag,
                                &active_epoch,
                                epoch,
                                AudioControlEvent::EncoderFailed {
                                    epoch,
                                    error: format!("AAC encoder initialization failed: {e:#}"),
                                },
                            );
                            continue;
                        }
                    };

                    let (stream, route) =
                        open_route(mode, game_target.as_ref(), pinned_exe_stem.as_deref());
                    let src_rate = stream
                        .as_ref()
                        .map(|s| s.fmt.sample_rate)
                        .unwrap_or(TARGET_SAMPLE_RATE);
                    let aac_cfg = aac_encoder.audio_codec_config();

                    emit_control_event(
                        &control_mailbox,
                        &stop_flag,
                        &active_epoch,
                        epoch,
                        AudioControlEvent::EpochFormat {
                            epoch,
                            config: Some(aac_cfg),
                            route: route.clone(),
                        },
                    );

                    session_opt = Some(EpochAudioSession {
                        epoch,
                        mode,
                        stream,
                        route,
                        aac_encoder: Some(aac_encoder),
                        resampler: FractionalStereoResampler::new(src_rate, TARGET_SAMPLE_RATE),
                        grid: AudioSampleGrid::new(),
                        origin_qpc_hns: None,
                        paused_accum_hns: 0,
                        focus_paused: false,
                        pre_origin_staging: VecDeque::with_capacity(16),
                        staging_frames: 0,
                        last_discord_rescan: Instant::now(),
                        route_invalidated_sent: false,
                    });
                }
                Ok(AudioWorkerCmd::SetVideoOrigin {
                    epoch,
                    origin_qpc_hns,
                }) => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && sess.origin_qpc_hns.is_none()
                    {
                        sess.origin_qpc_hns = Some(origin_qpc_hns);
                        while let Some((samples_48k, qpc_hns, discont)) =
                            sess.pre_origin_staging.pop_front()
                        {
                            sess.staging_frames =
                                sess.staging_frames.saturating_sub(samples_48k.len() / 2);
                            let rel_pts = qpc_hns - origin_qpc_hns - sess.paused_accum_hns;
                            if !feed_48k_into_grid_and_aac(
                                sess,
                                &samples_48k,
                                rel_pts,
                                discont,
                                &packet_tx,
                                &control_mailbox,
                                &stop_flag,
                                &active_epoch,
                            ) {
                                break;
                            }
                        }
                    }
                }
                Ok(AudioWorkerCmd::SetFocusGracePaused {
                    epoch,
                    paused,
                    added_paused_delta_hns,
                }) => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                    {
                        sess.focus_paused = paused;
                        if added_paused_delta_hns > 0 {
                            sess.paused_accum_hns =
                                sess.paused_accum_hns.saturating_add(added_paused_delta_hns);
                        }
                    }
                }
                Ok(AudioWorkerCmd::SimulateRouteInvalidated { epoch, reason }) => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && !sess.route_invalidated_sent
                    {
                        sess.route_invalidated_sent = true;
                        sess.stream = None;
                        emit_control_event(
                            &control_mailbox,
                            &stop_flag,
                            &active_epoch,
                            epoch,
                            AudioControlEvent::RouteInvalidated { epoch, reason },
                        );
                    }
                }
                Ok(AudioWorkerCmd::SimulateRuntimeEncodeFailure { epoch, error }) => {
                    if let Some(ref mut sess) = session_opt
                        && sess.epoch == epoch
                        && let Some(ref mut aac) = sess.aac_encoder
                    {
                        aac.inject_next_encode_error(error);
                    }
                }
                Err(_) => break,
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        let Some(ref mut sess) = session_opt else {
            // Idle when paused or VideoOnly: block up to 25 ms on channel while checking `stop_flag`!
            if let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(25)) {
                match cmd {
                    AudioWorkerCmd::Shutdown => {
                        stop_flag.store(true, Ordering::Release);
                        break;
                    }
                    other => {
                        handle_deferred_idle_cmd(
                            other,
                            &mut session_opt,
                            &endpoint_changed,
                            &control_mailbox,
                            &stop_flag,
                            &active_epoch,
                        );
                    }
                }
            }
            continue;
        };

        // 1. Check watched PID exit/restart immediately & rescan Discord every 2 seconds:
        if !sess.route_invalidated_sent {
            if let Some(ref stream) = sess.stream {
                if let Some((pid, ct)) = stream.watched_pid
                    && !is_process_still_alive_with_creation_time(pid, ct)
                {
                    sess.route_invalidated_sent = true;
                    sess.stream = None;
                    emit_control_event(
                        &control_mailbox,
                        &stop_flag,
                        &active_epoch,
                        sess.epoch,
                        AudioControlEvent::RouteInvalidated {
                            epoch: sess.epoch,
                            reason: format!("Watched audio target PID {pid} exited"),
                        },
                    );
                    continue;
                }
                if stream.uses_default_endpoint && endpoint_changed.swap(false, Ordering::AcqRel) {
                    sess.route_invalidated_sent = true;
                    sess.stream = None;
                    emit_control_event(
                        &control_mailbox,
                        &stop_flag,
                        &active_epoch,
                        sess.epoch,
                        AudioControlEvent::RouteInvalidated {
                            epoch: sess.epoch,
                            reason: "Default render audio endpoint changed".to_string(),
                        },
                    );
                    continue;
                }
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
                    ) if *active_pid == found_pid => {
                        // Still healthy on the exact same single Discord tree!
                    }
                    (
                        EffectiveAudioRoute::MutedExclusionUnavailable { .. },
                        DiscordRootResolution::SingleRoot { pid: new_pid, .. },
                    ) => {
                        sess.route_invalidated_sent = true;
                        emit_control_event(
                            &control_mailbox,
                            &stop_flag,
                            &active_epoch,
                            sess.epoch,
                            AudioControlEvent::RouteInvalidated {
                                epoch: sess.epoch,
                                reason: format!("Discord launched (PID {new_pid}); activating exclusion"),
                            },
                        );
                        continue;
                    }
                    (EffectiveAudioRoute::ExcludingDiscord { .. }, _other) => {
                        sess.route_invalidated_sent = true;
                        sess.stream = None;
                        emit_control_event(
                            &control_mailbox,
                            &stop_flag,
                            &active_epoch,
                            sess.epoch,
                            AudioControlEvent::RouteInvalidated {
                                epoch: sess.epoch,
                                reason: "Discord process tree changed; muting for privacy".to_string(),
                            },
                        );
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // 2. Capture WASAPI packets or synthesize timed silence when muted/idle:
        let mut invalidated_hr = false;
        let mut got_packets = false;

        let stream_handles = sess
            .stream
            .as_ref()
            .map(|s| (s.capture.clone(), s.fmt, s.event.raw()));

        if let Some((capture, stream_fmt, stream_ev)) = stream_handles {
            let wait_rc = unsafe { WaitForSingleObject(stream_ev, 10) };
            if wait_rc == WAIT_OBJECT_0 {
                loop {
                    let pkt_size_res = unsafe { capture.GetNextPacketSize() };
                    match pkt_size_res {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                            invalidated_hr = true;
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
                            invalidated_hr = true;
                        }
                        break;
                    }

                    let frames = num_frames as usize;
                    let _ = device_pos;

                    if frames > 0 && !sess.focus_paused {
                        let is_silent =
                            (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                        let is_discont =
                            (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
                        let ts_error =
                            (flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)) != 0;

                        let stereo_src = if is_silent {
                            vec![0i16; frames * 2]
                        } else {
                            let raw_bytes = unsafe {
                                std::slice::from_raw_parts(
                                    data_ptr,
                                    frames * stream_fmt.bytes_per_frame,
                                )
                            };
                            decode_raw_to_stereo_i16(raw_bytes, frames, stream_fmt)
                        };

                        let _ = unsafe { capture.ReleaseBuffer(num_frames) };
                        got_packets = true;

                        sess.resampler.set_skew_ppm(sess.grid.estimated_slew_ppm());
                        let samples_48k = sess.resampler.process_stereo_i16(&stereo_src);
                        if !samples_48k.is_empty() {
                            let pkt_qpc_hns = if ts_error || qpc_pos_hns == 0 {
                                qpc_now_hns()
                            } else {
                                qpc_pos_hns.min(i64::MAX as u64) as i64
                            };

                            if let Some(origin) = sess.origin_qpc_hns {
                                let rel_pts = pkt_qpc_hns - origin - sess.paused_accum_hns;
                                if !feed_48k_into_grid_and_aac(
                                    sess,
                                    &samples_48k,
                                    rel_pts,
                                    is_discont,
                                    &packet_tx,
                                    &control_mailbox,
                                    &stop_flag,
                                    &active_epoch,
                                ) {
                                    break;
                                }
                            } else {
                                // Retain up to ~100 ms (4,800 frames) pre-origin audio so straddling packet aligns to pts 0:
                                let f48 = samples_48k.len() / 2;
                                sess.pre_origin_staging
                                    .push_back((samples_48k, pkt_qpc_hns, is_discont));
                                sess.staging_frames += f48;
                                while sess.staging_frames > 4_800
                                    && let Some((old, _, _)) = sess.pre_origin_staging.pop_front()
                                {
                                    sess.staging_frames =
                                        sess.staging_frames.saturating_sub(old.len() / 2);
                                }
                            }
                        }
                    } else {
                        let _ = unsafe { capture.ReleaseBuffer(num_frames) };
                    }
                }
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }

        if invalidated_hr && !sess.route_invalidated_sent {
            sess.route_invalidated_sent = true;
            sess.stream = None;
            emit_control_event(
                &control_mailbox,
                &stop_flag,
                &active_epoch,
                sess.epoch,
                AudioControlEvent::RouteInvalidated {
                    epoch: sess.epoch,
                    reason: "WASAPI audio endpoint invalidated".to_string(),
                },
            );
            continue;
        }

        // Synthesize timed silence when muted (`MutedExclusionUnavailable` / `WaitingForGameAudio`)
        // or when Windows render engine is idle (`!got_packets` for > 25 ms behind wall-clock QPC):
        if !got_packets
            && !sess.focus_paused
            && let Some(origin) = sess.origin_qpc_hns
        {
            let now_rel = qpc_now_hns() - origin - sess.paused_accum_hns;
            let silence_target = if sess.stream.is_none() {
                now_rel
            } else {
                now_rel - 250_000
            };
            if silence_target > sess.grid.next_pts_hns()
                && sess.aac_encoder.is_some()
                && let Some(chunk) = sess.grid.advance_silence_to(silence_target)
            {
                let _ = encode_and_send_grid_chunk(
                    sess,
                    &chunk.samples_i16,
                    chunk.start_pts_hns,
                    chunk.duration_hns,
                    &packet_tx,
                    &control_mailbox,
                    &stop_flag,
                    &active_epoch,
                );
            }
        }
    }

    drop(session_opt);
    if let Some((en, client)) = notif_enumerator.take() {
        unsafe {
            let _ = en.UnregisterEndpointNotificationCallback(&client);
        }
    }
}

fn handle_deferred_idle_cmd(
    cmd: AudioWorkerCmd,
    session_opt: &mut Option<EpochAudioSession>,
    endpoint_changed: &AtomicBool,
    control_mailbox: &AudioControlMailbox,
    stop_flag: &AtomicBool,
    active_epoch: &AtomicU64,
) {
    if let AudioWorkerCmd::StartEpoch {
        epoch,
        mode,
        bitrate_bps,
        game_target,
        pinned_exe_stem,
    } = cmd
    {
        *session_opt = None;
        endpoint_changed.store(false, Ordering::Release);
        if mode == AudioMode::VideoOnly {
            emit_control_event(
                control_mailbox,
                stop_flag,
                active_epoch,
                epoch,
                AudioControlEvent::EpochFormat {
                    epoch,
                    config: None,
                    route: EffectiveAudioRoute::VideoOnly,
                },
            );
            return;
        }
        let aac_encoder = match AudioAacEncoder::new(bitrate_bps) {
            Ok(enc) => enc,
            Err(e) => {
                emit_control_event(
                    control_mailbox,
                    stop_flag,
                    active_epoch,
                    epoch,
                    AudioControlEvent::EncoderFailed {
                        epoch,
                        error: format!("AAC encoder initialization failed: {e:#}"),
                    },
                );
                return;
            }
        };
        let (stream, route) =
            open_route(mode, game_target.as_ref(), pinned_exe_stem.as_deref());
        let src_rate = stream
            .as_ref()
            .map(|s| s.fmt.sample_rate)
            .unwrap_or(TARGET_SAMPLE_RATE);
        let aac_cfg = aac_encoder.audio_codec_config();
        emit_control_event(
            control_mailbox,
            stop_flag,
            active_epoch,
            epoch,
            AudioControlEvent::EpochFormat {
                epoch,
                config: Some(aac_cfg),
                route: route.clone(),
            },
        );
        *session_opt = Some(EpochAudioSession {
            epoch,
            mode,
            stream,
            route,
            aac_encoder: Some(aac_encoder),
            resampler: FractionalStereoResampler::new(src_rate, TARGET_SAMPLE_RATE),
            grid: AudioSampleGrid::new(),
            origin_qpc_hns: None,
            paused_accum_hns: 0,
            focus_paused: false,
            pre_origin_staging: VecDeque::with_capacity(16),
            staging_frames: 0,
            last_discord_rescan: Instant::now(),
            route_invalidated_sent: false,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn feed_48k_into_grid_and_aac(
    sess: &mut EpochAudioSession,
    samples_48k: &[i16],
    rel_pts_hns: i64,
    discontinuity: bool,
    packet_tx: &Sender<AudioPacketMsg>,
    control_mailbox: &AudioControlMailbox,
    stop_flag: &AtomicBool,
    active_epoch: &AtomicU64,
) -> bool {
    let chunks = sess
        .grid
        .push_48k_stereo(samples_48k, rel_pts_hns, discontinuity);
    for c in chunks {
        if stop_flag.load(Ordering::Acquire) || active_epoch.load(Ordering::Acquire) != sess.epoch {
            break;
        }
        if !encode_and_send_grid_chunk(
            sess,
            &c.samples_i16,
            c.start_pts_hns,
            c.duration_hns,
            packet_tx,
            control_mailbox,
            stop_flag,
            active_epoch,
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
    stop_flag: &AtomicBool,
    active_epoch: &AtomicU64,
) -> bool {
    let Some(mut aac) = sess.aac_encoder.take() else {
        return false;
    };
    match aac.encode_grid_pcm(samples_i16, start_pts_hns, duration_hns) {
        Ok(pkts) => {
            sess.aac_encoder = Some(aac);
            for pkt in pkts {
                if stop_flag.load(Ordering::Acquire)
                    || active_epoch.load(Ordering::Acquire) != sess.epoch
                {
                    break;
                }
                emit_audio_packet(packet_tx, stop_flag, active_epoch, sess.epoch, pkt);
            }
            true
        }
        Err(e) => {
            // Do not swallow runtime AAC encoding errors: close broken audio stream and wake supervisor losslessly!
            sess.stream = None;
            sess.route_invalidated_sent = true;
            emit_control_event(
                control_mailbox,
                stop_flag,
                active_epoch,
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
