//! Live end-to-end check of the native Yandex download pipeline.
//!
//! Ignored by default: it needs network access to Yandex and a valid token
//! in `~/.config/volna/yandex_token` (or `VOLNA_YANDEX_TOKEN`). Run locally
//! with `cargo test --test yandex_live --release -- --ignored --nocapture`.
#![cfg(not(feature = "soulseek-edition"))]
use std::path::PathBuf;
use volna::catalog::{Match, Row};
use volna::yandex;

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(".config"))
        .join("volna")
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"))
}

#[test]
#[ignore]
fn live_download_empire_state_of_mind() {
    let row = Row {
        id: "417474".into(),
        title: "Empire State Of Mind".into(),
        artist: "Jay-Z, Alicia Keys".into(),
        album: "The Hits Collection Volume One".into(),
        duration_ms: 276_920,
        local: Match::Missing,
        genre: Some("rap".into()),
        year: Some(2010),
        track: Some(9),
        release_date: Some("2010-11-22T00:00:00+03:00".into()),
    };
    let destination =
        std::env::temp_dir().join(format!("volna-yandex-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&destination);
    std::fs::create_dir_all(&destination).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let result = yandex::download(&row, &destination, &config_dir(), tx);
    let status = result.unwrap_or_else(|error| panic!("download failed: {error}"));
    println!("published: {status}");
    // Drain progress events; the last one must report the full size.
    let mut last = 0;
    while let Ok(update) = rx.try_recv() {
        last = update.bytes;
    }
    assert!(last > 1_000_000, "progress never reported bytes: {last}");
    let filename = status
        .strip_prefix("Downloaded ")
        .expect("fresh folder must publish a new file");
    let path = destination.join(filename);
    let meta = std::fs::metadata(&path).unwrap();
    println!("file: {} bytes", meta.len());
    // The published file must pass the same verification Volna applies.
    if volna::library::check_flac(&path).is_err() {
        panic!("flac -t failed");
    }
    let track = volna::library::read_track_from_path(&path).expect("tags unreadable");
    println!(
        "track: {} — {} · {:.1}s · luna_id {:?}",
        track.artist, track.title, track.duration, track.luna_id
    );
    assert_eq!(track.format, "FLAC");
    assert_eq!(track.luna_id.as_deref(), Some("417474"));
    assert!((track.duration * 1000.0 - 276_920.0).abs() <= 2000.0);
    assert_eq!(track.genre.as_deref(), Some("rap"));
    let _ = std::fs::remove_dir_all(&destination);
}
