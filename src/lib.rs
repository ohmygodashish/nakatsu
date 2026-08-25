//! nakatsu: a Spotify Connect receiver that renders into a Discord voice channel.
//!
//! Spec: docs/spec-architecture.md
//! Pinned-library verification: docs/spec-verification.md
//!
//! Everything lives here rather than in `main.rs` so that `tests/handoff.rs` can drive the
//! real sink, ring, and consumers directly: an integration test cannot link a binary crate.

pub mod audio;
pub mod commands;
pub mod config;
pub mod discord;
pub mod sink;
pub mod spotify;
pub mod timers;
