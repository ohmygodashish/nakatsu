---
title: nakatsu - Spotify Connect Receiver as a Discord Voice Output Device
version: 1.3
date_created: 2026-08-25
last_updated: 2026-08-25
owner: Project owner (self-hosted, single operator)
tags: [architecture, design, app, audio, discord, spotify, rust]
---

# Introduction

nakatsu is a self-hosted Discord bot, written in Rust, that registers itself as a Spotify Connect device. When the operator selects nakatsu from the device list in any Spotify client, nakatsu receives the audio stream directly from Spotify's servers, decodes it, and transmits it into a Discord voice channel.

nakatsu is not a music-search bot. It does not accept song requests, maintain a queue, or resolve search terms. It behaves as a network speaker: the Spotify client selects the content, and nakatsu renders that content into a Discord voice channel. A limited set of Discord slash commands provides transport control that is bidirectionally synchronised with the Spotify client.

This specification is self-contained. It defines the complete set of requirements, constraints, interfaces, and acceptance criteria required to implement nakatsu without reference to prior discussion.

This document has been amended three times since version 1.0: version 1.1 after the pinned libraries were inspected and the first code compiled against them, version 1.2 after milestones 2 through 4 were implemented and run against their own test suite, and version 1.3 after the faults that only a running binary exposes. Amended clauses are marked **[A-1.1]**, **[A-1.2]**, or **[A-1.3]** in place, and every one is listed with its reason in Section 12. The companion document `spec-verification.md` carries the evidence behind the Section 3.12 resolutions.

## 1. Purpose & Scope

### 1.1 Purpose

Define the requirements, constraints, and interfaces for a single-guild Discord bot that acts as a Spotify Connect audio sink and a Discord voice audio source.

### 1.2 In Scope

- Registration as a Spotify Connect device visible in the operator's Spotify device list.
- Reception and decoding of Spotify audio via the embedded librespot library.
- Transmission of decoded audio into one Discord voice channel.
- Discord slash commands for voice binding, transport control, status reporting, and credential management.
- Local, cross-platform, self-hosted operation on Windows, macOS, and Linux.

### 1.3 Out of Scope

- Spotify Web API integration of any kind. No search, no queue manipulation, no playlist browsing, no OAuth authorization code flow.
- Multi-guild concurrent playback.
- Voice reception from Discord, transcription, or recording.
- Audio sources other than Spotify (local files, internet radio, AirPlay).
- Public distribution, bot verification, or listing in bot directories.
- Any accommodation for Spotify Free accounts.

### 1.4 Intended Audience

Software engineers or code-generation systems implementing nakatsu in Rust.

### 1.5 Assumptions

- The operator holds an active Spotify Premium subscription.
- The host machine and the controlling Spotify client are on the same local network at the time of first pairing.
- The bot is used privately by the operator and a small number of known participants.
- The operator accepts the legal position described in Section 3.9.

## 2. Definitions

| Term | Definition |
|---|---|
| **Activation** | The state in which nakatsu is the currently selected output device in Spotify's Connect system. Most Spirc control methods are no-operations when nakatsu is not activated. |
| **AC** | Acceptance Criterion. |
| **Buffer depth** | The quantity of decoded audio held in the ring buffer, expressed in milliseconds of playback time. |
| **Consumer** | The component draining frames from the ring buffer. Exactly one exists at all times: either the Null Pacer or the Voice Reader. |
| **DAVE** | Discord Audio and Video Encryption. Discord's end-to-end encryption protocol for voice channels. |
| **Drain role** | Exclusive responsibility for removing frames from the ring buffer. Transferred between the Null Pacer and the Voice Reader. |
| **Epoch** | A monotonically increasing counter used to signal that buffered audio is stale and must be discarded. |
| **Frame** | 20 milliseconds of audio. At 48 kHz stereo this is 960 samples per channel, 1920 interleaved `f32` values, 7680 bytes. |
| **Guild** | A Discord server. |
| **librespot** | An open-source, reverse-engineered client library implementing the Spotify Connect protocol. |
| **mDNS** | Multicast DNS. The local network discovery protocol used by Spotify Connect zeroconf pairing. |
| **MSRV** | Minimum Supported Rust Version. |
| **Null Pacer** | A task that drains and discards frames at real-time rate when no voice connection exists, preserving the clocking invariant. |
| **PCM** | Pulse-Code Modulation. Uncompressed audio sample data. |
| **Ring buffer** | The bounded shared buffer between the librespot player thread and the consumer. |
| **Sink** | An implementation of librespot's `audio_backend::Sink` trait. The destination for decoded PCM. |
| **Spirc** | Spotify Inter-Process Remote Control. The librespot component implementing Connect device state and control. |
| **SoftMixer** | librespot's software volume attenuation component. |
| **Steal** | Activation policy in which a command calls `activate()` to acquire active-device status before executing. |
| **Voice Reader** | The `std::io::Read` implementation supplying PCM to songbird when a voice connection exists. |
| **Zeroconf** | Spotify Connect's local network device discovery mechanism, advertised over mDNS. |

## 3. Requirements, Constraints & Guidelines

### 3.1 Core Architecture

- **ARC-001**: librespot MUST be embedded as a library dependency. nakatsu MUST NOT spawn librespot as a child process, and MUST NOT communicate with it over pipes, files, or sockets.
- **ARC-002**: Audio MUST flow through a custom implementation of `librespot_playback::audio_backend::Sink`. No operating-system audio backend (ALSA, PulseAudio, WASAPI, CoreAudio, rodio) may be initialised. **[A-1.1]** `librespot-playback` 0.8.0 enables `rodio-backend` as a *default* feature, so every librespot dependency MUST be declared with `default-features = false`. Omitting this violates this clause silently, at dependency-resolution time rather than in source. Verify with `cargo tree`, per Section 10 item 8.
- **ARC-003**: The system MUST maintain exactly three concurrent execution contexts: a Tokio runtime hosting serenity and songbird, a synchronous librespot player thread, and the Spirc event loop running on the Tokio runtime. **[A-1.3]** "Three contexts" is a statement about *kinds*, not about task count, and the implementation reads as two: one multi-threaded Tokio runtime and one synchronous player thread owned by librespot. Seven long-lived futures share the runtime — the serenity client, the Spirc task, the player-event pump, the Null Pacer, the idle-timer loop, the session supervisor, and songbird's driver — and the clause's real requirement is what still holds: the player thread is the only non-Tokio context, it communicates with the runtime through the ring buffer alone (ARC-004), and no audio work happens on the runtime's threads.
- **ARC-004**: The ring buffer MUST be the only shared mutable state between the librespot player thread and the consumer. All other cross-context communication MUST use message passing.
- **ARC-005**: The sink implementation MUST use `std::sync` synchronisation primitives. It MUST NOT use Tokio synchronisation primitives and MUST NOT be `async`.

### 3.2 Audio Pipeline

- **AUD-001**: The ring buffer MUST be bounded. Its bounded nature is the sole real-time clocking mechanism for the entire pipeline.
- **AUD-002**: Default buffer depth MUST be 300 milliseconds. This value MUST be configurable at runtime via configuration file without recompilation.
- **AUD-003**: When the ring buffer is full, `Sink::write` MUST block, thereby throttling librespot to real-time decode rate.
- **AUD-004**: `Sink::write` MUST NOT block indefinitely. It MUST block with a timeout or honour a cancellation token, to permit clean process shutdown. **[A-1.3]** Both, as implemented, and the cancellation flag is an `Arc<AtomicBool>` rather than a `tokio_util::sync::CancellationToken`: ARC-005 forbids Tokio primitives in the sink, and a `CancellationToken` is one. The wait is a 100 ms `Condvar::wait_timeout` loop that re-checks the flag on each wake, so the worst-case shutdown latency from this path is 100 ms. `tokio-util` was consequently never used and has been removed from the dependencies.
- **AUD-005**: The audio format at the ring buffer MUST be interleaved stereo `f32` at 48000 Hz.
- **AUD-006**: The PCM handed to songbird MUST be `f32`, to align with `RawAdapter`'s input format and eliminate a conversion stage. **[A-1.1]** The original wording, "`AudioFormat::F32` MUST be requested from librespot", does not correspond to the 0.8.0 API: `AudioFormat` reaches librespot only through `audio_backend::find`, which constructs the stock operating-system sinks that ARC-002 forbids. `Player::new` takes a sink-building closure and never sees the format. A custom sink therefore *owns* the format choice rather than requesting it, and MUST convert the incoming `AudioPacket::Samples(Vec<f64>)` to `f32` via `Converter::f64_to_f32`.
- **AUD-007**: Sample rate conversion from 44100 Hz to 48000 Hz MUST occur on the librespot side of the ring buffer, so that the buffer holds only 48000 Hz data.
- **AUD-008**: **[A-1.1] Resolved by VER-001: `rubato` is mandatory.** librespot 0.8.0 provides no resampling of any kind, hardcodes `SAMPLE_RATE = 44100`, and its decoder rejects any other input rate outright. `rubato` MUST therefore be inserted into the sink path unconditionally. The conditional phrasing of version 1.0 no longer has a live branch. **[A-1.2]** `FftFixedIn` is overlap-add, so the first chunk after construction *or after a reset* returns zero output frames while the overlap buffer fills. Audio therefore begins reaching the ring only after roughly two chunks. A sub-chunk write producing no output is correct behaviour and MUST NOT be treated as a stall.
- **AUD-009**: Exactly one consumer MUST hold the drain role at all times. Zero consumers is a defect. Two consumers is a defect.
- **AUD-010**: Audio gain MUST be applied exclusively by librespot's SoftMixer. Songbird track volume MUST remain fixed at `1.0`. Gain MUST NOT be applied at two points in the pipeline.
- **AUD-011**: `mixer.get_soft_volume()` MUST be supplied to `Player::new`, and the same mixer instance MUST be supplied to `Spirc::new`.

### 3.3 Consumer Behaviour

- **CSM-001**: The Voice Reader's `Read::read` implementation MUST NEVER return `Ok(0)`. Songbird interprets a zero-length read as end-of-stream and would terminate the track.
- **CSM-002**: When the ring buffer contains fewer samples than requested, the Voice Reader MUST zero-pad the remainder of the output buffer and return the full requested length.
- **CSM-003**: The Discord track MUST be a single permanent stream for the lifetime of the voice connection. It MUST NOT be created or destroyed per Spotify track. **[A-1.3]** Held: `play_only_input` is called once per `attach`, and nothing in the player-event path touches the track. The `TrackEvent::Error` handler shown in Section 9.6 went unimplemented until v0.1.1, which is a large part of why the CON-016 fault was invisible — songbird killed the track and nobody was listening. It is now registered on the returned `TrackHandle` and logs the `PlayMode::Errored` payload at error level, so a decoder or driver fault names itself in the log instead of presenting only as silence. Recovery is unchanged and still automatic on the audio side: `VoiceReader::drop` returns the drain role to the Null Pacer, `/status` reports the split state (Section 4.1.3), and `/speaker on` rebuilds the track.
- **CSM-004**: The Voice Reader MUST restore the drain role to the Null Pacer in its `Drop` implementation, not in the `/speaker off` command handler. This guarantees restoration on every termination path including timeout, forced disconnect, gateway reconnection, track error, and panic unwind.
- **CSM-005**: The Null Pacer MUST NOT terminate. It MUST park on a change notification while the Voice Reader holds the drain role, and resume autonomously when the role is released.
- **CSM-006**: The Null Pacer MUST NOT busy-poll. It MUST await a change notification while parked.
- **CSM-007**: The Null Pacer's interval timer MUST use `MissedTickBehavior::Delay` to prevent burst catch-up after scheduler delay.

