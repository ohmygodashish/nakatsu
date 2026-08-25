---
title: nakatsu - Version Verification of Pinned Library APIs
version: 1.1
date_created: 2026-08-25
last_updated: 2026-08-25
owner: Project owner (self-hosted, single operator)
status: resolved
tags: [verification, dependencies, blocking-gate, librespot, songbird, rust]
---

# Introduction

This document is the companion to `spec-architecture.md`. Where that document states
what nakatsu must do, this one records what the pinned libraries actually provide.

Section 3.12 of the architecture specification defines six version verifications, VER-001
through VER-006, each a blocking pre-implementation check whose answer changes the design.
Section 10 item 2 requires all six to be resolved and documented in the repository before
implementation begins. This document discharges that requirement: it states each question, the
answer, the evidence the answer rests on, and the concrete design consequence.

It also records three incidental findings that were not among the six but changed the design
anyway, and a set of reference API signatures extracted from the pinned crate sources so that
later work does not have to re-derive them.

Every answer here was verified against docs.rs and the vendored crate sources of the exact
pinned versions, not against documentation for adjacent releases. Where a signature had to be
taken from a neighbouring version, that substitution is stated explicitly.

## Scope

| Pinned crate | Version |
|---|---|
| `librespot-core`, `librespot-playback`, `librespot-connect`, `librespot-discovery`, `librespot-metadata` | 0.8.0 |
| `songbird` | 0.6.0 |
| `serenity` | 0.12.5 |
| `rubato` | 0.16 |

Verified on 2026-08-25 against docs.rs and the `librespot-org/librespot` v0.8.0 source tree.

## Summary

| ID | Question | Answer | Design consequence |
|---|---|---|---|
| VER-001 | Does librespot 0.8.0 resample to 48 kHz? | No | `rubato` is mandatory in the sink path |
| VER-002 | Does `PlayerEvent::Seeked` exist? | Yes | Seek flush is event-driven, no heuristic |
| VER-003 | songbird 0.6.0 signatures | Mostly unchanged; `Bitrate` broke | `Bitrate::BitsPerSecond` is now `Bitrate::Bits` |
| VER-004 | Is track repeat separate from context repeat? | Yes | `/repeat` becomes three-state |
| VER-005 | Is songbird DAVE opt-in? | No, it is mandatory | No action; it sits below the PCM path |
| VER-006 | Which serenity does songbird 0.6.0 target? | `^0.12.0` | Pin `serenity = "0.12"` |

## VER-001: Does librespot 0.8.0 resample to 48000 Hz internally?

**No.**

Evidence:

- `librespot_playback::config::PlayerConfig` has no `sample_rate` field. Its fields are
  `bitrate`, `gapless`, `passthrough`, `normalisation`, `normalisation_type`,
  `normalisation_method`, `normalisation_pregain_db`, `normalisation_threshold_dbfs`,
  `normalisation_attack_cf`, `normalisation_release_cf`, `normalisation_knee_db`,
  `local_file_directories`, `ditherer`, `position_update_interval`.
- `librespot_playback::config` contains no `SampleRate` enum. Its enums are `AudioFormat`,
  `Bitrate`, `NormalisationMethod`, `NormalisationType`, `VolumeCtrl`.
- `playback/src/` at tag `v0.8.0` contains no `resampler.rs`. Files are `config.rs`,
  `convert.rs`, `dither.rs`, `lib.rs`, `local_file.rs`, `player.rs`, `symphonia_util.rs`,
  plus the `audio_backend`, `decoder`, and `mixer` directories.
- `convert.rs` is sample *format* conversion (f64 to f32/i16/i32) plus dithering. It is not
  sample *rate* conversion.

**Consequence:** `rubato` is required in the sink path. AUD-008 resolves to its second branch.
Pinned to `0.16`, the same major version songbird 0.6.0 depends on, satisfying GUD-005.

## VER-002: Does a `Seeked` variant exist in `PlayerEvent`?

**Yes.** `PlayerEvent::Seeked { play_request_id: u64, track_id: SpotifyUri, position_ms: u32 }`.

**Consequence:** FLS-002 is implemented directly from the event. No position-discontinuity
heuristic is required.

## VER-003: songbird 0.6.0 signatures

```rust
// songbird::input::RawAdapter
pub fn new<A: MediaSource>(audio_source: A, sample_rate: u32, channel_count: u32) -> Self
impl<A: MediaSource + Send + Sync + 'static> From<RawAdapter<A>> for Input

// songbird::driver::Driver
pub fn set_bitrate(&mut self, bitrate: Bitrate)
pub fn play_only_input(&mut self, input: Input) -> TrackHandle
```

`RawAdapter` expects a raw, interleaved, little-endian `f32` PCM byte stream.

### Correction: `Bitrate` is a breaking change

`Bitrate` is **not** unchanged. songbird 0.6.0 re-exports it from `opus2`:

```rust
// songbird/src/driver/mod.rs
pub use opus2::{self as opus, Bitrate};

// opus2::Bitrate
pub enum Bitrate { Bits(i32), Max, Auto }
```

