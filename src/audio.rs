use std::collections::HashMap;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{GUID, HRESULT, Interface, Ref, implement};

const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;
pub const TARGET_BITS_PER_SAMPLE: u16 = 16;

/// Stereo 48 kHz 16-bit PCM chunk captured from WASAPI loopback.
pub struct PcmAudioChunk {
    pub samples_i16: Vec<i16>,
    pub frames: usize,
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct AudioActivationHandler {
    state: Arc<(Mutex<Option<HRESULT>>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for AudioActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let hr = unsafe {
            if let Some(op) = activateoperation.as_ref() {
                let mut activate_hr = HRESULT(0);
                let mut unk = None;
                let call_res = op.GetActivateResult(&mut activate_hr, &mut unk);
                if let Err(e) = call_res {
                    e.code()
                } else {
                    activate_hr
                }
            } else {
                HRESULT(-1)
            }
        };

        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(hr);
            cvar.notify_all();
        }
        Ok(())
    }
}

/// Finds the root `Discord.exe` process ID (whose parent process is not `Discord.exe`),
/// allowing Windows 11 Process Loopback to exclude the entire Discord process tree cleanly.
fn find_root_discord_pid() -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let mut discord_procs: HashMap<u32, u32> = HashMap::new();
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul_pos = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                if exe.eq_ignore_ascii_case("Discord.exe")
                    || exe.eq_ignore_ascii_case("DiscordPTB.exe")
                    || exe.eq_ignore_ascii_case("DiscordCanary.exe")
                {
                    discord_procs.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);

        // Pick a Discord PID whose parent is NOT also in discord_procs (root process of the tree).
        for (&pid, &ppid) in &discord_procs {
            if pid != 0 && !discord_procs.contains_key(&ppid) {
                return Some(pid);
            }
        }
        discord_procs.keys().copied().next()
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

/// Attempts Windows 11 Process Loopback excluding `target_exclude_pid` (e.g., Discord voice chat).
fn try_activate_win11_process_loopback(exclude_pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            ..Default::default()
        };
        params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: exclude_pid,
            ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        };

        let blob_size = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
        let blob_ptr = CoTaskMemAlloc(blob_size);
        if blob_ptr.is_null() {
            return Err(anyhow!("CoTaskMemAlloc failed for AUDIOCLIENT_ACTIVATION_PARAMS"));
        }
        ptr::write_unaligned(blob_ptr as *mut AUDIOCLIENT_ACTIVATION_PARAMS, params);

        // Note: `windows` PROPVARIANT implements Drop via PropVariantClear, which automatically
        // calls CoTaskMemFree(pBlobData) when `propvar` goes out of scope.
        let mut propvar = PROPVARIANT::default();
        {
            let inner = &mut *propvar.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob.cbSize = blob_size as u32;
            inner.Anonymous.blob.pBlobData = blob_ptr.cast();
        }

        let state = Arc::new((Mutex::new(None), Condvar::new()));
        let handler: IActivateAudioInterfaceCompletionHandler = AudioActivationHandler {
            state: Arc::clone(&state),
        }
        .into();

        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&propvar),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync call failed")?;

        let (lock, cvar) = &*state;
        let mut guard = lock.lock().map_err(|_| anyhow!("Mutex poisoned"))?;
        let wait_res = cvar
            .wait_timeout_while(guard, Duration::from_secs(2), |res| res.is_none())
            .map_err(|_| anyhow!("Condvar poisoned"))?;
        guard = wait_res.0;

        let hr = guard.ok_or_else(|| anyhow!("Process Loopback activation timed out"))?;
        hr.ok().context("Process Loopback ActivateCompleted returned failure HRESULT")?;

        let mut activate_hr = HRESULT(0);
        let mut activated_unk = None;
        op.GetActivateResult(&mut activate_hr, &mut activated_unk)
            .context("GetActivateResult failed")?;
        activate_hr.ok().context("GetActivateResult inner HRESULT failed")?;

        let unk = activated_unk.context("GetActivateResult returned null IUnknown")?;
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
            return Err(anyhow!("Invalid WAVEFORMATEX dimensions"));
        }

        // WAVE_FORMAT_IEEE_FLOAT == 3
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
                return Err(anyhow!("Unsupported WAVEFORMATEXTENSIBLE subtype/bits ({bits})"));
            }
        } else {
            return Err(anyhow!("Unsupported WAVEFORMATEX tag={tag} bits={bits}"));
        };

        Ok(SourceAudioFormat {
            sample_rate,
            channels,
            bytes_per_frame,
            kind,
        })
    }
}

