use flashclip::budget::{
    MIB, SystemMemorySnapshot, compute_planned_ring_bytes, estimate_achievable_seconds,
    plan_replay_budget, suggest_fit_video_bitrate_bps,
};
use flashclip::config::{
    AudioMode, CONFIG_SCHEMA_VERSION, FlashClipConfig, MonitorMode, OutputPreset, RamMode,
    parse_hotkey, sanitize_game_name,
};

#[test]
fn test_fresh_defaults_and_phase1_v2_300s_fixture_roundtrip() {
    let fresh = FlashClipConfig::default();
    assert_eq!(fresh.schema_version, CONFIG_SCHEMA_VERSION);
    assert_eq!(fresh.monitor_mode, MonitorMode::Primary);
    assert_eq!(fresh.output_preset, OutputPreset::Native);
    assert_eq!(fresh.buffer_seconds, 45);
    assert_eq!(fresh.ram_mode, RamMode::Auto);
    assert_eq!(fresh.quick_seconds, 20);
    assert_eq!(fresh.quick_hotkey, "F8");
    assert_eq!(fresh.full_hotkey, "Alt+F10");
    assert_eq!(fresh.audio_mode, AudioMode::ExcludeDiscord);
    assert!(!fresh.mic_enabled);
    assert!(!fresh.start_with_windows);

    let fixture_v2 = r#"
schema_version = 2
monitor_mode = "primary"
output_preset = "native"
fps = 60
video_bitrate_bps = 14000000
audio_bitrate_bps = 160000
buffer_seconds = 300
ram_mode = "auto"
quick_seconds = 20
quick_hotkey = "F8"
full_hotkey = "Alt+F10"
full_alias_hotkey = ""
audio_mode = "exclude_discord"
mic_enabled = false
start_with_windows = false
idle_minutes = 0
"#;
    let (parsed, report) = FlashClipConfig::parse_and_migrate_str(fixture_v2).unwrap();
    assert!(!report.migrated_from_v1);
    assert_eq!(parsed.buffer_seconds, 300);
    assert_eq!(parsed.quick_seconds, 20);
    assert_eq!(parsed.ram_mode, RamMode::Auto);
    assert_eq!(parsed.audio_mode, AudioMode::ExcludeDiscord);

    // Round-trip through TOML serializer and verify 300s survives untouched:
    let serialized = toml::to_string_pretty(&parsed).unwrap();
    let (reloaded, rep2) = FlashClipConfig::parse_and_migrate_str(&serialized).unwrap();
    assert!(!rep2.migrated_from_v1);
    assert_eq!(reloaded.buffer_seconds, 300);
    assert_eq!(reloaded.quick_seconds, 20);
    assert_eq!(reloaded.quick_hotkey, "F8");
    assert_eq!(reloaded.full_hotkey, "Alt+F10");
}

#[test]
fn test_v1_migration_auto_compress_on_and_off_and_custom_ram() {
    // 1. Stock v1 config (90 MB, discord_auto_compress = true) -> Auto RAM + F8 Quick / Alt+F10 Full
    let v1_stock = r#"
buffer_seconds = 60
max_ram_mb = 90
fps = 60
video_bitrate_bps = 14000000
audio_bitrate_bps = 160000
hotkey = "F8"
secondary_hotkey = "Alt+F10"
discord_auto_compress = true
exclude_discord_audio = true
"#;
    let (c1, r1) = FlashClipConfig::parse_and_migrate_str(v1_stock).unwrap();
    assert!(r1.migrated_from_v1);
    assert_eq!(c1.ram_mode, RamMode::Auto);
    assert_eq!(c1.quick_hotkey, "F8");
    assert_eq!(c1.full_hotkey, "Alt+F10");
    assert!(c1.full_alias_hotkey.is_empty());
    assert_eq!(c1.audio_mode, AudioMode::ExcludeDiscord);
    assert!(!c1.mic_enabled);
    assert!(!c1.start_with_windows);

    // 2. v1 config with discord_auto_compress = false & custom 200 MB RAM -> Quick unbound, Full gets primary + alias, Fixed 200 MiB
    let v1_no_discord = r#"
buffer_seconds = 45
max_ram_mb = 200
hotkey = "F9"
secondary_hotkey = "Alt+F10"
discord_auto_compress = false
exclude_discord_audio = false
"#;
    let (c2, r2) = FlashClipConfig::parse_and_migrate_str(v1_no_discord).unwrap();
    assert!(r2.migrated_from_v1);
    assert_eq!(c2.ram_mode, RamMode::Fixed);
    assert_eq!(c2.max_ram_mib, 200);
    assert!(
        c2.quick_hotkey.is_empty(),
        "Quick hotkey must remain unbound when legacy auto-compress was off"
    );
    assert_eq!(c2.full_hotkey, "F9");
    assert_eq!(c2.full_alias_hotkey, "Alt+F10");
    assert_eq!(c2.audio_mode, AudioMode::IncludeAll);
}

