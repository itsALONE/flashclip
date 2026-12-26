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