/// Converts arbitrary shared-mode WASAPI loopback PCM/Float frames into 48 kHz Stereo i16.
fn convert_to_target_i16(raw: &[u8], frames: usize, fmt: SourceAudioFormat) -> Vec<i16> {
    let mut stereo_in = Vec::with_capacity(frames * 2);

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
                let s0 = (f0.clamp(-1.0, 1.0) * 32767.0) as i16;
                let s1 = (f1.clamp(-1.0, 1.0) * 32767.0) as i16;
                (s0, s1)
            }
        };
        stereo_in.push(l);
        stereo_in.push(r);
    }

    if fmt.sample_rate == TARGET_SAMPLE_RATE {
        return stereo_in;
    }

    // Linear stereo resampler to 48 kHz when driver fallback runs at 44.1 kHz / 96 kHz.
    let out_frames =
        ((frames as u64 * TARGET_SAMPLE_RATE as u64) / fmt.sample_rate as u64).max(1) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    let ratio = (fmt.sample_rate as f64) / (TARGET_SAMPLE_RATE as f64);

    for i in 0..out_frames {
        let src_pos = (i as f64) * ratio;
        let idx0 = (src_pos as usize).min(frames.saturating_sub(1));
        let idx1 = (idx0 + 1).min(frames.saturating_sub(1));
        let frac = (src_pos - idx0 as f64) as f32;

        let l0 = stereo_in[idx0 * 2] as f32;
        let r0 = stereo_in[idx0 * 2 + 1] as f32;
        let l1 = stereo_in[idx1 * 2] as f32;
        let r1 = stereo_in[idx1 * 2 + 1] as f32;

        out.push((l0 + (l1 - l0) * frac).clamp(-32768.0, 32767.0) as i16);
        out.push((r0 + (r1 - r0) * frac).clamp(-32768.0, 32767.0) as i16);
    }

    out
}

fn init_loopback_client(
    exclude_discord: bool,
) -> Result<(IAudioClient, IAudioCaptureClient, SourceAudioFormat, HANDLE)> {
    unsafe {
        let desired_fmt = target_pcm_waveformat();
        let autoconvert_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let event = CreateEventW(None, false, false, None)
            .context("Failed creating WASAPI audio wake event")?;

        // 1. Try Windows 11 Process Loopback (excluding Discord tree) when Discord is active.
        if exclude_discord
            && let Some(discord_pid) = find_root_discord_pid()
            && let Ok(client) = try_activate_win11_process_loopback(discord_pid)
            && client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    autoconvert_flags,
                    200_000, // 20 ms buffer in hns
                    0,
                    &desired_fmt,
                    None,
                )
                .is_ok()
            && client.SetEventHandle(event).is_ok()
            && let Ok(capture) = client.GetService::<IAudioCaptureClient>()
        {
            log::info!(
                "WASAPI Windows 11 Process Loopback active (excluding Discord PID {})",
                discord_pid
            );
            let src_fmt = SourceAudioFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as usize,
                bytes_per_frame: 4,
                kind: SourceSampleKind::I16,
            };
            return Ok((client, capture, src_fmt, event));
        }

        // 2. Clean fallback: Standard system WASAPI default render endpoint loopback.
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let endpoint = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("No default audio render endpoint available")?;
        let client: IAudioClient = endpoint
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed")?;

        // First try WASAPI built-in AUTOCONVERTPCM directly to 48 kHz stereo i16:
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
        {
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            let src_fmt = SourceAudioFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as usize,
                bytes_per_frame: 4,
                kind: SourceSampleKind::I16,
            };
            return Ok((client, capture, src_fmt, event));
        }

        // Fallback to native endpoint MixFormat with pure-Rust conversion:
        let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
        let mix_ptr = client.GetMixFormat().context("IAudioClient::GetMixFormat failed")?;
        let src_fmt_res = parse_waveformat(mix_ptr);
        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            200_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr.cast()));

        let src_fmt = src_fmt_res?;
        init_res.context("IAudioClient::Initialize with MixFormat failed")?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;

        Ok((client, capture, src_fmt, event))
    }
}