songbird 0.5.0's own `Bitrate::BitsPerSecond(i32)` no longer exists; the spelling is now
`Bitrate::Bits(i32)`. The 0.6.0 changelog does not list this, and the audiopus-to-opus2
migration it does describe reads as an internal change rather than an API break.

This was found by compiling, not by reading. It is the one item on this page that documentary
sources got wrong, which is worth recording: for songbird 0.6.0 specifically, docs.rs has no
build (its builder has neither `cmake` nor libopus), so there is no rendered API reference to
check against and the changelog is not a substitute.

Two adjacent facts, also compile-time findings:

- `serenity::all::GuildChannel::bitrate` is `Option<u32>`, not `u32`. Discord's default for a
  channel that reports none is 64000 bits per second.
- `GuildChannel::user_limit` is likewise `Option<u32>`, where `None` or `0` means unlimited.

**Consequence:** Spec example 9.6 needs `Bitrate::Bits` and an `Option` unwrap; it is otherwise
correct. `VoiceReader` must implement `Read + Seek + Send + Sync + 'static` plus symphonia's
`MediaSource`, imported through songbird's re-export (`songbird::input::core::io::MediaSource`)
so the symphonia version matches.

## VER-004: Is track-level repeat exposed separately from context repeat?

**Yes.**

- `Spirc::repeat(&self, repeat: bool) -> Result<(), Error>` - context repeat.
- `Spirc::repeat_track(&self, repeat: bool) -> Result<(), Error>` - single-track repeat.
- `PlayerEvent::RepeatChanged { context: bool, track: bool }` reports both.

**Consequence:** `/repeat` becomes three-state `off | context | track` rather than the `on | off`
of section 4.1.2. This is a deliberate, documented deviation. `NowPlaying.repeat: bool` becomes
`repeat_context: bool` and `repeat_track: bool`.

## VER-005: Is songbird 0.6.0 DAVE support opt-in?

**Not opt-in.** The 0.6.0 changelog states DAVE has been mandatory for all Discord voice
connections since 2026 and is core to the release, not feature-gated. `davey ^0.1.2` is an
optional dependency activated by the `driver` feature, which nakatsu requires anyway.

**Consequence:** none. DAVE is transport-layer encryption applied below the input path. It does
not affect the raw PCM `Input`.

## VER-006: Which serenity version does songbird 0.6.0 target?

**serenity `^0.12.0`**, with the `voice` and `gateway` features, per songbird 0.6.0's
`Cargo.toml`.

**Consequence:** `serenity = "0.12"`. The spec's 0.12.5 is compatible.

## Incidental findings

These were not part of VER-001 to VER-006 but change the design.

1. **`librespot-metadata` is needed only to name types, never to fetch.**
   `PlayerEvent::TrackChanged { audio_item: Box<AudioItem> }` carries everything `NowPlaying`
   needs: `name`, `duration_ms`, `covers`, and a `UniqueFields` variant supplying artists and
   album for tracks, episodes, and local files. The crate is a direct dependency solely so
   `UniqueFields` can be matched on. No lookup is performed and no Spotify Web API call is
   involved, so validation item 6 holds.

   `CoverImage.url` is already a complete URL, derived by librespot from the session's own
   `image-url` user attribute. The `https://i.scdn.co/image/{cover_id}` construction in
   section 4.5 of the architecture spec is unnecessary.

2. **There is no explicit activation event.** ACT-004 is satisfied by deriving activation from
   `PlayerEvent::SessionConnected` (activated) and `PlayerEvent::SessionDisconnected`
   (deactivated). The latter is also the LIF-001 `TRANSFERRED` trigger.

3. **`track_id` in player events is `SpotifyUri`, not `SpotifyId`.** The `NowPlaying` contract in
   section 4.5 changes type accordingly.

## Full `PlayerEvent` variant list (librespot-playback 0.8.0)

`PlayRequestIdChanged`, `Stopped`, `Loading`, `Preloading`, `Playing`, `Paused`,
`TimeToPreloadNextTrack`, `EndOfTrack`, `Unavailable`, `VolumeChanged`, `PositionCorrection`,
`PositionChanged`, `Seeked`, `TrackChanged`, `SessionConnected`, `SessionDisconnected`,
`SessionClientChanged`, `ShuffleChanged`, `RepeatChanged`, `AutoPlayChanged`,
`FilterExplicitContentChanged`.

## Reference API signatures

