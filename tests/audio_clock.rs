use flashclip::audio::{DiscordRootResolution, ProcessNode, resolve_single_discord_root};
use flashclip::ring_buffer::HNS_PER_SEC;
use flashclip::timeline::{AudioSampleGrid, FractionalStereoResampler, frames_to_hns};

#[test]
fn test_fractional_resampler_irregular_chunks_and_skew_across_44k1_48k_96k() {
    // 1. 44.1 kHz -> 48 kHz over 10 seconds with irregular prime-sized chunks (37, 113, 257, 509 frames):
    let mut r44 = FractionalStereoResampler::new(44_100, 48_000);
    let total_in_44 = 44_100 * 10;
    let chunk_sizes = [37usize, 113, 257, 509, 1024];
    let mut fed = 0usize;
    let mut out_frames_48 = 0usize;
    let mut step_idx = 0usize;

    while fed < total_in_44 {
        let take = chunk_sizes[step_idx % chunk_sizes.len()].min(total_in_44 - fed);
        step_idx += 1;
        let mut buf = Vec::with_capacity(take * 2);
        for i in 0..take {
            let phase = ((fed + i) as f32) * 2.0 * std::f32::consts::PI * 440.0 / 44_100.0;
            let s = (phase.sin() * 16_000.0) as i16;
            buf.push(s);
            buf.push(-s);
        }
        fed += take;
        let resampled = r44.process_stereo_i16(&buf);
        out_frames_48 += resampled.len() / 2;
    }

    // Without carry, flooring per chunk would lose hundreds of frames; with carry we stay within <= 2 samples of 480,000!
    assert!(
        (out_frames_48 as isize - 480_000).abs() <= 2,
        "Expected ~480,000 frames from 10s of 44.1kHz, got {out_frames_48}"
    );

    // 2. 96 kHz -> 48 kHz with +100 ppm clock skew slew over 5 seconds (480,000 in -> ~239,976 out):
    let mut r96 = FractionalStereoResampler::new(96_000, 48_000);
    r96.set_skew_ppm(100.0);
    let mut out_96 = 0usize;
    for _ in 0..500 {
        let block = vec![4000i16; 960 * 2];
        out_96 += r96.process_stereo_i16(&block).len() / 2;
    }
    assert!(
        (out_96 as isize - 239_976).abs() <= 3,
        "Expected ~239,976 frames with +100 ppm slew, got {out_96}"
    );
}

#[test]
fn test_audio_sample_grid_pre_origin_silence_gaps_and_overlap_trim() {
    let mut grid = AudioSampleGrid::new();

    // 1. Straddling pre-origin packet (-5 ms .. +5 ms = 480 frames at 48 kHz):
    // First 240 frames (< 0) discarded, remaining 240 frames emitted starting at PTS 0!
    let pkt_straddle = vec![1000i16; 480 * 2];
    let c0 = grid.push_48k_stereo(&pkt_straddle, -50_000, false);
    assert_eq!(c0.len(), 1);
    assert_eq!(c0[0].start_pts_hns, 0);
    assert_eq!(c0[0].samples_i16.len() / 2, 240);
    assert_eq!(grid.cumulative_frames(), 240);

    // 2. Normal packet within 30 ms jitter (+10 ms drift at 15 ms = 150,000 hns vs expected 50,000 hns):
    let c1 = grid.push_48k_stereo(&vec![2000i16; 480 * 2], 150_000, false);
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0].start_pts_hns, frames_to_hns(240));
    assert_eq!(grid.silence_frames_inserted(), 0);

    // 3. Uncovered gap > 30 ms (jump ahead by 100 ms = 1,000,000 hns = 4,800 frames):
    let expected_now = grid.next_pts_hns();
    let c2 = grid.push_48k_stereo(&vec![3000i16; 480 * 2], expected_now + 1_000_000, true);
    assert_eq!(c2.len(), 2); // [silence_pad, audio_data]
    assert_eq!(c2[0].samples_i16.len() / 2, 4_800);
    assert!(c2[0].samples_i16.iter().all(|&s| s == 0));
    assert!(c2[1].start_pts_hns > c2[0].start_pts_hns);

    // 4. Backward overlapping timestamp (-50 ms = -500,000 hns = 2,400 frames overlap on a 3,000-frame packet):
    // Must discard 2,400 overlapping frames and emit 600 monotonic frames with NO backward PTS jump!
    let prev_end_pts = grid.next_pts_hns();
    let c3 = grid.push_48k_stereo(&vec![4000i16; 3_000 * 2], prev_end_pts - 500_000, false);
    assert_eq!(c3.len(), 1);
    assert_eq!(c3[0].start_pts_hns, prev_end_pts);
    assert_eq!(c3[0].samples_i16.len() / 2, 600);
    assert_eq!(grid.overlap_frames_discarded(), 2_400);

    // 5. Timed silence advance to 1.0s:
    let sil = grid.advance_silence_to(HNS_PER_SEC).expect("silence chunk");
    assert!(sil.start_pts_hns >= c3[0].start_pts_hns);
}

