//! Volna — a modern terminal music player.
//!
//! The crate is split into a reusable library (this file) and a thin binary
//! (`src/main.rs`) so the core logic can be exercised by integration tests.

pub mod app;
pub mod catalog;
pub mod config;
pub mod cover;
pub mod favorites;
pub mod library;
pub mod lyrics;
pub mod mix;
pub mod model;
pub mod mpris;
pub mod online;
pub mod player;
pub mod radio;
pub mod soulseek;
pub mod terminal;
pub mod transfers;
pub mod ui;
pub mod util;
pub mod visualizer;
#[cfg(any(target_os = "windows", test))]
mod visualizer_file;
#[cfg(target_os = "macos")]
pub mod visualizer_macos;
#[cfg(target_os = "windows")]
pub mod visualizer_wasapi;
#[cfg(not(feature = "soulseek-edition"))]
pub mod yandex;
#[cfg(not(feature = "soulseek-edition"))]
pub mod yandex_token;
