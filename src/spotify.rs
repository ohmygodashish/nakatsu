//! The Spotify Connect side: cache, zeroconf discovery, session, Spirc, and the player
//! event pump that keeps [`NowPlaying`] current.
//!
//! No Spotify Web API call exists here or anywhere else (spec 1.3, validation item 6).
//! All metadata arrives over the authenticated librespot session via `PlayerEvent`.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use librespot_connect::{ConnectConfig, Spirc};
use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::{DeviceType, SessionConfig};
use librespot_core::session::Session;
use librespot_core::SpotifyUri;
use librespot_metadata::audio::item::UniqueFields;
use librespot_playback::config::PlayerConfig;
use librespot_playback::mixer::softmixer::SoftMixer;
use librespot_playback::mixer::{Mixer, MixerConfig};
use librespot_playback::player::{Player, PlayerEvent};
use tokio::sync::broadcast;

use crate::audio::Ring;
use crate::config::Config;
use crate::sink::DiscordSink;

/// Every state change the idle timer machine and the AC-007 notice react to. One channel
/// carries both sides, Spotify and Discord, because the timers only make sense together:
/// `PAUSED` is armed by a Spotify event but only while a voice connection exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    Playing,
    Paused,
    Stopped,
    /// nakatsu became the active Connect device.
    Activated,
    /// Playback moved elsewhere. Not an error condition (SPT-006).
    Deactivated,
    /// A voice connection was established. `occupied` is LIF-004's precondition.
    Bound {
        occupied: bool,
    },
    /// The voice connection is gone, by command, timer, or forced disconnect.
    Released,
    /// Whether a non-bot member is present in the bound channel.
    Listeners(bool),
}

/// Section 4.5, with three amendments forced by the librespot 0.8.0 API:
///   * `track_id` is `SpotifyUri`, not `SpotifyId` (player events carry the former).
///   * `repeat` is split in two, because `RepeatChanged` reports context and track
///     separately and `Spirc` exposes both (VER-004).
///   * `cover_url` replaces `cover_id`: `CoverImage.url` is already a full URL, so the
///     `https://i.scdn.co/image/{id}` construction in section 4.5 is unnecessary.
#[derive(Debug, Clone, Default)]
pub struct NowPlaying {
    pub track_id: Option<SpotifyUri>,
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub duration_ms: Option<u32>,
    pub last_position_ms: u32,
    pub position_at: Option<Instant>,
    pub playing: bool,
    /// ACT-004. Derived from SessionConnected / SessionDisconnected; librespot 0.8.0
    /// exposes no explicit activation event.
    pub activated: bool,
    pub shuffle: bool,
    pub repeat_context: bool,
    pub repeat_track: bool,
}

impl NowPlaying {
    /// Live position derivation, section 4.5.
    pub fn position_ms(&self) -> u32 {
        if self.playing {
            let elapsed = self
                .position_at
                .map(|t| t.elapsed().as_millis() as u32)
                .unwrap_or(0);
            self.last_position_ms.saturating_add(elapsed)
        } else {
            self.last_position_ms
        }
    }

    fn mark(&mut self, position_ms: u32) {
        self.last_position_ms = position_ms;
        self.position_at = Some(Instant::now());
    }
}

pub struct SpotifySession {
    pub spirc: Spirc,
    /// Held so the one gain stage outlives `build` (AUD-010).
    pub mixer: Arc<dyn Mixer>,
    pub session: Session,
}

/// Creates the cache directory with owner-only access (SEC-001, validation item 9).
fn make_cache(cfg: &Config) -> Result<Cache> {
    let dir = &cfg.spotify.cache_dir;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating cache dir {}", dir.display()))?;
    harden(dir)?;
    let files = dir.join("files");
    std::fs::create_dir_all(&files)?;
    harden(&files)?;

    // SPT-003 / SPT-004: `remote_visibility = false` disables credential caching *only*,
    // by passing None as the credentials path. Volume and audio caching stay operative.
    let creds = cfg.spotify.remote_visibility.then(|| dir.clone());
    Cache::new(creds, Some(dir.clone()), Some(files), None).context("opening librespot cache")
}

#[cfg(unix)]
fn harden(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting 0700 on {}", path.display()))
}