#[test]
fn test_discord_privacy_root_resolution_never_broadens_capture() {
    // 1. Discord absent -> NotRunning
    let procs_none = vec![ProcessNode {
        pid: 100,
        parent_pid: 4,
        exe_name: "explorer.exe".to_string(),
        creation_time_100ns: Some(12345),
    }];
    assert_eq!(
        resolve_single_discord_root(&procs_none),
        DiscordRootResolution::NotRunning
    );

    // 2. Single Discord desktop tree (root 500 + child GPU/Audio processes 501, 502):
    let procs_single = vec![
        ProcessNode {
            pid: 500,
            parent_pid: 100,
            exe_name: "Discord.exe".to_string(),
            creation_time_100ns: Some(999_888),
        },
        ProcessNode {
            pid: 501,
            parent_pid: 500,
            exe_name: "Discord.exe".to_string(),
            creation_time_100ns: Some(999_900),
        },
        ProcessNode {
            pid: 502,
            parent_pid: 500,
            exe_name: "Discord.exe".to_string(),
            creation_time_100ns: Some(999_910),
        },
    ];
    assert_eq!(
        resolve_single_discord_root(&procs_single),
        DiscordRootResolution::SingleRoot {
            pid: 500,
            creation_time_100ns: 999_888
        }
    );

    // 3. Multiple roots (Discord Stable + Discord Canary running simultaneously) -> MultipleRoots (mutes safely!)
    let mut procs_multi = procs_single.clone();
    procs_multi.push(ProcessNode {
        pid: 800,
        parent_pid: 100,
        exe_name: "DiscordCanary.exe".to_string(),
        creation_time_100ns: Some(1_111_222),
    });
    assert_eq!(
        resolve_single_discord_root(&procs_multi),
        DiscordRootResolution::MultipleRoots {
            pids: vec![500, 800]
        }
    );

    // 4. Permission failure reading process creation time -> Unverifiable (mutes safely!)
    let procs_unverifiable = vec![ProcessNode {
        pid: 500,
        parent_pid: 100,
        exe_name: "Discord.exe".to_string(),
        creation_time_100ns: None,
    }];
    assert!(matches!(
        resolve_single_discord_root(&procs_unverifiable),
        DiscordRootResolution::Unverifiable { .. }
    ));
}