### 3.4 Buffer Flush Semantics

- **FLS-001**: The ring buffer MUST be flushed on Spotify track change.
- **FLS-002**: The ring buffer MUST be flushed on seek.
- **FLS-003**: The ring buffer MUST be flushed on voice connection establishment.
- **FLS-004**: The ring buffer MUST NOT be flushed on pause or stop. Flushing on pause discards audio that librespot has already counted as played, producing cumulative position drift across pause and resume cycles.
- **FLS-005**: Flush MUST be signalled by incrementing an atomic epoch counter. The signalling context MUST NOT mutate buffer contents.
- **FLS-006**: The discard operation MUST be performed by the sink on its next `write` invocation, by comparing the shared epoch against a sink-local copy. This eliminates the race between a flush issued on the Spirc event loop and a write in flight on the player thread.
- **FLS-006a**: **[A-1.1]** The discard MUST also clear the resampler's own input accumulator and call `Resampler::reset`. Because AUD-008 resolved to a fixed-chunk resampler, up to one resampler chunk of the previous track is held *outside* the ring buffer. Clearing only the ring would leak roughly 23 ms of stale audio, exceeding the FLS-007 tolerance. **[A-1.2]** The reset has a symmetric cost: it restarts the AUD-008 warm-up, so roughly one chunk of *silence* follows every flush. That is a gap rather than stale audio, it is bounded by one chunk, and it is far smaller than the ring depth it replaces, so FLS-007 is unaffected.
- **FLS-007**: A maximum of one 20 ms frame of stale audio MAY survive a flush. This is an accepted tolerance.

### 3.5 Spotify Connect Session

