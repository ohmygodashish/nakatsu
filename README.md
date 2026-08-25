# nakatsu

A self-hosted Discord bot, written in Rust, that registers itself as a **Spotify Connect
device**. Select nakatsu from the device list in any Spotify client and the audio is streamed
from Spotify's servers, decoded in-process, and transmitted into a Discord voice channel.

nakatsu is not a music-search bot. It accepts no song requests, keeps no queue, and resolves no
search terms. It behaves as a network speaker: your Spotify client picks the content, nakatsu
renders it into voice chat. Whatever you can play in Spotify, including podcasts, local files
synced to your library, and Spotify-only playlists, plays through nakatsu with no extra work.

> **Read [Legal and risk](#legal-and-risk) before running this.** nakatsu uses a
> reverse-engineered Spotify client and rebroadcasts audio beyond the account holder. Both
> contravene the Spotify Terms of Service, and account suspension is a possible consequence.

## Table of contents

- [How it works](#how-it-works)
- [Project status](#project-status)
- [Requirements](#requirements)
- [Build](#build)
- [Discord bot setup](#discord-bot-setup)
- [Configuration](#configuration)
- [First run and pairing](#first-run-and-pairing)
- [Commands](#commands)
- [Troubleshooting](#troubleshooting)
- [Legal and risk](#legal-and-risk)
- [Documentation](#documentation)

## How it works

Spotify offers no official way to register a device that yields raw audio. The Web API can only
read and control existing devices, and the Web Playback SDK decodes through Widevine, which
protects the PCM from capture. librespot is the only implementation that both registers as a
Connect device and hands back decodable audio, which is why this project exists in the shape it
does.

librespot is embedded as a **library**, not spawned as a subprocess. Audio flows through a
custom sink that replaces every operating-system audio backend, so nothing is ever routed
through ALSA, PulseAudio, WASAPI, or CoreAudio.

```
Spotify servers
      |
      v
  librespot  (decodes Ogg Vorbis at 44100 Hz, on its own synchronous thread)
      |
      v
  custom sink  (f64 to f32, resamples 44100 -> 48000 via rubato)
      |
      v
  bounded ring buffer  (300 ms by default; this is the pipeline's only clock)
      |
      +--> Null Pacer   when no voice channel is bound: drains and discards at real time
      |
      +--> Voice Reader when bound: feeds songbird, which encodes Opus and sends to Discord
```

The single interesting design decision is that **the ring buffer is bounded and that is what
keeps time**. With a real sound card, the hardware clock throttles the decoder. A custom sink
has no such clock, so if nothing drained the buffer it would fill, the writer would block, and
your Spotify client would appear frozen mid-track. The Null Pacer exists to prevent exactly
that: when no one is listening, audio is still drained at real-time rate and thrown away, so
Spotify behaves completely normally. Binding to a voice channel is therefore a handoff of the
drain role, not a start operation.

## Project status

**Milestones 1 through 3 of 4 are complete.** The audio path, the full command surface, the
three idle timers, session recovery, and clean shutdown are all built. What is left is
integration tests and CI.

None of it has been run against a live Spotify account or a live Discord gateway. Every claim
below rests on the compiler and 40 unit tests.

| Milestone | Contents | Status |
|---|---|---|
| 1 | Config, rustls provider, zeroconf pairing, ring buffer, sink, Null Pacer, `/speaker on`, `/speaker off` | Done |
| 2 | Transport commands, activation policy, `/nowplaying`, `/status` | Done |
| 3 | Idle timers, session supervisor, `/forget`, clean shutdown | Done |
| 4 | Integration tests, CI matrix | Not started |

If you run it today you get a working Spotify Connect speaker in Discord. You control playback
from your Spotify client, which is the intended usage anyway; the slash commands are a
convenience layer on top.

## Requirements

| Requirement | Notes |
|---|---|
| **Spotify Premium** | Mandatory. Connect playback via librespot does not work on Free accounts, at all |
| Rust 1.85 or newer | Minimum imposed by librespot 0.8.0 |
| A Discord bot application | Free. Walked through below |
| libopus, or cmake and a C compiler | See the table below |
| Local network access at first pairing | Only for the initial zeroconf handshake |

### Platform prerequisites

The audio encoder needs libopus. The build finds it via `pkgconf`, and falls back to compiling
it from source with cmake when it cannot.

| Platform | Install |
|---|---|
| **Windows** | [cmake](https://cmake.org/download/) plus **MSVC Build Tools** with the C++ workload. There is no system libopus on Windows, so the source build is unavoidable |
| **Debian / Ubuntu** | `sudo apt install libopus-dev pkgconf` (or install `cmake` instead and let it build from source) |
| **Fedora** | `sudo dnf install opus-devel pkgconf` |
| **macOS** | `brew install opus pkgconf` (or `brew install cmake`) |

### A note on WSL2

WSL2's default NAT networking blocks mDNS from reaching other devices on your LAN, so Spotify
Connect pairing will not work from inside WSL2. Either enable **mirrored networking mode** in
`.wslconfig` (Windows 11 22H2 or newer), or run nakatsu natively on Windows, which is the
recommended path. Building and running the test suite inside WSL2 is fine; only pairing breaks.

## Build

```bash
git clone <your-fork-url> nakatsu
cd nakatsu
cargo build --release
```

The binary lands at `target/release/nakatsu` (or `nakatsu.exe`).

`Cargo.lock` is committed and pins a transitive dependency (`vergen` at 9.0.6) that
`librespot-core`'s build script requires. **Do not regenerate the lockfile** unless you are
prepared to re-pin it; a fresh resolve reintroduces a build failure. See CON-015 in the
architecture spec.

To run the tests:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

---

## Discord bot setup

nakatsu needs two values from Discord: a **bot token** and a **guild ID**. Getting them means
creating a bot application, setting three toggles that default the wrong way, and inviting it
with the right two scopes.

**Full walkthrough: [`docs/setup-discord.md`](docs/setup-discord.md)**

The short version, if you have done this before:

1. Create an application at https://discord.com/developers/applications and copy the
   **Application ID**.
2. **Bot** tab: **Reset Token** and copy it (shown once). Turn **Public Bot** off. Leave all
   three privileged intents off; nakatsu needs none of them.
3. **Installation** tab: **Guild Install** only, not User Install.
4. Invite with scopes `bot` and `applications.commands`, and permissions `Connect` + `Speak`
   (`permissions=3145728`).
5. Enable Developer Mode in the Discord client, then right-click your server and
   **Copy Server ID**.

If `/speaker on` later reports a missing permission, check channel-level permission overrides
first; that is the most common cause and it is covered in Section F of the walkthrough.

## Configuration

Copy the example and fill in the two values you just collected:

```bash
cp nakatsu.example.toml nakatsu.toml
```

```toml
[discord]
token    = "MTIzNDU2Nzg5MDEyMzQ1Njc4.GaBcDe.FgHiJkLmNoPqRsTuVwXyZ"  # Section B
guild_id = 123456789012345678                                       # Section E, bare number

[spotify]
device_name       = "nakatsu"   # what appears in your Spotify device list
device_type       = "speaker"   # icon only: speaker, computer, smartphone, tv, avr
initial_volume    = 100         # 0-100
remote_visibility = true        # see below
cache_dir         = "./cache"   # created with owner-only permissions

[audio]
buffer_depth_ms = 300           # lower is tighter sync, higher is more jitter margin

[timers]
empty_channel_secs = 60
paused_secs        = 300
transferred_secs   = 10

[text]
# notify_channel_id = 123456789012345678   # optional
```

`guild_id` is a TOML integer, so it takes no quotes. `token` is a string, so it does.

**`remote_visibility`** controls credential caching. With `true` (the default), nakatsu stores
the credential blob it receives during pairing, so the device stays visible in your Spotify
device list from any network, not just your LAN. With `false`, nothing is written to disk and
nakatsu is discoverable only from the local network, requiring a fresh zeroconf pairing every
time it restarts.

`nakatsu.toml` and `cache/` are both gitignored. The Discord bot token is the only secret in
the entire project; there is no Spotify client ID, client secret, or redirect URI, because
nakatsu makes no Spotify Web API calls whatsoever.

A different config path can be passed as the first argument:

```bash
./nakatsu /path/to/other.toml
```

## First run and pairing

```bash
cargo run --release
```

1. On Windows, a firewall prompt appears asking to allow inbound UDP on port 5353. **Accept
   it.** That port is mDNS, which is how Spotify Connect discovers devices on your network.
   Denying it means nakatsu never appears in your device list.
2. Open Spotify on a phone or desktop **on the same network** and start playing something.
3. Open the device picker (the speaker icon). **nakatsu** should be listed. Select it.
4. Audio is now flowing to nakatsu, and being discarded, because no voice channel is bound.
   Your Spotify progress bar advances normally. This is intended behaviour.
5. Join a voice channel in Discord and run `/speaker on`.

You are never asked for Spotify credentials. Pairing happens over the local network using
Spotify's own zeroconf handshake, and nakatsu only ever sees a derived credential blob.

## Commands

Implemented now:

| Command | Behaviour |
|---|---|
| `/speaker on` | Binds audio output to the voice channel you are currently in |
| `/speaker off` | Releases the voice channel. The Spotify Connect device stays visible |
| `/play`, `/pause`, `/next`, `/prev` | Transport control, mirrored to the Spotify client |
| `/volume <0-100>` | Absolute volume. There is exactly one gain stage, inside librespot, so the Spotify slider and Discord output are always the same value |
| `/shuffle <on\|off>` | Shuffle state |
| `/repeat <off\|context\|track>` | Repeat state. Three-state, because librespot exposes track repeat separately from context repeat |
| `/nowplaying` | Title, artist, album, duration, cover art |
| `/status` | Voice state, activation state, buffer occupancy, armed idle timer |
| `/forget` | Deletes the cached credential blob and rebuilds the session |

Every transport command carries an activation policy. If nakatsu is not the device Spotify is
currently pointed at, `/pause`, `/next`, `/prev`, `/volume`, `/shuffle`, and `/repeat` take
over the session and say so; `/play` refuses instead, because taking over would yank audio off
whichever device is actually playing. No transport command ever fails silently.

nakatsu releases the voice channel on its own once nobody is listening. Three timers run
independently, and whichever expires first disconnects; the Spotify device stays visible
either way.

| Timer | Condition | Default |
|---|---|---|
| `EMPTY_CHANNEL` | No non-bot member in the bound channel | 60 s |
| `PAUSED` | Playback paused, stopped, or never started | 300 s |
| `TRANSFERRED` | Playback moved to another Connect device | 10 s |

All three are configurable under `[timers]`. `/status` names the armed one and its remaining
time. If the host sleeps, the Spotify session is rebuilt automatically with backoff and the
voice connection is restored.

Nothing is ever posted to a channel automatically. Track changes produce no messages.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| nakatsu never appears in the Spotify device list | mDNS is not reaching your client. Check the UDP 5353 firewall rule, confirm both machines are on the same subnet, and see the WSL2 note above |
| Appears in the list, but selecting it does nothing | Almost always a Free account. Connect playback via librespot requires Premium |
| Spotify freezes mid-track | Should be impossible by design; the Null Pacer prevents it. If it happens, file it with logs, because it means a consumer stopped draining |
| `/speaker` does not appear in Discord | The `applications.commands` scope was missing from the invite. Re-run the invite URL from Section D |
| `/speaker on` says a permission is missing | Check channel-level overrides first, per Section F |
| Bot joins but nobody hears anything | Check whether it is server-muted. nakatsu warns about this on bind, because it is otherwise invisible |
| Audio stutters or crackles | Raise `buffer_depth_ms`. 300 ms is tuned for an otherwise idle host |
| Build fails on `libopus_sys` | Neither libopus nor cmake is present. See platform prerequisites |
| Build fails in `librespot-core`'s build script | Your `Cargo.lock` lost the `vergen` 9.0.6 pin. Restore the committed lockfile |
| `CryptoProvider` panic at startup | Two rustls crypto providers in the tree. `cargo tree \| grep aws-lc-rs` should be empty |

## Legal and risk

Read this section in full before deciding to run nakatsu.

**Spotify Premium is mandatory.** Connect playback through librespot does not function on Free
accounts. This is not a limitation nakatsu can work around.

**nakatsu contravenes the Spotify Terms of Service, in two distinct ways.** It uses librespot,
a reverse-engineered client rather than an officially sanctioned one. And it rebroadcasts
audio to listeners other than the account holder. Either alone is a violation; together they
are not a grey area.

**Account suspension is a possible consequence.** Spotify can and does terminate accounts for
Terms of Service violations. Nobody involved in this project can tell you how likely that is
for your account, and there is no appeal process worth relying on. If losing your Spotify
account, its playlists, and its listening history would genuinely hurt, do not run this.

**Mitigation is restriction to private use.** nakatsu must not be publicly listed, submitted
for Discord bot verification, distributed as a hosted service, or operated for anyone beyond
you and a small number of people you know. Keeping **Public Bot** off in Section B.2 is the
concrete enforcement of this. The project is deliberately single-guild for the same reason.

Discord's own Developer Terms of Service present no specific conflict. Standard bot operation
is all that is involved on that side.

You are the operator. This is your decision and your risk.

## Documentation

| Document | Contents |
|---|---|
| [`docs/setup-discord.md`](docs/setup-discord.md) | Step-by-step Discord Developer Portal walkthrough: creating the application, generating the token, install contexts, scopes, permission bitfields, and channel overrides |
| [`docs/spec-architecture.md`](docs/spec-architecture.md) | The full architecture specification: requirements, constraints, interfaces, acceptance criteria, and the rationale behind each design decision |
| [`docs/spec-verification.md`](docs/spec-verification.md) | What the pinned libraries actually provide, verified against their sources, plus the findings that only surfaced at build time |

## License

See [LICENSE](LICENSE).