/// Dedicated background WASAPI loopback capture worker that delivers continuous 48 kHz stereo PCM
/// (automatically inserting zeroed silence packets when no Windows apps are emitting sound).
pub struct WasapiLoopbackWorker {
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WasapiLoopbackWorker {
    pub fn spawn(tx: Sender<PcmAudioChunk>, exclude_discord: bool) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("flashclip-wasapi".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                run_audio_loop(&stop_clone, tx, exclude_discord);
                CoUninitialize();
            })
            .expect("Failed spawning WASAPI audio thread");

        Self {
            stop_flag,
            handle: Some(handle),
        }
    }
}

impl Drop for WasapiLoopbackWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_audio_loop(
    stop: &AtomicBool,
    tx: Sender<PcmAudioChunk>,
    exclude_discord: bool,
) {
    let loopback = init_loopback_client(exclude_discord).ok();
    if let Some((ref client, _, _, _)) = loopback {
        let _ = unsafe { client.Start() };
    }

    // 10 ms silence frame quantum = 480 stereo frames at 48 kHz.
    const SILENCE_FRAMES_10MS: usize = (TARGET_SAMPLE_RATE as usize) / 100;
    let mut last_audio_instant = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        if let Some((_, ref capture, src_fmt, event)) = loopback {
            let wait_rc = unsafe { WaitForSingleObject(event, 10) };
            let mut got_frames = false;

            if wait_rc == WAIT_OBJECT_0 {
                while let Ok(packet_frames) = unsafe { capture.GetNextPacketSize() } {
                    if packet_frames == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = ptr::null_mut();
                    let mut num_frames: u32 = 0;
                    let mut flags: u32 = 0;

                    if unsafe {
                        capture.GetBuffer(
                            &mut data_ptr,
                            &mut num_frames,
                            &mut flags,
                            None,
                            None,
                        )
                    }
                    .is_err()
                    {
                        break;
                    }

                    let frames = num_frames as usize;
                    if frames > 0 {
                        let samples_i16 = if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                            || data_ptr.is_null()
                        {
                            let out_frames = ((frames as u64 * TARGET_SAMPLE_RATE as u64)
                                / src_fmt.sample_rate as u64)
                                .max(1) as usize;
                            vec![0i16; out_frames * 2]
                        } else {
                            let raw_bytes = unsafe {
                                std::slice::from_raw_parts(data_ptr, frames * src_fmt.bytes_per_frame)
                            };
                            convert_to_target_i16(raw_bytes, frames, src_fmt)
                        };

                        let out_frames = samples_i16.len() / 2;
                        let _ = unsafe { capture.ReleaseBuffer(num_frames) };
                        got_frames = true;
                        last_audio_instant = Instant::now();

                        if tx
                            .try_send(PcmAudioChunk {
                                samples_i16,
                                frames: out_frames,
                            })
                            .is_err()
                        {
                            // Receiver full or closed
                        }
                    } else {
                        let _ = unsafe { capture.ReleaseBuffer(num_frames) };
                    }
                }
            }

            // When Windows audio engine is idle (no app playing sound), WASAPI loopback stops firing callbacks.
            // Inject paced 10 ms digital silence frames so AAC stream PTS stays synced with video.
            if !got_frames {
                let elapsed = last_audio_instant.elapsed();
                if elapsed >= Duration::from_millis(20) {
                    let chunks_needed = ((elapsed.as_millis() / 10) as usize).clamp(1, 5);
                    last_audio_instant += Duration::from_millis((chunks_needed * 10) as u64);
                    let total_frames = SILENCE_FRAMES_10MS * chunks_needed;
                    let _ = tx.try_send(PcmAudioChunk {
                        samples_i16: vec![0i16; total_frames * 2],
                        frames: total_frames,
                    });
                }
            }
        } else {
            // No audio device present on machine: synthesize steady 10 ms silence frames.
            thread::sleep(Duration::from_millis(10));
            let _ = tx.try_send(PcmAudioChunk {
                samples_i16: vec![0i16; SILENCE_FRAMES_10MS * 2],
                frames: SILENCE_FRAMES_10MS,
            });
        }
    }

    if let Some((client, _, _, event)) = loopback {
        let _ = unsafe { client.Stop() };
        let _ = unsafe { CloseHandle(event) };
    }
}