#[cfg(windows)]
fn harden(path: &Path) -> Result<()> {
    // ponytail: relies on the default user-profile ACL rather than calling SetNamedSecurityInfo.
    // A directory created under the operator's own profile is already owner-only. If nakatsu
    // is ever run with cache_dir on a shared volume, replace this with an explicit DACL.
    let _ = path;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn harden(_path: &Path) -> Result<()> {
    Ok(())
}

/// AC-005. Deletes the cached credential blob, so the next session build has nothing to
/// resume from and falls back to zeroconf, which is local-network-only by definition.
///
/// Only the credential file goes: the audio and volume caches hold no secret and throwing
/// them away would just cost the operator a re-download.
pub fn forget(cfg: &Config) -> Result<()> {
    let path = cfg.spotify.cache_dir.join("credentials.json");
    match std::fs::remove_file(&path) {
        Ok(()) => {
            tracing::info!("deleted {}", path.display());
            Ok(())
        }
        // Already absent is the desired end state, not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
    }
}

/// Obtains credentials, preferring the cache. With no cached blob, blocks on zeroconf
/// pairing: the operator selects nakatsu in a Spotify client on the same network and no
/// credential is ever typed into nakatsu (SPT-001, AC-002).
///
/// The advertisement lives exactly as long as this call. `Discovery` is dropped the moment
/// a credential arrives, so nakatsu is on mDNS only while it is waiting to be paired; from
/// then on it is visible through the authenticated session instead. Re-pairing therefore
/// means `/forget`, which deletes the blob and shuts Spirc down so the supervisor's rebuild
/// lands back here with nothing to resume from.
pub async fn obtain_credentials(
    cfg: &Config,
    session_cfg: &SessionConfig,
    cache: &Cache,
) -> Result<Credentials> {
    if let Some(creds) = cache.credentials() {
        tracing::info!("using cached Spotify credentials");
        return Ok(creds);
    }

    let device_type: DeviceType = cfg
        .spotify
        .device_type
        .parse()
        .unwrap_or(DeviceType::Speaker);

    // SPT-002: pure-Rust mDNS. `with-dns-sd` would require Avahi on Linux and Bonjour on
    // Windows; `with-libmdns` requires neither.
    let mut discovery = librespot_discovery::Discovery::builder(
        session_cfg.device_id.clone(),
        session_cfg.client_id.clone(),
    )
    .name(cfg.spotify.device_name.clone())
    .device_type(device_type)
    .launch()
    .map_err(|e| anyhow::anyhow!("starting zeroconf advertisement: {e}"))?;

    tracing::info!(
        "advertising `{}` over mDNS. Select it in a Spotify client on this network to pair.",
        cfg.spotify.device_name
    );
    discovery
        .next()
        .await
        .context("zeroconf discovery stream ended before pairing")
}

/// Builds session, player, and Spirc. The custom sink is the only audio destination:
/// no OS backend is initialised anywhere (ARC-002).
pub async fn build(
    cfg: &Config,
    ring: Arc<Ring>,
    cancel: Arc<AtomicBool>,
) -> Result<(
    SpotifySession,
    impl std::future::Future<Output = ()>,
    tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
)> {
    let session_cfg = SessionConfig::default();
    let cache = make_cache(cfg)?;
    let credentials = obtain_credentials(cfg, &session_cfg, &cache).await?;

    let session = Session::new(session_cfg, Some(cache));

    // AUD-010 / AUD-011: one gain stage, in librespot. The same mixer instance goes to both
    // `Player::new` (as the soft volume getter) and `Spirc::new`, so `/volume` and the
    // Spotify slider are a single value. Songbird track volume is never touched.
    let mixer: Arc<dyn Mixer> = Arc::new(SoftMixer::open(MixerConfig::default())?);
    mixer.set_volume(crate::config::spirc_volume(cfg.spotify.initial_volume));

    let player = Player::new(
        PlayerConfig::default(),
        session.clone(),
        mixer.get_soft_volume(),
        // AUD-006 as implemented: there is nothing to "request". `AudioFormat` reaches
        // librespot only through `audio_backend::find`, which builds the stock OS sinks we
        // deliberately never use. Our sink owns the choice, and it converts the incoming
        // f64 packets straight to f32 so that what reaches songbird's RawAdapter is already
        // in its native format with no further conversion stage.
        move || {
            Box::new(DiscordSink::new(ring, cancel).expect("building resampler"))
                as Box<dyn librespot_playback::audio_backend::Sink>
        },
    );
    let events = player.get_player_event_channel();

    let connect_cfg = ConnectConfig {
        name: cfg.spotify.device_name.clone(),
        device_type: cfg
            .spotify
            .device_type
            .parse()
            .unwrap_or(DeviceType::Speaker),
        initial_volume: crate::config::spirc_volume(cfg.spotify.initial_volume),
        ..Default::default()
    };

    let (spirc, task) = Spirc::new(
        connect_cfg,
        session.clone(),
        credentials,
        player,
        mixer.clone(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("starting Spirc: {e}"))?;

    Ok((
        SpotifySession {
            spirc,
            mixer,
            session,
        },
        task,
        events,
    ))
}

/// Continuously updates `state` from the player event stream and signals ring flushes.
/// Nothing is ever posted to Discord from here (PAT-005, AC-031).
pub async fn pump_events(
    mut events: tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
    state: Arc<Mutex<NowPlaying>>,
    ring: Arc<Ring>,
    tx: broadcast::Sender<AppEvent>,
) {
    while let Some(ev) = events.recv().await {
        let mut np = state.lock().unwrap();
        match ev {
            // FLS-001 / FLS-002. Buffered audio belongs to content that is no longer
            // current, so retaining it would be audibly wrong.
            PlayerEvent::TrackChanged { audio_item } => {
                ring.flush();
                np.track_id = Some(audio_item.track_id.clone());
                np.title = Some(audio_item.name.clone());
                np.duration_ms = Some(audio_item.duration_ms);
                np.cover_url = audio_item.covers.first().map(|c| c.url.clone());
                match &audio_item.unique_fields {
                    UniqueFields::Track { artists, album, .. } => {
                        np.artists = artists.iter().map(|a| a.name.clone()).collect();
                        np.album = Some(album.clone());
                    }
                    UniqueFields::Episode { show_name, .. } => {
                        np.artists = vec![show_name.clone()];
                        np.album = None;
                    }
                    UniqueFields::Local { artists, album, .. } => {
                        np.artists = artists.clone().into_iter().collect();
                        np.album = album.clone();
                    }
                }
            }
            PlayerEvent::Seeked { position_ms, .. } => {
                ring.flush();
                np.mark(position_ms);
            }

            // FLS-004: deliberately no flush on pause or stop. librespot has already counted
            // the buffered audio as played; discarding it would drift the position on every
            // pause/resume cycle.
            PlayerEvent::Playing { position_ms, .. } => {
                np.playing = true;
                np.mark(position_ms);
                let _ = tx.send(AppEvent::Playing);
            }
            PlayerEvent::Paused { position_ms, .. } => {
                np.playing = false;
                np.mark(position_ms);
                let _ = tx.send(AppEvent::Paused);
            }
            PlayerEvent::Stopped { .. } => {
                np.playing = false;
                let _ = tx.send(AppEvent::Stopped);
            }
            PlayerEvent::PositionCorrection { position_ms, .. }
            | PlayerEvent::PositionChanged { position_ms, .. } => np.mark(position_ms),

            // ACT-004. There is no explicit activation event in librespot 0.8.0.
            PlayerEvent::SessionConnected { .. } => {
                np.activated = true;
                let _ = tx.send(AppEvent::Activated);
            }
            PlayerEvent::SessionDisconnected { .. } => {
                np.activated = false;
                np.playing = false;
                let _ = tx.send(AppEvent::Deactivated);
            }

            PlayerEvent::ShuffleChanged { shuffle } => np.shuffle = shuffle,
            PlayerEvent::RepeatChanged { context, track } => {
                np.repeat_context = context;
                np.repeat_track = track;
            }
            _ => {}
        }
    }
    tracing::warn!("player event stream ended");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn position_advances_only_while_playing() {
        let mut np = NowPlaying {
            playing: false,
            last_position_ms: 5_000,
            position_at: Some(Instant::now() - Duration::from_secs(2)),
            ..Default::default()
        };
        assert_eq!(np.position_ms(), 5_000, "paused position must be frozen");

        np.playing = true;
        let p = np.position_ms();
        assert!(
            (6_900..=7_200).contains(&p),
            "playing position should advance, got {p}"
        );
    }

    #[test]
    fn position_survives_a_missing_timestamp() {
        let np = NowPlaying {
            playing: true,
            last_position_ms: 42,
            position_at: None,
            ..Default::default()
        };
        assert_eq!(np.position_ms(), 42);
    }
}