```rust
// librespot_connect::Spirc
pub async fn new(config: ConnectConfig, session: Session, credentials: Credentials,
                 player: Arc<Player>, mixer: Arc<dyn Mixer>)
    -> Result<(Spirc, impl Future<Output = ()>), Error>
pub fn activate(&self) -> Result<(), Error>
pub fn play(&self) -> Result<(), Error>
pub fn pause(&self) -> Result<(), Error>
pub fn next(&self) -> Result<(), Error>
pub fn prev(&self) -> Result<(), Error>
pub fn set_volume(&self, volume: u16) -> Result<(), Error>
pub fn shuffle(&self, shuffle: bool) -> Result<(), Error>
pub fn repeat(&self, repeat: bool) -> Result<(), Error>
pub fn repeat_track(&self, repeat: bool) -> Result<(), Error>
pub fn shutdown(&self) -> Result<(), Error>

// librespot_connect::ConnectConfig
name: String                    // default "librespot"
device_type: DeviceType         // default Speaker
is_group: bool                  // default false
initial_volume: u16             // default 50%
disable_volume: bool            // default false
volume_steps: u16               // default 64

// librespot_playback::audio_backend::Sink
fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()>;
fn start(&mut self) -> SinkResult<()> { .. }
fn stop(&mut self) -> SinkResult<()> { .. }

// librespot_playback::player::Player
Player::new(player_config, session, soft_volume, sink_builder_closure) -> Arc<Player>

// librespot_core::cache::Cache
Cache::new(credentials_path, volume_path, audio_path, size_limit) -> Result<Cache, Error>

// librespot_discovery::Discovery
Discovery::builder(device_id, client_id)
    .name(..).device_type(..).is_group(..).port(..).zeroconf_ip(..).zeroconf_backend(..)
    .launch() -> Result<Discovery, Error>     // Discovery: Stream<Item = Credentials>
```

## Findings that emerged only from building and running the code

These are not API questions and could not have been answered by reading documentation. They
are recorded here because the next person to resolve a dependency tree for this project will
hit them again. The first five block the build outright. The last one, added in version 1.1,
is worse: it blocks nothing, compiles clean, and fails silently at run time.

### The dependency graph carries an audio backend by default

`librespot-playback` 0.8.0 enables **`rodio-backend`** as a default feature, and every
librespot crate defaults to **`native-tls`**. Declaring the crates plainly therefore violates
ARC-002 before a line of nakatsu's own code exists. All five need
`default-features = false` plus an explicit `rustls-tls-webpki-roots`.

The consequence for validation item 8 is that grepping the source is not sufficient. The
authoritative check is `cargo tree`, because a linked-in backend leaves no trace in nakatsu's
own source.

### Two rustls majors, one crypto provider

The resolved graph contains rustls 0.22 (through `tokio-tungstenite` and `hyper-proxy2`) and
rustls 0.23 (through `reqwest` and `hyper-rustls`). Only 0.23 has the process-wide
`CryptoProvider` registry that CON-012 refers to; 0.22 selects its backend at compile time.
Both resolve to a single `ring` 0.17 and no `aws-lc-rs` appears, so one call satisfies the
whole tree:

```rust
rustls::crypto::ring::default_provider().install_default()
```

This requires `rustls` 0.23 as a direct dependency with `default-features = false` and the
`ring` feature, so that `rustls::crypto::ring` is nameable and the default `aws-lc-rs` feature
stays off.

### `vergen` 9.1.0 breaks `librespot-core`'s build script

`librespot-core` 0.8.0 declares `vergen-gitcl = "1.0"` with the `build` feature, which pulls
`vergen`. Cargo resolves `vergen` to 9.1.0, which depends on `vergen-lib` 9.x, while
`vergen-gitcl` 1.0.8 still depends on `vergen-lib` 0.1.x. The two `Add` traits do not unify and
`build.rs` fails with `E0277`.

`vergen` must be held at **9.0.6** in a committed `Cargo.lock`. Nothing in `Cargo.toml`
expresses this, so a fresh `cargo generate-lockfile` reintroduces the fault.

### songbird's `driver` feature will not build alone

`songbird/build.rs` emits `compile_error!` unless exactly one of `tungstenite` / `tws` and
exactly one of `rustls` / `native` accompanies `driver`. With serenity the pairing is
`tungstenite` and `rustls`.

### songbird cannot decode its own `RawAdapter` output without symphonia's `pcm` feature

Recorded here in version 1.1, after it was found by running the built binary rather than by
reading an API.

`songbird::input::RawAdapter` wraps the raw PCM stream in a header declaring
`CODEC_TYPE_PCM_F32LE`. That decoder ships in symphonia's **`pcm` feature, which is a default
feature** — and nothing in this dependency graph enables it. songbird declares symphonia with
`default-features = false`, and the only other consumer, `librespot-playback`, asks for
`flac`, `mp3`, `ogg` and `vorbis`. Feature unification therefore produces a symphonia with no
PCM decoder in it.

Nothing about this is visible at compile time, and it raises no error at run time either. The
probe identifies the format, the decoder lookup fails, songbird drops the track,
`VoiceReader::drop` hands the drain role back to the Null Pacer, and nakatsu sits in the voice
channel emitting nothing.

The fix is a direct dependency that is never imported:

```toml
symphonia = { version = "0.5", default-features = false, features = ["pcm"] }
```

Covered by the `songbird_can_decode_the_voice_reader_stream` regression test, which calls
`make_playable` against `codecs::get_codec_registry()` and `codecs::get_probe()`. The
architecture spec is amended in version 1.3, CON-016.

### libopus is required on every platform, not just Windows

`opus2` locates libopus via `pkgconf` and falls back to a cmake source build. CON-005 and
PLT-002 describe this as a Windows condition, but a Linux host without `libopus-dev` takes the
same fallback and fails identically when cmake is also absent. The architecture spec is
amended accordingly in version 1.1.