#[test]
fn test_phase2_mixer_all_four_route_combinations_clipping_limiter_mute_disconnect_and_drift() {
    use flashclip::audio::classify_mic_open_error;
    use flashclip::mixer::{
        FractionalFloatStereoResampler, RealTimeAudioMixer, StereoSoftLimiter,
        pcm_i16_to_stereo_f32,
    };
    use windows::Win32::Foundation::E_ACCESSDENIED;
    use windows_core::HRESULT;

    // 1. Explicit microphone open error classification (denial & explicit-device non-fallback):
    assert_eq!(
        classify_mic_open_error(false, E_ACCESSDENIED),
        "Mic access denied"
    );
    assert_eq!(
        classify_mic_open_error(true, HRESULT(0x80070490u32 as i32)),
        "Selected mic disconnected"
    );

    // Helper generating `frames` of mono or stereo sine at `freq_hz` & `sample_rate`:
    let gen_sine_f32 =
        |frames: usize, sample_rate: u32, freq_hz: f32, amp: f32, mono: bool| -> Vec<f32> {
            let mut raw_i16 = Vec::with_capacity(frames * if mono { 1 } else { 2 });
            for i in 0..frames {
                let ph = (i as f32) * 2.0 * std::f32::consts::PI * freq_hz / (sample_rate as f32);
                let s = (ph.sin() * amp * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                raw_i16.push(s);
                if !mono {
                    raw_i16.push(s);
                }
            }
            pcm_i16_to_stereo_f32(&raw_i16, if mono { 1 } else { 2 })
        };

    // Goertzel single-bin magnitude probe at `target_hz` on interleaved stereo `i16` (Left channel):
    let probe_freq_power = |stereo_i16: &[i16], target_hz: f64| -> f64 {
        let n = stereo_i16.len() / 2;
        if n == 0 {
            return 0.0;
        }
        let k = ((n as f64) * target_hz / 48_000.0).round();
        let omega = 2.0 * std::f64::consts::PI * k / (n as f64);
        let coeff = 2.0 * omega.cos();
        let mut s_prev = 0.0_f64;
        let mut s_prev2 = 0.0_f64;
        for f in 0..n {
            let x = (stereo_i16[f * 2] as f64) / 32768.0;
            let s = x + coeff * s_prev - s_prev2;
            s_prev2 = s_prev;
            s_prev = s;
        }
        let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
        (power.max(0.0)).sqrt() / (n as f64)
    };

    let sys_440 = gen_sine_f32(4_800, 48_000, 440.0, 0.45, false); // 100 ms @ 48 kHz stereo
    let mic_1000_mono_44k = gen_sine_f32(4_410, 44_100, 1000.0, 0.45, true); // 100 ms @ 44.1 kHz mono

    // 2. Combination A: System Active + Mic Active (44.1 kHz mono mapped equally to L/R + 48 kHz stereo):
    let mut mix_both = RealTimeAudioMixer::new(48_000, 44_100, 1.0, 1.0, false);
    mix_both.push_system_stereo_f32(&sys_440, 0, false);
    mix_both.push_mic_stereo_f32(&mic_1000_mono_44k, 0, false);
    let chunks_both = mix_both.drain_ready_chunks(1_000_000, true, true);
    let pcm_both: Vec<i16> = chunks_both
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    assert!(pcm_both.len() >= 4_700 * 2);
    assert!(
        probe_freq_power(&pcm_both, 440.0) > 0.15,
        "Missing 440 Hz game tone in mixed output"
    );
    assert!(
        probe_freq_power(&pcm_both, 1000.0) > 0.15,
        "Missing 1000 Hz mono mic tone in mixed output"
    );
    // Verify mono mic mapped symmetrically to both L and R:
    let l_rms: f64 = pcm_both
        .iter()
        .step_by(2)
        .map(|&s| (s as f64).powi(2))
        .sum();
    let r_rms: f64 = pcm_both
        .iter()
        .skip(1)
        .step_by(2)
        .map(|&s| (s as f64).powi(2))
        .sum();
    assert!(((l_rms - r_rms).abs() / l_rms.max(1.0)) < 0.01);

    // 3. Combination B: System Active + Mic Off:
    let mut mix_sys_only = RealTimeAudioMixer::new(48_000, 44_100, 1.0, 1.0, false);
    mix_sys_only.push_system_stereo_f32(&sys_440, 0, false);
    let pcm_sys: Vec<i16> = mix_sys_only
        .drain_ready_chunks(1_000_000, true, false)
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    assert!(probe_freq_power(&pcm_sys, 440.0) > 0.15);
    assert!(probe_freq_power(&pcm_sys, 1000.0) < 0.01);

    // 4. Combination C: System Muted (`ExcludeDiscord` unavailable) + Mic Active:
    let mut mix_mic_only = RealTimeAudioMixer::new(48_000, 44_100, 1.0, 1.0, false);
    mix_mic_only.push_mic_stereo_f32(&mic_1000_mono_44k, 0, false);
    let pcm_mic: Vec<i16> = mix_mic_only
        .drain_ready_chunks(1_000_000, false, true)
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    assert!(probe_freq_power(&pcm_mic, 440.0) < 0.01);
    assert!(probe_freq_power(&pcm_mic, 1000.0) > 0.15);

    // 5. Combination D: Both Muted -> Timed Digital Silence:
    let mut mix_silent = RealTimeAudioMixer::new(48_000, 48_000, 1.0, 1.0, true);
    let pcm_sil: Vec<i16> = mix_silent
        .drain_ready_chunks(1_000_000, false, false)
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    assert_eq!(pcm_sil.len() / 2, 4_800);
    assert!(pcm_sil.iter().all(|&s| s == 0));

    // 6. Full-scale overload clipping protection (`1.0` game + `1.0` mic at `2.0x` boost = `+12 dBFS` raw sum `4.0`!):
    let hot_sys = gen_sine_f32(4_800, 48_000, 440.0, 1.0, false);
    let hot_mic = gen_sine_f32(4_800, 48_000, 1000.0, 1.0, false);
    let mut mix_hot = RealTimeAudioMixer::new(48_000, 48_000, 2.0, 2.0, false);
    mix_hot.push_system_stereo_f32(&hot_sys, 0, false);
    mix_hot.push_mic_stereo_f32(&hot_mic, 0, false);
    let pcm_hot: Vec<i16> = mix_hot
        .drain_ready_chunks(1_000_000, true, true)
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    let max_abs = pcm_hot.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0);
    // Ceiling is -0.30 dBFS (~31,655 < 32,767): zero digital hard-clipping!
    assert!(
        (28_000..=31_700).contains(&max_abs),
        "Soft-knee peak limiter failed: max_abs={max_abs} (expected 28000..=31700)"
    );
    // Quiet signal below knee (`0.5`) passes with exact unity gain (`1.0`):
    let mut lim = StereoSoftLimiter::new(48_000);
    let (ql, qr) = lim.process_frame(0.5, -0.25);
    assert!((ql - 0.5).abs() < 1e-6 && (qr + 0.25).abs() < 1e-6);

    // 7. Live Mic Mute purges queued unmixed mic frames immediately AND stalled/unplugged mic NEVER stalls system audio:
    let mut mix_live = RealTimeAudioMixer::new(48_000, 48_000, 1.0, 1.0, false);
    mix_live.push_mic_stereo_f32(&hot_mic, 0, false);
    // Mute BEFORE draining: queued pre-mute mic audio must be purged immediately!
    mix_live.update_mix_params(1.0, 1.0, true);
    mix_live.push_system_stereo_f32(&sys_440, 0, false);
    let pcm_muted: Vec<i16> = mix_live
        .drain_ready_chunks(1_000_000, true, true)
        .into_iter()
        .flat_map(|c| c.samples_i16)
        .collect();
    assert!(probe_freq_power(&pcm_muted, 440.0) > 0.15);
    assert!(
        probe_freq_power(&pcm_muted, 1000.0) < 0.005,
        "Pre-mute queued microphone voice leaked after mute toggle!"
    );

    // Unmute mic, then simulate mic stalling/unplugging (0 mic packets while 500 ms of system packets arrive):
    let mut mix_stalled_mic = RealTimeAudioMixer::new(48_000, 48_000, 1.0, 1.0, false);
    let mut drained_sys_frames = 0usize;
    for step in 0..25i64 {
        // 25 x 20 ms = 500 ms of system audio, ZERO mic packets despite `mic_active = true`:
        let chunk_sys = gen_sine_f32(960, 48_000, 440.0, 0.4, false);
        let pts = step * 200_000;
        mix_stalled_mic.push_system_stereo_f32(&chunk_sys, pts, false);
        let out = mix_stalled_mic.drain_ready_chunks(pts + 200_000, true, true);
        for c in out {
            drained_sys_frames += c.samples_i16.len() / 2;
        }
    }
    // System audio must keep flowing smoothly (within the 25 ms = 1,200-frame holdback window of 24,000 frames):
    assert!(
        drained_sys_frames >= 24_000 - 1_200,
        "Stalled microphone blocked system audio! Only {drained_sys_frames}/24000 frames drained"
    );

    // 8. Independent float resampler clock-skew drift (+150 ppm USB mic):
    let mut r_float = FractionalFloatStereoResampler::new(48_000, 48_000);
    r_float.set_skew_ppm(150.0);
    let mut total_f = 0usize;
    for _ in 0..100 {
        total_f += r_float.process_stereo_f32(&vec![0.25_f32; 480 * 2]).len() / 2;
    }
    assert!((total_f as isize - 47_993).abs() <= 2);
}