#[test]
fn test_malformed_unknown_schema_and_duplicate_hotkeys_rejected() {
    assert!(FlashClipConfig::parse_and_migrate_str("not valid toml === [").is_err());
    assert!(
        FlashClipConfig::parse_and_migrate_str("schema_version = 99\nbuffer_seconds = 45").is_err()
    );

    let dup_hk = r#"
schema_version = 2
quick_hotkey = "Alt+F10"
full_hotkey = "alt + f10"
"#;
    assert!(FlashClipConfig::parse_and_migrate_str(dup_hk).is_err());
    assert!(parse_hotkey("F12").is_err());
}

#[test]
fn test_utf8_titles_and_reserved_dos_basenames() {
    assert_eq!(sanitize_game_name("黑神话：悟空"), "黑神话：悟空");
    assert_eq!(sanitize_game_name("لعبة"), "لعبة");
    assert_eq!(sanitize_game_name("CON.txt"), "Game_CON.txt");
    assert_eq!(sanitize_game_name("aux.mp4"), "Game_aux.mp4");
    assert_eq!(sanitize_game_name("COM\u{00b9}.exe"), "Game_COM\u{00b9}");
    assert_eq!(
        sanitize_game_name(r"C:\Program Files\Discord\Discord.exe"),
        "Discord"
    );
}

#[test]
fn test_section_2_5_ram_budget_table_and_shortfall_math() {
    // Verify exact planned ring MiB table from UPGRADE_PLAN.md Section 2.5 at 14 Mb/s video + 160 kb/s audio @ 60 fps:
    let cases: &[(u32, u64, usize)] = &[
        (30, 53_100_000, 66),
        (45, 79_650_000, 96),
        (60, 106_200_000, 127),
        (120, 212_400_000, 250),
        (180, 318_600_000, 372),
        (300, 531_000_000, 617),
        (600, 1_062_000_000, 1229),
    ];

    for &(secs, exp_payload, exp_mib) in cases {
        let (payload, _planned_bytes, planned_mib) =
            compute_planned_ring_bytes(secs, 60, 14_000_000, 160_000).unwrap();
        assert_eq!(payload, exp_payload, "Payload mismatch at {secs}s");
        assert_eq!(planned_mib, exp_mib, "Planned MiB mismatch at {secs}s");
    }

    // Also test 5s and 1800s (30 min) & high bitrates (60 Mb/s @ 120 fps) without arithmetic overflow:
    let (_, _, mib_5s) = compute_planned_ring_bytes(5, 60, 14_000_000, 160_000).unwrap();
    assert!((14..=16).contains(&mib_5s));
    let (_, _, mib_1800s) = compute_planned_ring_bytes(1800, 120, 60_000_000, 192_000).unwrap();
    assert!(mib_1800s > 12_000);

    // Test 16 GiB gaming PC with >= 4 GiB free & commit headroom -> 1024 MiB Auto ceiling -> 300s (617 MiB) fits with 16 MiB spill (633 MiB hard cap):
    let host_16g = SystemMemorySnapshot {
        total_phys_bytes: 16 * 1024 * (MIB as u64),
        avail_phys_bytes: 8 * 1024 * (MIB as u64),
        remaining_commit_bytes: 10 * 1024 * (MIB as u64),
    };
    let plan_300 = plan_replay_budget(
        RamMode::Auto,
        256,
        300,
        60,
        14_000_000,
        160_000,
        host_16g,
        0,
    )
    .unwrap();
    assert!(plan_300.fits_requested_duration);
    assert_eq!(plan_300.ceiling_mib, 1024);
    assert_eq!(plan_300.planned_mib, 617);
    assert_eq!(plan_300.live_target_bytes, 617 * MIB);
    assert_eq!(plan_300.hard_cap_bytes, (617 + 16) * MIB);

    // Test 512 MiB constrained ceiling for 300s -> "~4:08 estimated at 512 MiB" & 11.5 Mb/s Fit video suggestion!
    let est_512 = estimate_achievable_seconds(512 * MIB, 60, 14_000_000, 160_000);
    assert_eq!(est_512, 248); // 4 minutes 08 seconds!
    let fit_bps = suggest_fit_video_bitrate_bps(512 * MIB, 300, 60, 160_000).unwrap();
    assert_eq!(fit_bps, 11_500_000);

    let constrained_plan = plan_replay_budget(
        RamMode::Fixed,
        512,
        300,
        60,
        14_000_000,
        160_000,
        host_16g,
        0,
    )
    .unwrap();
    assert!(!constrained_plan.fits_requested_duration);
    assert_eq!(
        constrained_plan.shortfall_notice.as_deref(),
        Some("5:00 requested · ~4:08 estimated at 512 MiB")
    );
}