- **SPT-001**: Initial authentication MUST use zeroconf pairing over mDNS. The operator MUST NOT be required to enter Spotify credentials into nakatsu.
- **SPT-002**: mDNS advertisement MUST use a pure-Rust implementation (librespot's `with-libmdns` feature). The `with-dns-sd` feature MUST NOT be used, as it requires Avahi on Linux and Bonjour on Windows. **[A-1.3]** The advertisement is **not continuous**. `Discovery` is constructed only when no cached credential exists, and it is dropped the moment one arrives, so nakatsu is on mDNS only while it is waiting to be paired. Once paired it is visible through the authenticated Connect session instead, which is what SPT-003 describes. The practical consequence is that re-pairing from a different Spotify account, or from a client that never saw the device, requires `/forget` — which deletes the blob and shuts Spirc down, so the LIF-006 rebuild re-enters credential acquisition with nothing to resume from and the advertisement returns.
- **SPT-003**: Credential caching MUST be enabled by default (`remote_visibility = true`), causing the device to remain visible in the Spotify device list from any network while the host is running.
- **SPT-004**: `remote_visibility = false` MUST disable credential caching only, by passing `None` as the credentials path to `Cache::new`, while leaving volume and audio caching operative.
- **SPT-005**: The Spirc session MUST NOT be shut down when the voice connection is released. The Connect device MUST remain advertised and visible in the Spotify device list at all times while the process runs.
- **SPT-006**: Loss of activation (playback transferred to another device) MUST NOT be treated as an error condition.
- **SPT-007**: nakatsu MUST NOT auto-pause Spotify playback when selected as output device with no voice connection established.

### 3.6 Activation Policy

- **ACT-001**: Every transport command MUST determine activation state before execution.
- **ACT-002**: `/play` MUST use the **refuse** policy. When not activated, it MUST NOT call `activate()`, and MUST reply with an explanation naming the cause.
- **ACT-003**: `/pause`, `/next`, `/prev`, `/volume`, `/shuffle`, and `/repeat` MUST use the **steal** policy. When not activated, they MUST call `Spirc::activate()` and then execute the requested command.
- **ACT-004**: Activation state MUST be tracked continuously from the Spirc player event stream and MUST be reported by `/status`.
- **ACT-005**: A command MUST NOT fail silently. If a Spirc method is a no-operation due to inactivity and policy prevents stealing, the user MUST receive an explanatory reply.

### 3.7 Idle and Lifecycle

- **LIF-001**: Three independent idle timers MUST be maintained. Any timer expiring MUST trigger release of the voice connection.

| Timer | Condition | Duration |
|---|---|---|
| `EMPTY_CHANNEL` | No non-bot member present in the bound voice channel | 60 seconds |
| `PAUSED` | Playback paused or stopped | 300 seconds |
| `TRANSFERRED` | Playback moved to a different Connect device | 10 seconds |

- **LIF-002**: All timers MUST be cancelled on resumption of playback or on a non-bot member joining the bound channel.
- **LIF-003**: The state "voice bound but never activated" MUST be treated as identical to `Stopped`. The `PAUSED` timer MUST be armed at the moment the voice connection is established, **[A-1.2]** *unless playback is already in progress at that moment*. Binding mid-track produces no fresh `Playing` event, so the literal version 1.1 wording would arm `PAUSED` against audio that is audibly playing and disconnect 300 seconds later. The timer state machine therefore tracks `playing` and skips the arm in that one case. AC-028 is unaffected: it presumes Spotify has never selected nakatsu, so `playing` is false and the timer arms as specified.
- **LIF-004**: The `EMPTY_CHANNEL` timer MUST be armed at voice connection establishment if and only if no non-bot member is present.
- **LIF-005**: Voice release triggered by timer expiry MUST follow the identical code path as `/speaker off`. **[A-1.2]** Satisfied literally: that path is a single function taking the songbird manager rather than a serenity `Context`, so the timer task calls it directly. Release *detection* is separate and MUST NOT depend on any event a caller has to remember to emit; it is derived from the drain-role watch channel, which also covers a forced Discord disconnect (AC-015) with no extra code.
- **LIF-006**: A supervisor MUST detect Spotify session death and rebuild the Spirc session. Host sleep, hibernation, and network interruption terminate the session, and it does not self-recover.
- **LIF-007**: The supervisor MUST restore the voice connection after session rebuild if a voice connection was active prior to session loss. **[A-1.2]** "Was active" is decided by whether songbird still holds the call: `/speaker off` and every timer expiry remove it, so a deliberate release can never trigger a restore. This has a known limit. Once songbird abandons a call entirely it forgets the channel, and nakatsu does not shadow it, so that case requires a fresh `/speaker on`. Whether it occurs in practice is unknown until AC-034 is exercised on real hardware.
- **LIF-008**: Shutdown order MUST be: Spirc shutdown, then buffer drain, then consumer termination. Terminating the consumer before Spirc causes a deadlock on a full ring buffer. **[A-1.3]** The implemented sequence is four steps and neither drains nor terminates anything explicitly:

  1. Set the AUD-004 cancellation flag. This precedes the Spirc shutdown so that the LIF-006 supervisor cannot race in with a rebuild, and it is what lets a writer already blocked on a full ring abandon its write instead of waiting out the buffer.
  2. `Spirc::shutdown`, then `Ring::wake_writer` so a parked writer observes the flag immediately rather than after its 100 ms timeout.
  3. Await the supervisor, bounded at 2 s.
  4. `ShardManager::shutdown_all`, bounded at 2 s, which drops the call and with it the `VoiceReader`.

  There is no drain step: the buffer is discarded with the process, and nothing downstream is waiting for it. There is no consumer-termination step either — the Null Pacer and the timer loop are Tokio tasks that die with the runtime, and the Voice Reader dies with the call. The two 2 s bounds are what keep AC-035's 5 s budget reachable when either await hangs. The clause's invariant, that the writer is released before anything stops draining, is satisfied by step 1.

### 3.8 Constraints

- **CON-001**: Spotify Premium is mandatory. Connect playback via librespot does not function on Spotify Free accounts.
- **CON-002**: Exactly one Spirc session, one Connect device, and one voice channel are supported. `/speaker on` issued from a second guild MUST be rejected with an explicit message. Silent audio hijacking is a defect.
- **CON-003**: Discord permits one voice connection per guild. This is a platform constraint, not an implementation choice.
- **CON-004**: MSRV is Rust 1.85, imposed by librespot 0.8.0.
- **CON-005**: **[A-1.1]** `cmake` and a C toolchain are required on **any** platform where libopus is not already installed, not only on Windows. `opus2` uses `pkgconf` to locate an existing libopus and falls back to a cmake source build when it finds none. On Windows that fallback is unconditional, since no system libopus exists. On Linux and macOS the fallback is equally unconditional on a host without `libopus-dev` (or the Homebrew `opus` formula) present, which the version 1.0 wording implied was not the case. Either satisfy the dependency (`libopus-dev`) or supply `cmake`; the Linux build fails outright with neither.
- **CON-006**: WSL2 default NAT networking prevents mDNS advertisement reaching other devices on the local network. If WSL2 is used, mirrored networking mode MUST be enabled. Native Windows execution is recommended instead.
- **CON-007**: Docker deployment on Linux requires `--network host` for mDNS advertisement to function.
- **CON-008**: The Spotify client progress indicator will lead audible output by approximately one buffer depth. This is inherent and is not a defect.
- **CON-009**: The `TrackChanged` event fires at track load, not at audible onset. `/nowplaying` will therefore be correct approximately one buffer depth early.
- **CON-010**: Availability is bound to host power state. Sleep, hibernation, and reboot terminate both connections.
- **CON-011**: Sustained upstream bandwidth equal to the configured voice channel bitrate is required for the duration of playback.
- **CON-012**: A single rustls crypto provider MUST be installed process-wide at startup, before any other initialisation. librespot and serenity or songbird independently depend on rustls; divergent or absent providers cause a runtime panic. **[A-1.1]** The resolved tree contains **two rustls majors**: 0.22 (reached through `tokio-tungstenite` and `hyper-proxy2`) and 0.23 (reached through `reqwest` and `hyper-rustls`). Only 0.23 has a process-wide provider registry; 0.22 selects its backend at compile time. Both resolve to a single `ring` 0.17, so `rustls::crypto::ring::default_provider().install_default()` satisfies the whole tree and keeps `aws-lc-rs` out of it. The nakatsu crate MUST depend on `rustls` 0.23 with `default-features = false` and the `ring` feature so that `rustls::crypto::ring` is nameable; the default `aws-lc-rs` feature MUST NOT be enabled.
- **CON-013**: **[A-1.1]** librespot 0.8.0 defaults to `native-tls`. To satisfy CON-012 with one TLS stack rather than two, every librespot crate MUST select a rustls feature explicitly (`rustls-tls-webpki-roots`). This follows from the `default-features = false` already required by ARC-002.
- **CON-014**: **[A-1.1]** songbird 0.6.0's `driver` feature fails to build unless exactly one of `tungstenite` or `tws` is also selected, and exactly one of `rustls` or `native`. With serenity the correct selection is `tungstenite` and `rustls`. This is enforced by `compile_error!` in songbird's build script, so it surfaces as a build failure rather than a runtime fault.
- **CON-015**: **[A-1.1]** `Cargo.lock` MUST be committed and MUST pin `vergen` to 9.0.6. `vergen` 9.1.0 depends on `vergen-lib` 9.x while `librespot-core` 0.8.0's build script reaches `vergen` through `vergen-gitcl` 1.0.8, which still depends on `vergen-lib` 0.1.x. The two do not unify and `librespot-core`'s `build.rs` fails to compile. A fresh `cargo generate-lockfile` reintroduces the fault.
- **CON-016**: **[A-1.3]** The nakatsu crate MUST depend on `symphonia` 0.5 with `default-features = false` and the `pcm` feature, purely so that cargo's feature unification hands songbird a symphonia that contains the PCM decoder. songbird's `RawAdapter` — the only adapter between the Voice Reader and the voice gateway — declares `CODEC_TYPE_PCM_F32LE`, but songbird takes symphonia with `default-features = false`, and `librespot-playback` asks only for flac, mp3, ogg and vorbis. `pcm` is a symphonia *default* feature, so nothing in the graph turns it on. The result compiles and connects: songbird's probe finds the format, the decoder lookup fails, the track is dropped, `VoiceReader::drop` returns the drain role to the Null Pacer, and nakatsu sits silent in the voice channel. The dependency is never imported in nakatsu's own source and MUST NOT be removed as unused.

### 3.9 Legal and Security

- **SEC-001**: The cached credential blob is a long-lived Spotify credential. Its containing directory MUST have permissions set to `0700` on Unix-like systems, and equivalent owner-only access control on Windows.
- **SEC-002**: The Discord bot token MUST be the only secret present in the configuration file. No Spotify client ID, client secret, or redirect URI is required or permitted.
- **SEC-003**: The configuration file MUST NOT be committed to version control. A `.gitignore` entry MUST be provided.
- **SEC-004**: nakatsu uses a reverse-engineered Spotify client and rebroadcasts audio to listeners other than the account holder. This contravenes the Spotify Terms of Service. nakatsu MUST NOT be publicly listed, verified, or distributed as a hosted service.
- **SEC-005**: Spotify account suspension is a possible consequence of operation. This risk MUST be documented in the project README.

### 3.10 Guidelines

- **GUD-001**: Slash commands SHOULD be registered guild-scoped rather than globally, so that changes propagate immediately rather than over approximately one hour. **[A-1.3]** Followed, and the global set is additionally cleared to an empty vector on every `ready`, so a command left behind by an earlier build cannot linger for an hour in guilds nakatsu no longer serves.
- **GUD-002**: Voice channel bitrate SHOULD be read from the target channel and applied via `Driver::set_bitrate` at connection time, rather than leaving songbird at its default.
- **GUD-003**: Buffer depth SHOULD be tuned downward from 300 ms if the host is otherwise idle, and upward if audio artefacts are observed under host load.
- **GUD-004**: The split librespot crates (`librespot-core`, `librespot-playback`, `librespot-connect`, `librespot-metadata`) SHOULD be used in preference to the `librespot` umbrella crate.
- **GUD-005**: `rubato` SHOULD be pinned to the same major version songbird depends upon, to avoid two copies in the dependency tree.

### 3.11 Patterns

- **PAT-001**: **Drain role handoff.** A `tokio::sync::watch::Sender<bool>` owned by the Voice Reader and observed by the Null Pacer determines which consumer holds the drain role.
- **PAT-002**: **Drop-based restoration.** Drain role restoration occurs in `Drop`, not in the command handler, so that all termination paths converge.
- **PAT-003**: **Ordered handoff.** The drain flag MUST be set to `true` before the Voice Reader is constructed. The reverse order permits a stuck-`true` flag with no live reader, which stalls the pipeline.
- **PAT-004**: **Consumer-side epoch discard.** Flush is signalled by an atomic increment and executed by the writing thread.
- **PAT-005**: **Continuous tracking, on-demand display.** Player events continuously update a shared `NowPlaying` structure. `/nowplaying` reads the structure. Nothing is posted automatically.

### 3.12 Version Verification

The following were blocking pre-implementation checks against the pinned crate versions.

**[A-1.1] All six are RESOLVED.** The evidence, the reference API signatures, and three incidental findings are recorded in `spec-verification.md`, which discharges Section 10 item 2. Outcomes:

| ID | Question | Outcome |
|---|---|---|
| **VER-001** | Whether librespot 0.8.0 supports internal resampling to 48000 Hz. Determines whether `rubato` is required (AUD-008). | **No.** No `sample_rate` config, no `SampleRate` enum, no resampler source file; `SAMPLE_RATE` is hardcoded to 44100 and other rates are rejected by the decoder. `rubato` is mandatory. |
| **VER-002** | Whether a `Seeked` variant exists in librespot 0.8.0's `PlayerEvent` enumeration. If absent, seek MUST be detected by position discontinuity (FLS-002). | **Present.** `Seeked { play_request_id, track_id, position_ms }`. No heuristic needed. |
| **VER-003** | The exact signatures of songbird 0.6.0's `play_only_input`, `RawAdapter::new`, and `Driver::set_bitrate`. These have changed across releases. | **Confirmed, with one break.** `play_only_input` and `RawAdapter::new` are unchanged from 0.5.0. `Bitrate` is now re-exported from `opus2`, so `Bitrate::BitsPerSecond(i32)` has become **`Bitrate::Bits(i32)`**. songbird's changelog does not list this. |
| **VER-004** | Whether librespot 0.8.0 exposes track-level repeat separately from context repeat. If it does not, `/repeat` covers context repeat only and MUST be documented as such. | **Exposed separately.** `Spirc::repeat(bool)` and `Spirc::repeat_track(bool)`, with `PlayerEvent::RepeatChanged { context, track }`. `/repeat` gains a third state; see 4.1.2. |
| **VER-005** | Whether songbird 0.6.0's DAVE support (via the `davey` dependency) is opt-in or negotiated by default, and whether it affects the raw PCM input path. | **Mandatory, not opt-in.** DAVE has been required for all Discord voice connections since 2026. It is transport-layer encryption below the input path and does not affect raw PCM. No action. |
| **VER-006** | Which serenity version songbird 0.6.0's feature flags target. | **`^0.12.0`**, with the `voice` and `gateway` features. 0.12.5 is compatible. |

## 4. Interfaces & Data Contracts

### 4.1 Slash Command Interface

All commands are guild-scoped. All replies to failed preconditions are ephemeral.

#### 4.1.1 Voice Binding

| Command | Parameters | Behaviour |
|---|---|---|
| `/speaker on` | none | Binds audio output to the invoking user's current voice channel |
| `/speaker off` | none | Releases the voice connection. Spirc session is unaffected |

#### 4.1.2 Transport

| Command | Parameters | Spirc mapping | Inactive policy |
|---|---|---|---|
| `/play` | none | `Spirc::play` | Refuse |
| `/pause` | none | `Spirc::pause` | Steal |
| `/next` | none | `Spirc::next` | Steal |
| `/prev` | none | `Spirc::prev` | Steal |
| `/volume` | `level: integer 0-100` | `Spirc::set_volume` | Steal |
| `/shuffle` | `state: on \| off` | `Spirc::shuffle(bool)` | Steal |
| `/repeat` | `state: off \| context \| track` | `Spirc::repeat(bool)`, `Spirc::repeat_track(bool)` | Steal |

**[A-1.1]** Two corrections to this table. First, shuffle and repeat are plain `Spirc` methods in librespot 0.8.0; there is no `SpircCommand::Shuffle` or `SpircCommand::Repeat` to send. Second, `/repeat` takes three states rather than two, because VER-004 resolved in favour of track repeat being separately available:

| `/repeat` state | Calls |
|---|---|
| `off` | `repeat(false)` then `repeat_track(false)` |
| `context` | `repeat(true)` |
| `track` | `repeat_track(true)` |

The version 1.0 fallback wording, "if it does not, `/repeat` covers context repeat only and MUST be documented as such", is void.

#### 4.1.3 Information

| Command | Parameters | Content |
|---|---|---|
| `/nowplaying` | none | Track title, artist, album, duration, cover art thumbnail, shuffle state, repeat state |
| `/status` | none | Voice connection state, bound channel, drain role state, activation state, buffer occupancy, armed timer and remaining duration, remote visibility setting |

**[A-1.3]** Voice connection state and drain role state are two independent facts and `/status` MUST report them as such. songbird holding a call and the Voice Reader holding the drain role (PAT-001) fail separately, and only both together mean audio is reaching Discord. The four combinations map to four distinct replies:

| Call | Drain role | Reply |
|---|---|---|
| held | held | bound to the named channel |
| held | lost | in the named channel, but nothing is audible |
| none | held | drain role held with no call; `/speaker on` must be re-run |
| none | none | not bound |

Collapsing the middle two into "not bound" is a defect: it reports a silent-but-connected bot identically to an idle one, which is precisely the state an operator needs `/status` to distinguish.

**[A-1.3]** The reply also carries two facts AC-032 does not require: whether Spotify is playing or paused, and the configured `buffer_depth_ms` alongside the live occupancy, so that an occupancy figure can be read as a fraction of capacity rather than as a bare number.

#### 4.1.4 Maintenance

| Command | Parameters | Behaviour |
|---|---|---|
| `/forget` | none | Deletes the cached credential blob, rebuilds the Spotify session, reverts to local-network-only visibility until re-paired via zeroconf |

**[A-1.3]** Only the credential blob is deleted: `credentials.json`, not the volume or audio caches, which hold no secret and whose loss would only cost a re-download. The rebuild is not performed by the command — it calls `Spirc::shutdown` and lets the LIF-006 supervisor rebuild, which is the same path a dead session takes, so there is one rebuild path rather than two. The reply is therefore true a moment before the state it describes exists: the new session is up after the supervisor's first backoff, roughly a second later, and with no cached blob to resume from it falls through to zeroconf.

### 4.2 Volume Mapping

```
spirc_volume = (level * u16::MAX) / 100
```

Where `level` is the integer 0 to 100 supplied to `/volume`. The result is passed to `Spirc::set_volume(u16)`.

**[A-1.1]** This is integer division and it **truncates**. `/volume 45` therefore yields `2949075 / 100 = 29490`, not the `29491` asserted by the comment in Section 9.5, which is the rounded value. Version 1.0 contradicted itself between these two sections. The formula above is normative and the Section 9.5 comment has been corrected. The discrepancy is one part in 65535 of full scale and is inaudible; the point of fixing it is that the two statements must agree, so a test can assert one of them. The `u32` intermediate is required: `level * u16::MAX` overflows `u16` for any `level` above 1.

### 4.3 Ring Buffer Contract

```rust
/// Shared between the librespot player thread (writer) and
/// exactly one consumer (Null Pacer or Voice Reader).
pub struct Ring {
    /// Incremented by the Spirc event loop to signal a flush.
    /// Never read or written by the consumer.
    epoch: AtomicU64,

    /// Interleaved stereo f32 at 48000 Hz.
    /// Capacity = (buffer_depth_ms / 1000) * 48000 * 2 samples.
    /// At the 300 ms default: 28800 f32 values, 115200 bytes.
    inner: Mutex<VecDeque<f32>>,

    /// Signalled when space becomes available. Awaited by a blocked writer.
    space_available: Condvar,
}
```

**Writer contract (`Sink::write`, librespot player thread):**

1. Load `epoch` with `Ordering::Acquire`. If it differs from the sink-local copy, lock and clear the buffer, then update the local copy. **[A-1.1]** On this branch, also clear the resampler's input accumulator and call `Resampler::reset` (FLS-006a).
2. Resample 44100 Hz to 48000 Hz. **[A-1.1]** Unconditional; VER-001 resolved that librespot does not.
3. Append samples. If capacity is exhausted, wait on `space_available` with a timeout, honouring the cancellation token.

**[A-1.1]** Steps 1 and 2 have to be separable, because the epoch comparison in step 1 also gates the resampler reset. Folding the comparison inside the buffer-append call leaves the sink unable to observe that a flush occurred. In the implementation this is two methods, `Ring::begin_write` (compare, clear, report) and `Ring::write_blocking` (append), not one.

**[A-1.1]** librespot delivers packets of variable length while a fixed-chunk resampler consumes a constant number of input frames per call. The sink MUST therefore hold a deinterleaved accumulator across `write` invocations, drain it in whole resampler chunks, and retain the tail. rubato operates on deinterleaved `Vec<Vec<f32>>`, so the sink also owns the deinterleave and re-interleave.

**Consumer contract:**

1. Remove up to one frame (1920 `f32` values).
2. Zero-pad any shortfall.
3. Never signal end-of-stream.
4. Notify `space_available`.

**[A-1.3]** Step 1 is per-consumer, and only the Null Pacer is frame-shaped: it removes exactly one frame per 20 ms tick through `Ring::drain_into`. The Voice Reader serves whatever length songbird asks for, through the byte-oriented `Ring::read_into`, which emits interleaved `f32` little-endian and returns bytes rather than samples. songbird asks in whole frames in practice, but nothing in the contract depends on that: a partial trailing `f32` is simply left for the caller to zero-pad under step 2. Steps 2 through 4 are unchanged, and `Ring::wake_writer` exists as a fifth entry point that notifies without draining, used at shutdown and by `VoiceReader::drop`.

**Flush signalling contract (Spirc event loop):**

```rust
ring.epoch.fetch_add(1, Ordering::Release);
```

No other buffer interaction is permitted from this context.

### 4.4 Drain Role Contract

```rust
pub struct AudioHub {
    ring:     Arc<Ring>,
    /// true  = Voice Reader holds the drain role
    /// false = Null Pacer holds the drain role
    voice_tx: watch::Sender<bool>,
}
```

Transitions:

| From | To | Trigger | Mechanism |
|---|---|---|---|
| Pacer | Reader | `/speaker on` succeeds | `voice_tx.send(true)` before Reader construction |
| Reader | Pacer | Any Reader termination | `VoiceReader::drop` sends `false` |

**[A-1.3]** The flag is not a proxy for the voice connection. A Reader termination that songbird did not cause — a dropped track, a decoder failure — returns the drain role while the call stays up, so any observer of this flag (Section 4.1.3) MUST query songbird separately rather than infer one state from the other.

### 4.5 NowPlaying Contract

```rust
pub struct NowPlaying {
    // [A-1.1] SpotifyUri, not SpotifyId: player events carry the former.
    track_id:        Option<SpotifyUri>,
    title:           Option<String>,
    artists:         Vec<String>,
    album:           Option<String>,
    // [A-1.1] A complete URL, not an identifier. See below.
    cover_url:       Option<String>,
    duration_ms:     Option<u32>,
    /// Position as reported at the moment of the last event.
    last_position_ms: u32,
    /// Instant at which last_position_ms was reported.
    /// [A-1.1] Option, so the struct has a Default before the first event arrives.
    position_at:     Option<Instant>,
    playing:         bool,
    activated:       bool,
    shuffle:         bool,
    // [A-1.1] Split, per VER-004.
    repeat_context:  bool,
    repeat_track:    bool,
}
```

**[A-1.1]** Every field is populated from `PlayerEvent`, with no separate metadata fetch: `TrackChanged` carries a `Box<AudioItem>` holding name, duration, covers, and a `UniqueFields` variant supplying artists and album for tracks, episodes, and local files alike. This makes the Section 7.2 claim about `librespot-metadata` even stronger than stated; the crate is needed only to *name* the `AudioItem` types, never to perform a lookup.

**[A-1.1]** `activated` has no dedicated event behind it. librespot 0.8.0 emits no activation or deactivation event, so ACT-004 is satisfied by deriving the flag from `PlayerEvent::SessionConnected` and `PlayerEvent::SessionDisconnected`. The latter is also the LIF-001 `TRANSFERRED` trigger, so one event drives both.

Live position derivation:

```
if playing:  last_position_ms + position_at.elapsed().as_millis()
if paused:   last_position_ms
```

Cover art URL:

**[A-1.1]** No construction is required. `AudioItem.covers` is a `Vec<CoverImage>` and `CoverImage.url` is already a complete URL, so the `https://i.scdn.co/image/{cover_id}` template of version 1.0 is unnecessary and is not used. librespot derives the base from the session's own `image-url` user attribute, which is more robust than hardcoding the CDN host. The URL is publicly accessible and is used directly as a Discord embed thumbnail. No image upload occurs.

### 4.6 Configuration Schema

```toml
[discord]
token          = "..."      # required, secret
guild_id       = 000000000  # required, u64

[spotify]
device_name    = "nakatsu" # advertised in Spotify device list
device_type    = "speaker"
initial_volume = 100        # 0-100
remote_visibility = true    # false disables credential caching
cache_dir      = "./cache"  # permissions 0700

[audio]
buffer_depth_ms = 300       # AUD-002

[timers]
empty_channel_secs = 60
paused_secs        = 300
transferred_secs   = 10

[text]
notify_channel_id = 000000000  # optional, u64; receives the "selected but not bound" notice
```

**[A-1.3]** Only `[discord]` is required. Every other section, and every key within it, has the default shown above, so a configuration file containing nothing but a token and a guild id is valid and yields the documented behaviour. The path is `nakatsu.toml` unless one is given as the first command-line argument.

Four values are validated at load, and a failure aborts startup with the offending value named rather than being tolerated:

| Rule | Reason |
|---|---|
| `discord.token` non-empty | An empty token fails at the gateway with a less obvious error |
| `discord.guild_id != 0` | The unedited example value; CON-002 makes a wrong guild silent rather than loud |
| `spotify.initial_volume <= 100` | The 4.2 mapping is defined only over 0-100 |
| `audio.buffer_depth_ms >= 20` | Below one frame the ring cannot hold a single 20 ms drain and the pipeline stalls. AUD-002's default stands; this is the floor, not a second default |

An unrecognised `spotify.device_type` is not an error: it falls back to `DeviceType::Speaker`, because the field selects an icon and nothing more.

### 4.7 `/speaker on` Preflight Contract

Checks execute in order. The first failure aborts with an ephemeral reply.

| Condition | Outcome |
|---|---|
| Invoker not in a voice channel | Abort. Instruct user to join a voice channel |
| Command issued from a guild other than `guild_id` | Abort. State the single-guild constraint (CON-002) |
| Already bound to the invoker's channel | No-operation. Do not rebuild the track |
| Bound to a different channel in the same guild | Move the connection. Do not drop the Voice Reader |
| Missing `CONNECT` permission | Abort. Name the missing permission |
| Missing `SPEAK` permission | Abort. Name the missing permission |
| Channel at user limit and bot lacks `MOVE_MEMBERS` | Abort. State that the channel is full |
| Target is a Stage channel | Abort, or request to speak. Joining as audience produces silence |
| Bot is server-muted | Proceed, but warn explicitly. This condition is otherwise invisible |
| Target is the guild AFK channel | Proceed, but warn that Discord may relocate members |

**[A-1.3]** The implemented order differs from the table above, which lists the conditions rather than the sequence. It is:

1. Guild mismatch (CON-002). Checked first because it is the only failure that is about the *command* rather than about the channel, and it needs nothing from the cache.
2. Invoker's voice channel, read from `voice_states`. Absent means abort.
3. Already bound to that channel **and** the drain role is held: no-operation.
4. Stage channel: abort. "Request to speak" was not implemented; joining a Stage as audience is silent and indistinguishable from a fault, so the abort is the whole of it.
5. `CONNECT`, then `SPEAK`.
6. User limit, skipped when the bot holds `MOVE_MEMBERS` or the limit is 0.
7. Server mute and AFK channel, which produce warnings appended to the success reply rather than aborts.
8. Move, if a voice connection already exists, otherwise attach.

Two consequences follow from the ordering. The Stage check precedes the permission checks, so a Stage channel is reported as a Stage channel even when permissions are also missing. And step 3's second condition means that `/speaker on`, run while songbird holds a call the Voice Reader has abandoned, re-attaches instead of replying "already bound" — which makes it the operator's recovery path for the state Section 4.1.3 exists to report.

**[A-1.3]** The bind is not silent about what it did. Three outcomes are distinguished in the reply: bound, moved, and already bound. Only the first arms the LIF-003 and LIF-004 timers, because only the first is a new connection.

### 4.8 AppEvent Bus

**[A-1.3]** Not present in earlier versions, which described the timer state machine without naming what feeds it. One `tokio::sync::broadcast` channel of capacity 64 carries every state change the idle timers and the AC-007 notice react to. It is the ARC-004 message-passing path between the Spotify side, the Discord side, and the timer task.

```rust
pub enum AppEvent {
    Playing, Paused, Stopped,   // from PlayerEvent
    Activated, Deactivated,     // from SessionConnected / SessionDisconnected
    Bound { occupied: bool },   // from a successful /speaker on
    Released,                   // synthesised, see below
    Listeners(bool),            // from voice_state_update
}
```

Both sides ride one channel because the timers are only meaningful jointly: `PAUSED` is armed by a Spotify event but only while a voice connection exists.

Three properties are load-bearing:

- **`Released` is never sent by a command handler.** The timer loop synthesises it from the drain-role watch channel going `false`. A forced Discord disconnect therefore disarms the timers exactly as `/speaker off` does, with no caller obliged to remember (LIF-005, AC-015).
- **A lagged receiver disarms everything.** A `RecvError::Lagged` means transitions were missed and any held deadline may be stale. Releasing a live voice connection early is worse than releasing it late, so the loop treats a lag as `Released` and waits for the next real event to re-arm.
- **`Listeners` is recomputed on every voice state update in the guild**, not only on join or leave of the bound channel, because the interesting transitions — last listener leaves, first listener joins — arrive as somebody else's update.

## 5. Acceptance Criteria

### 5.1 Connect Device

- **AC-001**: Given a running nakatsu instance on the local network, When the operator opens the device list in a Spotify client, Then nakatsu appears under the configured `device_name`.
- **AC-002**: Given nakatsu has never been paired, When the operator selects it in a Spotify client on the same local network, Then playback begins without any credential entry into nakatsu.
- **AC-003**: Given `remote_visibility = true` and a completed prior pairing, When nakatsu is restarted and the operator's Spotify client is on a different network, Then nakatsu appears in the device list without re-pairing.
- **AC-004**: Given `remote_visibility = false`, When nakatsu is restarted, Then no credential blob exists on disk and the device is discoverable only from the local network. **[A-1.3]** Precisely: *at startup* it is discoverable only from the local network, because there is nothing to resume from and it must be paired over mDNS again. After that pairing the Connect session is authenticated like any other, so within that run the device behaves as it does under SPT-003. What `remote_visibility = false` buys is that this resets on every restart and no long-lived credential is written to disk — not that the device is invisible off-LAN while running.
- **AC-005**: Given a bound and playing nakatsu, When `/forget` is invoked, Then the credential blob is deleted, the session is rebuilt, and the device is discoverable only from the local network.

### 5.2 Clocking and Buffer

- **AC-006**: Given nakatsu is selected as Spotify output and no voice connection exists, When playback proceeds, Then the Spotify client progress indicator advances at normal real-time rate and does not stall.
- **AC-007**: Given the condition in AC-006, When playback begins, Then a single notice is posted to `notify_channel_id` stating that nakatsu is selected but not bound to a voice channel. **[A-1.3]** "Single" is latched per activation, not per process: the latch clears on `Deactivated`, so an operator who moves playback away and comes back is told again, while a four-hour unbound album still produces exactly one notice. With `notify_channel_id` unset the notice goes to the log instead, naming the setting — nothing is posted to a channel nakatsu was not told about (AC-031).
- **AC-008**: Given the condition in AC-006, When playback begins, Then Spotify playback is not paused by nakatsu.
- **AC-009**: Given a bound nakatsu playing audio, When the operator presses skip in the Spotify client, Then no more than 20 milliseconds of the previous track is audible after the skip.
- **AC-010**: Given a bound nakatsu playing audio, When the operator presses pause, Then approximately one buffer depth of trailing audio plays before silence, and no position drift accumulates across repeated pause and resume cycles.
- **AC-011**: Given a bound nakatsu, When Spotify playback is paused for an extended period, Then the voice connection remains established and no end-of-stream is signalled to songbird.
- **AC-012**: Given `buffer_depth_ms` is changed in configuration, When nakatsu is restarted, Then the new depth takes effect without recompilation.

### 5.3 Voice Binding

- **AC-013**: Given the operator is in a voice channel, When `/speaker on` is invoked, Then nakatsu joins that channel, sets the driver bitrate to the channel bitrate, and begins transmitting.
- **AC-014**: Given nakatsu is bound, When `/speaker off` is invoked, Then nakatsu leaves the voice channel, the Null Pacer resumes, and nakatsu remains visible in the Spotify device list.
- **AC-015**: Given nakatsu is bound, When the process is forcibly disconnected by Discord, Then the Null Pacer resumes without operator intervention and the Spotify client does not stall.
- **AC-016**: Given nakatsu is bound in guild A, When `/speaker on` is invoked in guild B, Then the command is rejected with an explicit message and playback in guild A is unaffected.
- **AC-017**: Given nakatsu is bound to channel X, When `/speaker on` is invoked by a user in channel Y of the same guild, Then nakatsu moves to channel Y without audio interruption.
- **AC-018**: Given nakatsu lacks the `SPEAK` permission in the target channel, When `/speaker on` is invoked, Then the command aborts with a reply naming the missing permission.

### 5.4 Activation Policy

- **AC-019**: Given nakatsu is not the active Connect device, When `/play` is invoked, Then nakatsu does not call `activate()` and replies with an explanation of the inactive state.
- **AC-020**: Given nakatsu is not the active Connect device, When `/pause` is invoked, Then nakatsu calls `activate()` and then pauses.
- **AC-021**: Given any transport command results in a Spirc no-operation, When the command completes, Then the user receives an explanatory reply rather than silence or a success indication.
- **AC-022**: Given nakatsu is the active device, When `/volume 45` is invoked, Then the SoftMixer gain is set to 45 percent and the Spotify client volume slider reflects 45 percent.
- **AC-023**: Given `/volume` has been used, When the Spotify client volume slider is moved, Then Discord output level changes correspondingly, and there is exactly one effective gain stage.

### 5.5 Idle Timers

- **AC-024**: Given nakatsu is bound and the last non-bot member leaves the channel, When 60 seconds elapse, Then nakatsu releases the voice connection.
- **AC-025**: Given nakatsu is bound and playback is paused, When 300 seconds elapse, Then nakatsu releases the voice connection.
- **AC-026**: Given nakatsu is bound and playback is transferred to another Connect device, When 10 seconds elapse, Then nakatsu releases the voice connection and the Spirc session remains alive.
- **AC-027**: Given the `PAUSED` timer is running, When playback resumes, Then the timer is cancelled.
- **AC-028**: Given `/speaker on` succeeds and Spotify has never selected nakatsu, When 300 seconds elapse, Then nakatsu releases the voice connection.
- **AC-029**: Given `/speaker on` succeeds with no other member in the channel, When 60 seconds elapse, Then nakatsu releases the voice connection.

### 5.6 Information

- **AC-030**: Given a track is playing, When `/nowplaying` is invoked, Then the reply contains title, artist, album, duration, and a cover art thumbnail.
- **AC-031**: Given a track change occurs, When no command is invoked, Then no message is posted to any Discord channel.
- **AC-032**: Given any state, When `/status` is invoked, Then the reply reports voice connection state, activation state, buffer occupancy, armed timer with remaining duration, and `remote_visibility`.
- **AC-032a**: **[A-1.3]** Given songbird holds a call but the Voice Reader has released the drain role, When `/status` is invoked, Then the reply names the channel and states that audio is not reaching it, and does not report the bot as unbound.
- **AC-033**: Given shuffle or repeat is changed from the Spotify client, When `/status` is invoked, Then the reported state matches the Spotify client state.

### 5.7 Lifecycle

- **AC-034**: Given nakatsu is bound and playing, When the host machine sleeps and wakes, Then the Spotify session is rebuilt and the voice connection is restored without operator intervention.
- **AC-035**: Given nakatsu is bound and playing, When the process receives a termination signal, Then it exits cleanly within 5 seconds and does not deadlock on a full ring buffer.

### 5.8 Cross-Platform

- **AC-036**: Given a clean checkout, When `cargo build --release` is executed on Windows with `cmake` and MSVC Build Tools installed, Then the build succeeds.
- **AC-037**: Given a clean checkout, When `cargo build --release` is executed on Linux and on macOS, Then the build succeeds.
- **AC-038**: Given nakatsu starts on any supported platform, When the rustls provider is installed at startup, Then no `CryptoProvider` panic occurs during either Spotify or Discord connection establishment.

## 6. Test Automation Strategy

### 6.1 Test Levels

| Level | Scope |
|---|---|
| **Unit** | Ring buffer semantics, epoch flush logic, volume mapping arithmetic, timer state machine, activation policy dispatch, `NowPlaying` position derivation |
| **Integration** | Sink to consumer handoff under simulated load, Null Pacer to Voice Reader transitions, `Drop`-based restoration across all termination paths |
| **Manual** | Spotify Connect device visibility, zeroconf pairing, audio quality in a live voice channel, sleep and wake recovery, cross-platform builds |

**[A-1.2]** The integration level dictates the crate layout. A Rust integration test cannot link a binary crate, so the modules live in a library and `main.rs` is reduced to process wiring: startup order, the serenity event handler, the session supervisor, and the LIF-008 shutdown sequence. This also removes the need for crate-level `dead_code` suppression, since public items of a library are never dead.

**[A-1.3]** The integration level additionally covers *codec compatibility*: a test constructs the real `RawAdapter` over a `VoiceReader` and calls `make_playable` against songbird's own codec registry and probe. This is the only automated check on CON-016, and the fault it catches is a missing cargo feature that is invisible at compile time and silent at run time.

### 6.2 Frameworks

- Built-in `cargo test` with `#[test]` and `#[tokio::test]`.
- `tokio::time::pause` for deterministic timer testing without wall-clock delay. **[A-1.1]** Prefer `tokio::time::sleep` under a paused clock over `tokio::time::advance`. Under `start_paused`, `sleep` auto-advances to each next timer and lets the task under test be polled between them; `advance` fires only the timers already registered at that instant, so a task that re-arms its interval each iteration is observed to tick exactly once. This produced a false test failure during implementation.
- `proptest` for ring buffer invariants under randomised write and drain interleavings. **[A-1.2]** In use. Writes are clamped to available room, because AUD-003 makes `write_blocking` park rather than truncate and the property test has no concurrent consumer to release it.
- **[A-1.1] Descoped by the operator:** `criterion` benchmarking of the sink write path. AUD-008 did resolve in favour of `rubato`, so the version 1.0 precondition is met, but no throughput problem has been observed. Reinstate if the Section 6.7 real-time budget is ever missed.

### 6.3 Test Doubles

- **Fake producer**: writes generated PCM at a controllable rate, substituting for librespot. Enables testing of starvation, saturation, and flush without a Spotify account.
- **Fake consumer**: drains at a controllable rate, substituting for songbird. Enables testing of writer blocking and clock throttling without a Discord connection.
- Neither the Spotify Connect protocol nor the Discord voice gateway is mocked. Both are covered by manual acceptance testing.
- **[A-1.2]** The fake producer drives the *real* sink rather than writing to the ring directly, so the resampler and the FLS-006 epoch discard are exercised rather than bypassed. Where an exact sample accounting is the point, as in the saturation and ordering tests, a plain `drain_into` loop stands in for the consumer instead of the `VoiceReader`.

**[A-1.3]** A third double exists that version 1.2 did not record. The command layer talks to Spirc through a `Transport` trait — nine methods, one per Spirc call it makes — implemented for `Spirc` itself in one thin block. The Section 9.4 dispatcher is generic over that trait, so the activation policy (ACT-001 through ACT-003) is tested against a fake that records every call in order, so the tests assert the *sequence* — `activate` before the action, never after — with no Spotify account and no session. This is the only abstraction in the codebase with a single production implementation, and it earns its place by making the policy testable; nothing else is behind a trait.

### 6.4 Test Data Management

Generated sine waves and known sample patterns at 44100 Hz and 48000 Hz. No recorded audio is stored in the repository. **[A-1.2]** Sine waves are not a stylistic preference but a requirement of the AUD-008 resampler: `FftFixedIn` annihilates DC, so a constant-valued test signal emerges as silence and a test built on one asserts nothing. Test doubles feeding the sink MUST use a varying signal, and MUST carry phase across successive writes so that an artificial discontinuity does not ring through the resampler.

### 6.5 CI/CD Integration

GitHub Actions matrix across `windows-latest`, `ubuntu-latest`, and `macos-latest`. Each job runs `cargo build --release`, `cargo test`, `cargo clippy -- -D warnings`, and `cargo fmt --check`. `cmake` installation is required in the Windows job. Live Spotify and Discord tests are excluded from CI.

### 6.6 Coverage Requirements

**[A-1.1] Descoped by the operator.** The version 1.0 requirement was a minimum of 80 percent line coverage on the ring buffer, epoch flush, drain handoff, timer, and activation policy modules, with no threshold on serenity command handler boilerplate. No enforced coverage gate is wired into CI. Those modules remain the ones that must carry meaningful tests, and Section 6.1 still governs what is tested; what is dropped is the numeric threshold and the tooling to measure it. Section 10 item 5 is amended accordingly.

### 6.7 Performance Testing

- Sustained 4-hour playback with buffer occupancy sampled at 1 Hz. Occupancy must remain bounded and must not trend toward either zero or saturation.
- Underrun counter must remain at zero across a 1-hour session on an otherwise idle host.
- Sink write path must complete well within the real-time budget, verified by benchmark if `rubato` is in the path.

## 7. Rationale & Context

### 7.1 Why librespot and not an official interface

Two official Spotify interfaces exist. The Web API `/me/player/devices` endpoint is read and control only and provides no mechanism to register a device. The Web Playback SDK does create a genuine Connect device, but executes only in a browser and decodes through Widevine EME, which protects the decrypted PCM from capture. librespot is the only implementation that both registers as a Connect device and yields raw PCM under application control. This choice is what makes CON-001 and SEC-004 unavoidable.

### 7.2 Why embed rather than subprocess

A subprocess design communicates over a pipe, which imposes a fixed operating-system buffer size (64 KB on Linux, approximately 370 ms) rather than a chosen depth, and differs in semantics between Windows and Unix. More significantly, a subprocess reports only a base62 track identifier, which forces a Spotify Web API OAuth flow to resolve metadata. Embedding provides `librespot-metadata` over the existing authenticated session, eliminating that entire dependency and reducing the project's secret material to the Discord bot token alone. Embedding is also what permits nakatsu to be operating-system agnostic, since the custom sink replaces any platform audio backend.

### 7.3 Why the buffer is bounded

With a platform audio backend, the sound card clock throttles librespot to real time. A custom sink has no such clock. The bounded ring buffer reconstructs it: when full, the writer blocks, and the consumer's 20 ms cadence releases exactly enough space to sustain real-time decode. This is the same mechanism a pipe provides, with the depth chosen deliberately rather than inherited.

The 300 ms default balances two failure modes. Lower depths tighten synchronisation with the Spotify progress indicator and shorten skip response, but leave less margin for scheduler jitter on a desktop that is concurrently running other workloads. Higher depths increase resilience at the cost of responsiveness.

### 7.4 Why exactly one consumer, always

Because the bounded buffer is the clock, the absence of a consumer stops the clock. If Spotify selects nakatsu while no voice connection exists, the buffer fills, `Sink::write` blocks, and the Spotify client appears frozen mid-track. This is not a crash but presents as one. The Null Pacer preserves the invariant by draining and discarding at real-time rate, so the Spotify client behaves normally and audio is simply routed nowhere. Binding to voice becomes a handoff of the drain role rather than a start operation, which collapses two code paths into one.

The alternative of pausing Spotify when unbound was rejected under SPT-007: silently pausing a user's music is more surprising than routing it to no listener.

### 7.5 Why `Drop` restores the drain role

Voice connections terminate through many paths: explicit command, three separate idle timers, forced disconnection by Discord, gateway reconnection, songbird track error, and panic unwind. Placing restoration in the `/speaker off` handler would require every one of those paths to remember to restore it, and any omission produces the stall described in Section 7.4. `Drop` runs on all of them.

### 7.6 Why the sink performs the flush

The flush signal originates on the Spirc event loop while a write may be in flight on the player thread. If the event loop clears the buffer directly, it can discard part of a newly written chunk or leave a fragment of the old track. Signalling by atomic increment and executing the discard on the writing thread eliminates the race entirely, at a cost of one atomic load per write and a tolerance of one stale frame.

### 7.7 Why flush on skip but not on pause

At the moment of pause, approximately one buffer depth of audio is written but unplayed. librespot has already advanced its reported position past that audio. Discarding it therefore loses that duration on every pause and resume cycle, and the error accumulates. Retaining it costs one buffer depth of trailing audio after the pause is pressed, which does not accumulate. Track change and seek are different: the buffered audio belongs to content that is no longer current, so retaining it is audibly wrong.

### 7.8 Why gain lives in librespot

`Spirc::set_volume(u16)` routes through the Spirc state machine and publishes the resulting volume back to Spotify's servers. Applying gain in librespot's SoftMixer therefore keeps the Spotify client slider and the Discord output level as a single value, and permits `/volume 45` to be absolute rather than a relative step. Applying gain in songbird instead would create two independent gain stages that drift apart and confuse the operator.

### 7.9 Why activation policy differs per command

Most `Spirc` methods are documented no-operations when nakatsu is not the active device. Without handling, every transport command fails silently whenever Spotify is pointed elsewhere, which is indistinguishable from a broken bot.

`/play` refuses because its semantic precondition is that playback is not currently happening on nakatsu, so stealing would surprise the operator by yanking audio from whichever device is actually playing. The remaining transport commands steal because their semantic precondition is that the operator already believes nakatsu is the active output, making activation the operator's evident intent.

### 7.10 Why three idle timers rather than one

An empty voice channel is unambiguous evidence that nobody is listening, so 60 seconds is generous. A pause, by contrast, is routine: selecting the next playlist, answering a phone call, or stepping away briefly. A 60-second pause timeout would disconnect during ordinary use, so 300 seconds applies. Transfer to another device is the clearest signal of all, since the operator explicitly moved audio elsewhere, so 10 seconds suffices.

### 7.11 Why the Spirc session outlives the voice connection

If Spirc were shut down on voice release, nakatsu would disappear from the Spotify device list and require reselection on every use. Since idle timers cause frequent automatic release, this would make the bot impractical. Keeping Spirc alive means the device is permanently present and only the Discord side is transient.

### 7.12 Why no Spotify Web API

The Web API is required only for search and queue manipulation, both of which are out of scope. Avoiding it eliminates a second OAuth flow, a local callback listener, token refresh handling, a client ID and secret in configuration, and the state reconciliation problem of defining what queueing means when the Spotify client owns the queue. `SpircCommand::Load` remains available should URI-based loading be added later without introducing the Web API.

### 7.13 Why the Null Pacer must not busy-poll

A 20 ms interval that runs unconditionally would consume CPU continuously even while the Voice Reader holds the drain role, on a machine the operator is using for other work. Parking on a watch channel change notification reduces the idle cost to zero.

## 8. Dependencies & External Integrations

### External Systems

- **EXT-001**: **Spotify Connect infrastructure** - Provides device registration, control-plane state synchronisation, and encrypted audio delivery. Integration via reverse-engineered protocol client. Not an officially supported integration.
- **EXT-002**: **Discord Gateway** - WebSocket connection for guild events, voice state updates, and slash command interactions. Requires the `GUILD_VOICE_STATES` intent. **[A-1.3]** And `GUILDS`, which populates the cache the 4.7 preflight reads for voice states, channel data, and permissions. Both are non-privileged. No privileged intent is requested: the one member record nakatsu needs, its own, is fetched at bind time through `GuildId::member`, which falls back to the REST route and is not gated by gateway intents, and listener detection reads `VoiceState::member`, which Discord populates in the gateway payload itself.
- **EXT-003**: **Discord Voice Gateway and RTP endpoint** - Outbound WebSocket and UDP for encrypted Opus transmission.
- **EXT-004**: **Spotify image CDN** - Public, unauthenticated retrieval of cover art. **[A-1.1]** The complete URL arrives inside `AudioItem.covers`; nakatsu neither constructs it nor fetches it, and passes it to Discord as an embed thumbnail URL only.

### Third-Party Services

- **SVC-001**: **Spotify Premium subscription** - Mandatory. Connect playback via librespot does not function on Free accounts.
- **SVC-002**: **Discord bot application** - Requires a bot token, the `GUILD_VOICE_STATES` intent, and `CONNECT` and `SPEAK` permissions in target channels.

### Infrastructure Dependencies

- **INF-001**: **Host machine, operator-controlled** - Windows, macOS, or Linux. Availability of the bot equals availability of the host. Sleep and hibernation terminate both connections.
- **INF-002**: **Local network with mDNS reachability** - Required for initial zeroconf pairing. Required permanently if `remote_visibility = false`.
- **INF-003**: **Outbound network only** - No inbound port forwarding, reverse proxy, or TLS certificate is required. Discord voice uses outbound UDP and WebSocket.
- **INF-004**: **Sustained upstream bandwidth** - Equal to the configured voice channel bitrate, for the full duration of playback.
- **INF-005**: **UDP port 5353** - Must be permitted through the host firewall for mDNS advertisement. On Windows, a firewall prompt appears at first run and must be accepted.
- **INF-006**: **Writable cache directory** - With owner-only permissions, for the credential blob, volume state, and audio cache. **[A-1.2]** Enforced explicitly on Unix by setting mode `0700`, and verified there. On Windows nakatsu relies on the inherited user-profile ACL, which is owner-only for a directory beneath the operator's own profile but is *not* an explicit DACL. Validation item 9 is therefore met on Unix and met by inheritance, not by construction, on Windows.

### Data Dependencies

- **DAT-001**: **Spotify track metadata** - Retrieved over the authenticated librespot session. Provides title, artist, album, duration, and cover URL. **[A-1.1]** Delivered unprompted in `PlayerEvent::TrackChanged`; no request is issued.
- **DAT-002**: **Cached credential blob** - Written after zeroconf pairing when `remote_visibility = true`. Long-lived credential material.

### Technology Platform Dependencies

- **PLT-001**: **Rust toolchain, minimum 1.85** - Imposed by librespot 0.8.0.
- **PLT-002**: **C toolchain and `cmake`** - **[A-1.1]** Required on any platform lacking an installed libopus, not only Windows. `opus2` locates libopus through `pkgconf` and otherwise builds it from source with cmake. On Windows there is no system libopus, so the source build is unavoidable. On Linux and macOS, install `libopus-dev` (or Homebrew `opus`) to skip it, or provide `cmake`. See CON-005.
- **PLT-003**: **Single process-wide rustls crypto provider** - Both the Spotify and Discord stacks depend on rustls. A provider must be installed before any other initialisation.
- **PLT-004**: **Pure-Rust mDNS implementation** - Selected in preference to platform service discovery, to avoid Avahi and Bonjour system dependencies.

### Pinned Library Versions

Recorded as architectural constraints because the API surfaces referenced throughout this specification are version-specific.

**[A-1.1]** Revised to the versions and features that actually resolve and build.

| Crate | Version | Required features | Note |
|---|---|---|---|
| `librespot-core` | 0.8.0 | `default-features = false`, `rustls-tls-webpki-roots` | Sets MSRV 1.85. Defaults to `native-tls`, hence CON-013 |
| `librespot-playback` | 0.8.0 | `default-features = false`, `rustls-tls-webpki-roots` | **Defaults include `rodio-backend`.** Disabling defaults is what satisfies ARC-002 |
| `librespot-connect` | 0.8.0 | `default-features = false`, `rustls-tls-webpki-roots` | Provides `Spirc::activate`, `set_volume`, `shuffle`, `repeat`, `repeat_track` |
| `librespot-discovery` | 0.8.0 | `default-features = false`, `rustls-tls-webpki-roots`, `with-libmdns` | **[A-1.1] Absent from version 1.0.** Zeroconf lives in its own crate, not in `librespot-core`. SPT-002 is satisfied here |
| `librespot-metadata` | 0.8.0 | `default-features = false`, `rustls-tls-webpki-roots` | Needed only to name `AudioItem` and `UniqueFields`. No lookup is performed |
| `songbird` | 0.6.0 | `driver`, `gateway`, `serenity`, `rustls`, `tungstenite` | `tungstenite` and `rustls` are mandatory alongside `driver`, see CON-014. Uses `opus2` (PLT-002) and `davey` (DAVE, VER-005) |
| `symphonia` | 0.5 | `default-features = false`, `pcm` | **[A-1.3]** Never imported. Present only so feature unification gives songbird's `RawAdapter` a PCM decoder, see CON-016 |
| `serenity` | 0.12.5 | `client`, `gateway`, `model`, `builder`, `cache`, `http`, `utils`, `voice`, `rustls_backend` | Confirmed compatible with songbird 0.6.0 by VER-006 |
| `rubato` | 0.16 | default | **Mandatory**, per VER-001. songbird 0.6.0 depends on the same 0.16, so GUD-005 yields exactly one copy in the tree |
| `rustls` | 0.23 | `default-features = false`, `ring`, `std`, `tls12`, `logging` | Direct dependency solely so `rustls::crypto::ring` is nameable for CON-012 |
| `tokio` | 1.x | `macros`, `rt-multi-thread`, `sync`, `time`, `signal` | **[A-1.1]** `signal` added: LIF-008 shutdown is driven by `ctrl_c` |
| ~~`tokio-util`~~ | - | - | **[A-1.3] Removed.** Declared for AUD-004 cancellation, never imported: ARC-005 forbids a Tokio primitive in the sink, so the flag is an `Arc<AtomicBool>`. Still present transitively |
| `vergen` | **pinned 9.0.6** | transitive | Not a direct dependency. Must be held back in `Cargo.lock`; see CON-015 |

### Compliance Dependencies

- **COM-001**: **Spotify Terms of Service** - nakatsu uses a reverse-engineered client and rebroadcasts audio beyond the account holder. Both contravene the Terms of Service. Consequence is potential account suspension. Mitigation is restriction to private use, per SEC-004.
- **COM-002**: **Discord Developer Terms of Service** - Standard bot operation. No specific conflict identified.

## 9. Examples & Edge Cases

### 9.1 Sink write with epoch discard

**[A-1.1]** The listing below is version 1.0's, retained because it states the intent clearly. Three things about it are not implementable against librespot 0.8.0 and rubato 0.16:

1. `resample_if_required` is unconditional in practice (VER-001), and a fixed-chunk resampler cannot be a pure function of one packet. It needs an accumulator that lives across calls, so the loop is "drain the accumulator in whole chunks and keep the tail", not "resample this packet".
2. The epoch branch must also clear that accumulator and `reset()` the resampler (FLS-006a). As written it clears only the ring.
3. Appending one sample at a time under the lock is correct but needlessly slow; fill the available room in one extend, then wait.

`packet.samples()` returns `Result<&[f64], AudioPacketError>`, whose error does not convert into `SinkError` on its own, so the `?` shown here needs an explicit `map_err`.

```rust
impl Sink for DiscordSink {
    fn write(&mut self, packet: AudioPacket, converter: &mut Converter)
        -> SinkResult<()>
    {
        // Consumer-side discard: performed by the writing thread,
        // eliminating the race with a flush issued on the event loop.
        let current = self.ring.epoch.load(Ordering::Acquire);
        if current != self.seen_epoch {
            self.ring.inner.lock().unwrap().clear();
            self.seen_epoch = current;
        }

        let samples: Vec<f32> = converter.f64_to_f32(packet.samples()?);
        let samples = self.resample_if_required(samples);

        let mut buf = self.ring.inner.lock().unwrap();
        for sample in samples {
            // Bounded wait, never indefinite: an unbounded block here
            // deadlocks process shutdown (AUD-004, LIF-008).
            while buf.len() >= self.capacity {
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                let (guard, timeout) = self.ring
                    .space_available
                    .wait_timeout(buf, Duration::from_millis(100))
                    .unwrap();
                buf = guard;
                if timeout.timed_out() && self.cancel.is_cancelled() {
                    return Ok(());
                }
            }
            buf.push_back(sample);
        }
        Ok(())
    }
}
```

### 9.2 Voice Reader with silence padding and Drop restoration

```rust
impl Read for VoiceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.ring.read_into(buf);
        // Zero-pad the shortfall. Returning Ok(0) would signal
        // end-of-stream to songbird and terminate the track (CSM-001).
        buf[n..].fill(0);
        self.ring.space_available.notify_one();
        Ok(buf.len())
    }
}

impl Drop for VoiceReader {
    fn drop(&mut self) {
        // Restoration on every termination path: explicit command,
        // any of three idle timers, forced disconnect, gateway
        // reconnection, track error, panic unwind (CSM-004, PAT-002).
        let _ = self.voice_tx.send(false);
    }
}
```

### 9.3 Null Pacer

```rust
async fn null_pacer(hub: Arc<AudioHub>, mut voice: watch::Receiver<bool>) {
    let mut tick = interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut scratch = vec![0f32; 1920]; // one 20 ms stereo frame

    loop {
        if *voice.borrow_and_update() {
            // Park rather than poll: zero CPU while the Voice Reader
            // holds the drain role (CSM-006).
            let _ = voice.changed().await;
            continue;
        }
        select! {
            _ = tick.tick()     => { hub.ring.drain_frame(&mut scratch); }
            // Yield mid-interval on handoff, preventing a double read
            // by two consumers in the same 20 ms window (AUD-009).
            _ = voice.changed() => { continue; }
        }
    }
}
```

### 9.4 Activation-aware command dispatch

```rust
enum InactivePolicy { Refuse, Steal }

async fn dispatch(
    spirc: &Spirc,
    state: &NowPlaying,
    policy: InactivePolicy,
    action: impl FnOnce(&Spirc),
) -> Result<String, String> {
    if !state.activated {
        match policy {
            InactivePolicy::Refuse => {
                return Err(
                    "nakatsu is not the active Spotify output. \
                     Select nakatsu in the Spotify device list first."
                        .into(),
                );
            }
            InactivePolicy::Steal => {
                spirc.activate()?;
            }
        }
    }
    action(spirc);
    Ok("Done.".into())
}
```

### 9.5 Volume mapping

```rust
// /volume 45
let level: u8 = 45;
// [A-1.1] 29490, not 29491: integer division truncates. See 4.2.
let spirc_volume = ((level as u32 * u16::MAX as u32) / 100) as u16; // 29490
spirc.set_volume(spirc_volume)?;
// Songbird track volume remains 1.0, permanently (AUD-010).
```

### 9.6 Ordered handoff in `/speaker on`

```rust
// Order is significant (PAT-003).
let call = manager.join(guild_id, target_channel).await?;
let mut driver = call.lock().await;
// [A-1.1] songbird 0.6.0 re-exports opus2's Bitrate: `Bits`, not `BitsPerSecond` (VER-003).
// `GuildChannel::bitrate` is `Option<u32>`; Discord's default for a channel reporting
// none is 64000 bits/second.
driver.set_bitrate(Bitrate::Bits(channel.bitrate.map(|b| b as i32).unwrap_or(64_000)));

hub.ring.flush();                       // FLS-003
hub.voice_tx.send(true)?;               // transfer role BEFORE constructing
let reader = VoiceReader::new(hub.clone());
let handle = driver.play_only_input(RawAdapter::new(reader, 48_000, 2).into());
handle.add_event(Event::Track(TrackEvent::Error), ErrorHandler)?;

// Constructing the reader first risks a stuck-true flag with no live
// reader if any intervening step fails, which stalls the pipeline.
```

**[A-1.3] Where the listings above have drifted from the code.** They were written to state intent and are kept for that, but four of them now name things that do not exist:

| Listing | Drift |
|---|---|
| 9.2 | `VoiceReader::new` borrows the hub rather than taking an `Arc` clone, and `Drop` also calls `Ring::wake_writer`, so a writer parked on a full ring learns the Pacer is resuming instead of waiting out its timeout. The `notify_one` shown inside `read` lives in `Ring::read_into` |
| 9.3 | `drain_frame` is `drain_into`. The pacer also returns, rather than continuing, when the watch channel closes, which is how it ends at shutdown without a cancellation path of its own |
| 9.4 | The dispatcher is synchronous and generic over the 6.3 `Transport` trait, not `async` over `Spirc`. It returns `Result<bool>` — whether activation was stolen — and the caller renders the reply, so ACT-003's "say so" is one line in the transport reply rather than a string returned from here |
| 9.6 | Matches as of v0.1.1. The `TrackEvent::Error` handler it shows had been left out and is now registered; the handler logs and does not attempt recovery, because `VoiceReader::drop` already performs it. See CSM-003 |

### 9.7 Edge case matrix

| Scenario | Required behaviour |
|---|---|
| Spotify selects nakatsu, no voice connection | Null Pacer drains, progress advances normally, single notice posted, Spotify not paused |
| Spotify playback paused indefinitely | Silence frames emitted, connection retained until the 300 s timer fires |
| Playback transferred to another device | Silence, no error, 10 s timer armed, Spirc session retained |
| Skip pressed | Epoch incremented, buffer cleared on next write, at most one stale frame audible |
| Seek performed | Identical handling to skip |
| Host sleeps and wakes | Gateway resumes automatically, Spirc session rebuilt by supervisor with 1 s backoff doubling to a 60 s cap, voice restored if songbird still holds the call (LIF-007) |
| `/speaker on` from a second guild | Rejected explicitly, guild A playback unaffected |
| Bot server-muted in target channel | Connection proceeds, explicit warning issued |
| Target is a Stage channel | **[A-1.3]** Abort. "Request to speak" was not implemented; never join silently as audience |
| Voice channel emptied | 60 s timer, then release |
| `/speaker on` then Spotify never selects nakatsu | Treated as `Stopped`, 300 s timer armed at bind time |
| Process termination during playback | Cancellation flag, Spirc shutdown, writer woken, gateway shutdown; clean exit within 5 s. **[A-1.3]** No explicit drain or consumer-terminate step exists, see LIF-008 |
| Two rustls consumers, no provider installed | Prevented by installing a single provider at startup before all other initialisation |

## 10. Validation Criteria

Compliance requires all of the following.

1. All acceptance criteria AC-001 through AC-038 pass.
2. All six version verifications VER-001 through VER-006 are resolved and documented in the repository before implementation begins. **[A-1.1] Satisfied** by `spec-verification.md`.
3. `cargo build --release` succeeds on Windows, macOS, and Linux from a clean checkout, with documented prerequisites.
4. `cargo clippy -- -D warnings` and `cargo fmt --check` pass.
5. ~~Coverage thresholds in Section 6.6 are met.~~ **[A-1.1] Withdrawn** with the Section 6.6 descope. The modules named there must still carry tests; no numeric threshold is enforced.
6. No Spotify Web API call exists anywhere in the codebase.
7. No Spotify client ID, client secret, or redirect URI exists in configuration or source.
8. Grep confirms no operating-system audio backend is initialised, **[A-1.1]** and `cargo tree` confirms none is even present in the dependency graph. The graph check is the stronger of the two, because `rodio-backend` is a librespot default feature and would be linked in without any call site in nakatsu's own source (ARC-002).
9. The cache directory is created with owner-only permissions on all supported platforms.
10. Static inspection confirms `Ok(0)` is unreachable in the Voice Reader's `read`.
11. Static inspection confirms drain role restoration occurs only in `Drop`.
12. Static inspection confirms songbird track volume is never set to a value other than `1.0`.
13. Sustained 4-hour playback shows bounded buffer occupancy with zero underruns on an idle host.
14. The README documents Spotify Premium requirement, the Terms of Service position, and the account suspension risk.

## 11. Related Specifications / Further Reading

| Resource | URL |
|---|---|
| **Companion: pinned-library verification** | `docs/spec-verification.md` |
| **Security policy: secrets, revocation, and the SEC-004 publication ban** | `SECURITY.md` |
| librespot repository | https://github.com/librespot-org/librespot |
| librespot-connect API documentation | https://docs.rs/librespot-connect |
| librespot-playback API documentation | https://docs.rs/librespot-playback |
| librespot Connect example (`play_connect.rs`) | https://github.com/librespot-org/librespot |
| songbird repository | https://github.com/serenity-rs/songbird |
| songbird API documentation | https://docs.rs/songbird |
| serenity repository | https://github.com/serenity-rs/serenity |
| rubato API documentation | https://docs.rs/rubato |
| Reference implementation of the same architecture, game host | https://github.com/matkhl/FH6-Spotify-Radio |
| librespot C-ABI wrapper, illustrating in-process PCM extraction | https://github.com/matkhl/librespotclib |

## 12. Amendment Log

### Version 1.3 - 2026-08-25

A reconciliation pass: the whole specification read against the whole implementation, with
every divergence recorded rather than quietly tolerated. Each marked **[A-1.3]** in place.
Version 1.2 recorded what the test suite surfaced; this version records what running the
binary surfaced, and what simply drifted while the code was being written. Released as
**v0.1.1**. No requirement was dropped and one acceptance criterion, AC-032a, was added.

**Faults that are silent at both compile time and run time**

| Clause | Change |
|---|---|
| CON-016, section 8 | New constraint. `symphonia` must be a direct dependency with the `pcm` feature, or songbird cannot decode the very stream `RawAdapter` hands it. Nothing in the graph enables `pcm`: it is a symphonia default, and both songbird and librespot-playback disable defaults. The failure mode is a bot that joins the channel and plays nothing |
| CSM-003, 9.6 | The `TrackEvent::Error` handler in the 9.6 listing had never been implemented, which is why the CON-016 fault was invisible: songbird killed the track and nobody was listening for it. **Fixed in v0.1.1**, not merely documented — the handler is registered and logs the error, so the next fault of this class announces itself |
| 6.1 | The CON-016 regression test is `songbird_can_decode_the_voice_reader_stream`, which drives songbird's real registry and probe rather than asserting on a feature flag |

**Where the implementation diverges from the letter of a clause**

| Clause | Change |
|---|---|
| ARC-003 | "Three execution contexts" counts kinds, not tasks. There are two: one Tokio runtime carrying seven long-lived futures, and librespot's synchronous player thread. The invariant the clause protects is unchanged |
| AUD-004 | Cancellation is an `Arc<AtomicBool>`, not a `CancellationToken`, because ARC-005 forbids Tokio primitives in the sink. `tokio-util` was therefore never imported and is removed from the dependencies |
| LIF-008 | The shutdown sequence has four steps and neither drains the buffer nor terminates a consumer explicitly. The cancellation flag goes *first*, before the Spirc shutdown, so the supervisor cannot race in with a rebuild. Two 2 s bounds keep AC-035's budget reachable |
| 4.7 | The preflight order is listed as implemented. The guild check runs first and the Stage check precedes the permission checks. Step 3's "already bound" additionally requires the drain role, which makes `/speaker on` the recovery path for the state AC-032a reports |
| 9.7 | Three edge-case rows corrected to match: Stage aborts rather than requesting to speak, shutdown has no drain step, and the sleep/wake row names the supervisor's actual backoff |
| SPT-002, AC-004 | The mDNS advertisement is not continuous. `Discovery` exists only while nakatsu is waiting to be paired and is dropped as soon as a credential arrives, so `remote_visibility = false` means "re-pair on every restart", not "never visible off-LAN while running" |

**Interfaces the specification did not describe**

| Clause | Change |
|---|---|
| 4.8 | New section. The `AppEvent` broadcast bus, which earlier versions used without naming: its variants, why `Released` is synthesised from the drain-role watch rather than sent by a caller, and why a lagged receiver disarms every timer |
| 4.6 | The four load-time validation rules, the fact that only `[discord]` is required, and the `device_type` fallback |
| 6.3 | The `Transport` trait, a third test double version 1.2 did not record. It is the only single-implementation abstraction in the codebase, and it exists so the activation policy is testable without an account |
| 4.3 | The consumer contract is per-consumer: the Pacer is frame-shaped, the Voice Reader serves whatever length songbird asks through the byte-oriented `read_into` |

**Clarifications of how a requirement is met**

| Clause | Change |
|---|---|
| 4.1.3, AC-032a, 4.4 | `/status` reports the voice call and the drain role separately. The two fail independently, and collapsing them made a connected-but-silent bot indistinguishable from an idle one, which sent one diagnosis down the wrong path. The drain-role flag is explicitly not a proxy for the connection |
| 4.1.4 | `/forget` deletes the credential blob only, and rebuilds by shutting Spirc down and letting the LIF-006 supervisor do it, so there is one rebuild path rather than two |
| AC-007 | The notice latch is per activation, not per process, and with no `notify_channel_id` the notice goes to the log rather than to a guessed channel |
| EXT-002 | `GUILDS` is used alongside `GUILD_VOICE_STATES`. No privileged intent is requested; the one member record needed comes over REST |

**Status of the validation criteria at this revision.** Unchanged from version 1.2, with one
qualification: the CON-016 fault is exactly the class of defect that items 1 and 13 exist to
catch, and it reached a release build because no live voice connection has ever been
established. Items 1 and 13 remain **unmet**, and the note that closes version 1.2 stands
without amendment.

### Version 1.2 - 2026-08-25

Amendments made after implementing milestones 2 through 4 and running the resulting code
against its own test suite. Each marked **[A-1.2]** in place. Version 1.1 was written after
reading the pinned crate sources but before most of the code existed; these are the things
only implementation surfaced. No acceptance criterion changed, and no requirement was
dropped.

**One deliberate deviation**

| Clause | Change |
|---|---|
| LIF-003 | `PAUSED` is not armed at bind time when playback is already in progress. The literal wording would disconnect 300 s into an audibly playing track, because binding mid-track produces no fresh `Playing` event. AC-028 is unaffected |

**Constraints discovered by running the code**

| Clause | Change |
|---|---|
| AUD-008 | `FftFixedIn` is overlap-add: its first chunk after construction or reset emits **zero** output frames. A sub-chunk write producing nothing is correct, not a stall |
| FLS-006a, FLS-007 | The resampler reset restarts that warm-up, so roughly one chunk of silence follows every flush. Bounded, and smaller than the ring depth it replaces, so the tolerance holds |
| 6.4 | Test signals MUST vary and MUST carry phase across writes. The resampler annihilates DC, so a constant-valued double emerges as silence and asserts nothing |
| INF-006 | Owner-only cache permissions are explicit (`0700`) and verified on Unix; on Windows they are inherited from the user-profile ACL rather than set as an explicit DACL |

**Clarifications of how a requirement is met**

| Clause | Change |
|---|---|
| LIF-005 | The single release path is one function taking the songbird manager, not a serenity `Context`, so the timer task calls it directly. Release *detection* comes from the drain-role watch, which covers forced disconnects (AC-015) with no extra code |
| LIF-007 | "Voice connection was active" is decided by whether songbird still holds the call, so a deliberate release never triggers a restore. Known limit: once songbird abandons the call it forgets the channel, and that case needs a fresh `/speaker on` |
| 6.1 | The integration level forces a library plus a thin binary; a Rust integration test cannot link a binary crate |
| 6.2, 6.3 | `proptest` is in use, with writes clamped to available room. The fake producer drives the real sink rather than the ring, so the resampler and epoch discard are exercised rather than bypassed |

**Status of the validation criteria at this revision.** Items 2, 4, 6, 7, 8, 10, 11, 12 and
14 pass, the static ones now enforced on CI rather than left to inspection. Item 3 passes:
`cargo build --release`, the test suite, clippy and rustfmt all succeed on `ubuntu-latest`,
`macos-latest` and `windows-latest`, satisfying AC-036 and AC-037. Item 5 remains withdrawn.
Item 9 passes as amended above.

Items 1 and 13 are **unmet, and they are the important ones.** No live Spotify session and
no live Discord voice connection has ever been established. Every acceptance criterion that
depends on one is therefore unverified, and 17 of the 38 are not referenced anywhere in the
source at all. Section 5.1 has no automated coverage whatever. Section 5.2 is covered only
where it is arithmetic; AC-009 through AC-012 are not, and AC-010 in particular cannot be:
cumulative position drift across pause and resume is invisible to any unit test. The
section 5.5 timers are a well-tested state machine that has never released a real voice
connection. The section 4.7 preflight has never met a real gateway.

Nothing in this specification should be read as evidence that nakatsu works. It is evidence
that nakatsu builds and passes its own suite on all three supported platforms, and that the
logic which can be exercised without an account behaves as designed.

### Version 1.1 - 2026-08-25

Amendments made after inspecting the pinned crate sources and compiling the first working
build against them. Each marked **[A-1.1]** in place. Nothing in nakatsu's purpose, scope, or
acceptance criteria changed; these are corrections of fact and two scope reductions the
operator requested.

**Resolved by verification** (evidence in `spec-verification.md`)

| Clause | Change |
|---|---|
| 3.12 | All six VER checks resolved. Section 10 item 2 satisfied |
| AUD-008 | `rubato` is mandatory, not conditional. VER-001 found no resampling in librespot 0.8.0 at all |
| 4.1.2 | `/repeat` is three-state `off \| context \| track`. VER-004 found `repeat_track` available |

**Corrections of fact in version 1.0**

| Clause | Change |
|---|---|
| 4.2 and 9.5 | The spec contradicted itself. `(45 * 65535) / 100` truncates to 29490; 9.5's comment said 29491. The 4.2 formula is normative |
| 4.1.2 | `SpircCommand::Shuffle` and `SpircCommand::Repeat` do not exist. They are `Spirc` methods |
| 4.5 | `track_id` is `SpotifyUri`, not `SpotifyId`; `cover_id` is a full `cover_url` needing no construction; `repeat` splits in two; `position_at` is an `Option` |
| AUD-006 | `AudioFormat::F32` cannot be "requested". `Player::new` never sees a format. The custom sink owns the choice |
| CON-005, PLT-002 | cmake is needed on any host lacking libopus, not only Windows. A bare Linux host fails the build |
| 9.6 | `Bitrate::BitsPerSecond` became `Bitrate::Bits` in songbird 0.6.0, and `GuildChannel::bitrate` is an `Option<u32>` |
| 8, pinned versions | `librespot-discovery` was missing entirely; zeroconf is not in `librespot-core`. Table rebuilt with the features that actually build |

**Newly discovered constraints**

| Clause | Change |
|---|---|
| FLS-006a | Flush must also reset the resampler's accumulator, which holds ~23 ms of stale audio outside the ring |
| ARC-002 | `default-features = false` is mandatory on librespot crates: `rodio-backend` is a *default* feature |
| CON-012 | Two rustls majors resolve (0.22 and 0.23), both on `ring`. Install `rustls::crypto::ring`, keep `aws-lc-rs` out |
| CON-013 | librespot defaults to `native-tls`; rustls must be selected explicitly |
| CON-014 | songbird's `driver` feature requires exactly one of `tungstenite`/`tws` and one of `rustls`/`native` |
| CON-015 | `vergen` must be pinned to 9.0.6 in a committed `Cargo.lock`, or `librespot-core`'s build script fails |
| 4.3 | The writer contract is two separable steps, because the epoch comparison gates the resampler reset as well as the buffer clear |
| 6.2 | Use `tokio::time::sleep` under a paused clock, not `advance`, or a re-arming interval is observed to tick once |

**Scope reductions requested by the operator**

| Clause | Change |
|---|---|
| 6.2 | `criterion` benchmarking descoped. Reinstate if the 6.7 real-time budget is missed |
| 6.6, 10.5 | The 80 percent coverage threshold and its tooling are descoped. The named modules still require tests |
