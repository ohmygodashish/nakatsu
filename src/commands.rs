//! Transport and information commands, plus the section 9.4 activation dispatcher.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use librespot_connect::Spirc;
use serenity::all::{
    ChannelId, CommandInteraction, CommandOptionType, CreateCommand, CreateCommandOption,
    CreateEmbed, CreateInteractionResponseMessage, GuildId, ResolvedValue,
};
use serenity::client::Context;

use tokio::sync::broadcast;

use crate::audio::AudioHub;
use crate::config::Config;
use crate::spotify::{AppEvent, NowPlaying, SpotifySession};
use crate::timers::Idle;

/// Section 3.6. What a transport command does when nakatsu is not the active device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InactivePolicy {
    /// ACT-002. `/play` only.
    Refuse,
    /// ACT-003. Everything else.
    Steal,
}

/// The `Spirc` surface the command layer touches. It exists so the activation dispatcher
/// is testable without a Spotify account (spec 6.1 and 6.3).
pub trait Transport {
    fn activate(&self) -> Result<()>;
    fn play(&self) -> Result<()>;
    fn pause(&self) -> Result<()>;
    fn next(&self) -> Result<()>;
    fn prev(&self) -> Result<()>;
    fn set_volume(&self, volume: u16) -> Result<()>;
    fn shuffle(&self, on: bool) -> Result<()>;
    fn repeat(&self, on: bool) -> Result<()>;
    fn repeat_track(&self, on: bool) -> Result<()>;
}

/// Section 9.4. Runs `action` under the activation policy, returning `true` when
/// activation had to be stolen so the caller can say so.
pub fn dispatch<S: Transport>(
    spirc: &S,
    activated: bool,
    policy: InactivePolicy,
    action: impl FnOnce(&S) -> Result<()>,
) -> Result<bool> {
    let mut stole = false;
    // ACT-001: activation is decided before the command runs, never after.
    if !activated {
        match policy {
            // ACT-002 / ACT-005. Every `Spirc` transport method is a documented no-op
            // while inactive, so refusing without a reply is indistinguishable from a
            // broken bot.
            InactivePolicy::Refuse => anyhow::bail!(
                "nakatsu is not the active Spotify device. \
                 Select **nakatsu** in your Spotify device list, then try again."
            ),
            InactivePolicy::Steal => {
                spirc.activate()?;
                stole = true;
            }
        }
    }
    action(spirc)?;
    Ok(stole)
}

/// Spec 4.1.2 [A-1.1]. Three states over two independent librespot flags.
pub fn set_repeat<S: Transport>(spirc: &S, state: &str) -> Result<()> {
    match state {
        // Both must be cleared: leaving `repeat_track` set would keep looping one track
        // while reporting repeat as off.
        "off" => {
            spirc.repeat(false)?;
            spirc.repeat_track(false)
        }
        "context" => spirc.repeat(true),
        "track" => spirc.repeat_track(true),
        other => anyhow::bail!("Unknown repeat state `{other}`. Use off, context, or track."),
    }
}

/// `m:ss`, widening to `h:mm:ss` past an hour.
pub fn fmt_ms(ms: u32) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The facts AC-032 requires `/status` to report, gathered by the caller so the
/// rendering stays pure and testable.
pub struct Status {
    /// The channel songbird holds a call in. Independent of the drain role: songbird can
    /// still be connected after the Voice Reader has gone away.
    pub channel: Option<ChannelId>,
    /// Whether the Voice Reader holds the drain role (PAT-001). Only both together mean
    /// audio is actually reaching Discord, so `/status` reports them separately rather
    /// than collapsing "no call" and "no reader" into one misleading "not bound".
    pub draining: bool,
    pub activated: bool,
    pub playing: bool,
    pub occupancy_ms: u32,
    pub buffer_depth_ms: u32,
    /// Armed idle timer and its remaining duration.
    pub timer: Option<(&'static str, Duration)>,
    pub remote_visibility: bool,
}

pub fn status_text(s: &Status) -> String {
    let voice = match (s.channel, s.draining) {
        (Some(c), true) => format!("bound to <#{c}>"),
        (Some(c), false) => {
            format!("in <#{c}> but the drain role was lost, so nobody can hear it")
        }
        (None, true) => "drain role held with no voice call; run `/speaker on` again".into(),
        (None, false) => "not bound".into(),
    };
    let timer = match s.timer {
        Some((name, left)) => format!("{name}, {} remaining", fmt_ms(left.as_millis() as u32)),
        None => "none".into(),
    };
    format!(
        "**Voice:** {voice}\n\
         **Spotify:** {} device, {}\n\
         **Buffer:** {} ms of {} ms\n\
         **Idle timer:** {timer}\n\
         **Remote visibility:** {}",
        if s.activated { "active" } else { "inactive" },
        if s.playing {
            "playing"
        } else {
            "paused or stopped"
        },
        s.occupancy_ms,
        s.buffer_depth_ms,
        if s.remote_visibility { "on" } else { "off" },
    )
}

/// Spec 4.1.2 [A-1.1]: two librespot flags, one user-facing state.
pub fn repeat_label(context: bool, track: bool) -> &'static str {
    match (context, track) {
        // Track repeat wins: it is what the listener actually hears.
        (_, true) => "track",
        (true, false) => "context",
        (false, false) => "off",
    }
}

impl Transport for Spirc {
    fn activate(&self) -> Result<()> {
        Ok(Spirc::activate(self)?)
    }
    fn play(&self) -> Result<()> {
        Ok(Spirc::play(self)?)
    }
    fn pause(&self) -> Result<()> {
        Ok(Spirc::pause(self)?)
    }
    fn next(&self) -> Result<()> {
        Ok(Spirc::next(self)?)
    }
    fn prev(&self) -> Result<()> {
        Ok(Spirc::prev(self)?)
    }
    fn set_volume(&self, volume: u16) -> Result<()> {
        Ok(Spirc::set_volume(self, volume)?)
    }
    fn shuffle(&self, on: bool) -> Result<()> {
        Ok(Spirc::shuffle(self, on)?)
    }
    fn repeat(&self, on: bool) -> Result<()> {
        Ok(Spirc::repeat(self, on)?)
    }
    fn repeat_track(&self, on: bool) -> Result<()> {
        Ok(Spirc::repeat_track(self, on)?)
    }
}

/// Everything the command layer reads. Inserted into serenity's `TypeMap` at startup.
pub struct Shared {
    pub hub: Arc<AudioHub>,
    pub guild_id: GuildId,
    pub state: Arc<Mutex<NowPlaying>>,
    /// Swapped wholesale by the supervisor on session rebuild (LIF-006), so every command
    /// must read it fresh rather than caching a `Spirc`.
    pub spot: Arc<Mutex<Arc<SpotifySession>>>,
    pub cfg: Config,
    pub idle: Arc<Mutex<Idle>>,
    pub events: broadcast::Sender<AppEvent>,
}

impl serenity::prelude::TypeMapKey for Shared {
    type Value = Arc<Shared>;
}

fn sub(name: &str, description: &str) -> CreateCommandOption {
    CreateCommandOption::new(CommandOptionType::SubCommand, name, description)
}

/// GUD-001. Registered guild-scoped, so changes propagate immediately.
pub fn register() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("speaker")
            .description("Bind or release nakatsu's voice output")
            .add_option(sub("on", "Bind audio output to your current voice channel"))
            .add_option(sub(
                "off",
                "Release the voice connection. The Spotify device stays visible",
            )),
        CreateCommand::new("play").description("Resume playback on nakatsu"),
        CreateCommand::new("pause").description("Pause playback"),
        CreateCommand::new("next").description("Skip to the next track"),
        CreateCommand::new("prev").description("Go back to the previous track"),
        CreateCommand::new("volume")
            .description("Set the playback volume")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "level", "0 to 100")
                    .required(true)
                    .min_int_value(0)
                    .max_int_value(100),
            ),
        CreateCommand::new("shuffle")
            .description("Turn shuffle on or off")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "state", "on or off")
                    .required(true)
                    .add_string_choice("on", "on")
                    .add_string_choice("off", "off"),
            ),
        CreateCommand::new("repeat")
            .description("Set the repeat mode")
            .add_option(
                // Three states, not two: librespot exposes context and track repeat
                // independently (VER-004, spec 4.1.2 [A-1.1]).
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "state",
                    "off, context or track",
                )
                .required(true)
                .add_string_choice("off", "off")
                .add_string_choice("context", "context")
                .add_string_choice("track", "track"),
            ),
        CreateCommand::new("nowplaying").description("Show the current track"),
        CreateCommand::new("forget")
            .description("Delete the saved Spotify credentials and re-pair over the local network"),
        CreateCommand::new("status").description("Show nakatsu's voice, Spotify and buffer state"),
    ]
}

/// One transport command, resolved from its option values, ready for the dispatcher.
type Action = Box<dyn FnOnce(&Spirc) -> Result<()>>;

fn text(s: impl Into<String>) -> CreateInteractionResponseMessage {
    CreateInteractionResponseMessage::new().content(s)
}

/// ACT-003: stealing is announced, so an operator who did not expect nakatsu to take
/// over the Spotify session learns that it did.
fn transport_reply(done: &str, stole: bool) -> CreateInteractionResponseMessage {
    let mut s = done.to_string();
    if stole {
        s.push_str("\n-# nakatsu took over as the active Spotify device.");
    }
    text(s)
}

/// Routes one interaction. `Err` is replied ephemerally by the caller, which is how
/// ACT-005 is satisfied for every failure path at once.
pub async fn handle(
    ctx: &Context,
    shared: &Arc<Shared>,
    cmd: &CommandInteraction,
) -> Result<CreateInteractionResponseMessage> {
    let guild_id = cmd.guild_id.context("nakatsu only works inside a guild")?;
    let opts = cmd.data.options();
    let name = cmd.data.name.as_str();

    // Voice binding first: it is the only command that works while Spotify is elsewhere.
    match (name, opts.first().map(|o| o.name)) {
        ("speaker", Some("on")) => {
            use crate::discord::BindOutcome::*;
            return Ok(
                match crate::discord::speaker_on(
                    ctx,
                    &shared.hub,
                    guild_id,
                    shared.guild_id,
                    cmd.user.id,
                )
                .await?
                {
                    Bound { channel, warnings } => {
                        // LIF-003 and LIF-004 both arm at this moment, and only this one.
                        let _ = shared.events.send(AppEvent::Bound {
                            occupied: crate::discord::has_listeners(ctx, guild_id, channel),
                        });
                        let mut s = format!(
                            "Bound to <#{channel}>. Select **nakatsu** in your Spotify device list."
                        );
                        for w in warnings {
                            s.push_str("\n:warning: ");
                            s.push_str(&w);
                        }
                        text(s)
                    }
                    Moved { channel } => text(format!("Moved to <#{channel}>.")),
                    AlreadyBound { channel } => text(format!("Already bound to <#{channel}>.")),
                },
            );
        }
        ("speaker", Some("off")) => {
            crate::discord::speaker_off(&*manager(ctx).await, guild_id).await?;
            return Ok(text(
                "Released the voice channel. nakatsu is still in your Spotify device list.",
            ));
        }
        _ => {}
    }

    // Both guards are released before any await; these are std mutexes.
    let np = shared.state.lock().unwrap().clone();
    let spot = shared.spot.lock().unwrap().clone();
    let spirc = &spot.spirc;
    use InactivePolicy::{Refuse, Steal};

    let (policy, action): (_, Action) = match name {
        // ACT-002: `/play` is the one command whose precondition is that nakatsu is
        // *not* already playing, so stealing would yank audio off another device.
        "play" => (Refuse, Box::new(|s: &Spirc| Transport::play(s))),
        "pause" => (Steal, Box::new(|s: &Spirc| Transport::pause(s))),
        "next" => (Steal, Box::new(|s: &Spirc| Transport::next(s))),
        "prev" => (Steal, Box::new(|s: &Spirc| Transport::prev(s))),
        "volume" => {
            let level = match opts.first().map(|o| &o.value) {
                Some(ResolvedValue::Integer(i)) => *i,
                _ => anyhow::bail!("`/volume` needs a level between 0 and 100."),
            };
            // Discord enforces the range, but a stale command definition would not.
            let level = u8::try_from(level.clamp(0, 100)).unwrap_or(100);
            let v = crate::config::spirc_volume(level);
            (
                Steal,
                Box::new(move |s: &Spirc| Transport::set_volume(s, v)),
            )
        }
        "shuffle" => {
            let on = matches!(
                opts.first().map(|o| &o.value),
                Some(ResolvedValue::String("on"))
            );
            (Steal, Box::new(move |s: &Spirc| Transport::shuffle(s, on)))
        }
        "repeat" => {
            let state = match opts.first().map(|o| &o.value) {
                Some(ResolvedValue::String(s)) => s.to_string(),
                _ => anyhow::bail!("`/repeat` needs a state: off, context or track."),
            };
            (Steal, Box::new(move |s: &Spirc| set_repeat(s, &state)))
        }

        "nowplaying" => return Ok(nowplaying(&np)),
        // AC-005. Deleting the blob alone changes nothing until the session restarts, so
        // shut the current Spirc down and let the supervisor rebuild it: with no cached
        // credentials, `build` falls through to zeroconf, which is local-network-only.
        "forget" => {
            crate::spotify::forget(&shared.cfg)?;
            spirc.shutdown().ok();
            return Ok(text(
                "Deleted the saved Spotify credentials and restarted the session. \
                 nakatsu is now discoverable only from this local network; select it in \
                 a Spotify client here to pair again.",
            ));
        }
        "status" => return Ok(text(status_text(&gather_status(ctx, shared, &np).await))),
        _ => anyhow::bail!("Unknown command."),
    };

    let stole = dispatch(spirc, np.activated, policy, action)?;
    let done = match name {
        "play" => "Playing.".to_string(),
        "pause" => "Paused.".to_string(),
        "next" => "Skipped.".to_string(),
        "prev" => "Went back.".to_string(),
        "volume" => match opts.first().map(|o| &o.value) {
            Some(ResolvedValue::Integer(i)) => format!("Volume set to {i}%."),
            _ => "Volume set.".to_string(),
        },
        "shuffle" => match opts.first().map(|o| &o.value) {
            Some(ResolvedValue::String(s)) => format!("Shuffle {s}."),
            _ => "Shuffle set.".to_string(),
        },
        _ => match opts.first().map(|o| &o.value) {
            Some(ResolvedValue::String(s)) => format!("Repeat set to {s}."),
            _ => "Repeat set.".to_string(),
        },
    };
    Ok(transport_reply(&done, stole))
}

/// AC-030. Every field comes from the player event stream; no Web API call and no image
/// upload happens here (spec 4.5).
fn nowplaying(np: &NowPlaying) -> CreateInteractionResponseMessage {
    let Some(title) = np.title.clone() else {
        return CreateInteractionResponseMessage::new()
            .content("Nothing is loaded. Start playback from a Spotify client.")
            .ephemeral(true);
    };

    let elapsed = match np.duration_ms {
        Some(d) => format!("{} / {}", fmt_ms(np.position_ms().min(d)), fmt_ms(d)),
        None => fmt_ms(np.position_ms()),
    };
    let mut embed = CreateEmbed::new()
        .title(title)
        .description(if np.artists.is_empty() {
            "Unknown artist".to_string()
        } else {
            np.artists.join(", ")
        })
        .field(
            "Album",
            np.album.clone().unwrap_or_else(|| "-".into()),
            true,
        )
        .field("Duration", elapsed, true)
        .field("State", if np.playing { "Playing" } else { "Paused" }, true)
        .field("Shuffle", if np.shuffle { "on" } else { "off" }, true)
        .field(
            "Repeat",
            repeat_label(np.repeat_context, np.repeat_track),
            true,
        );
    // Already a complete URL (spec 4.5 [A-1.1]); nothing is constructed from a cover id.
    if let Some(url) = &np.cover_url {
        embed = embed.thumbnail(url);
    }
    CreateInteractionResponseMessage::new().embed(embed)
}

async fn manager(ctx: &Context) -> Arc<songbird::Songbird> {
    songbird::get(ctx)
        .await
        .expect("songbird registered at client build")
}

async fn gather_status(ctx: &Context, shared: &Arc<Shared>, np: &NowPlaying) -> Status {
    Status {
        channel: crate::discord::bound_channel(&*manager(ctx).await, shared.guild_id).await,
        draining: shared.hub.voice_bound(),
        activated: np.activated,
        playing: np.playing,
        occupancy_ms: shared.hub.ring.occupancy_ms(),
        buffer_depth_ms: shared.cfg.audio.buffer_depth_ms,
        timer: shared.idle.lock().unwrap().armed().map(|(name, at)| {
            (
                name,
                at.saturating_duration_since(tokio::time::Instant::now()),
            )
        }),
        remote_visibility: shared.cfg.spotify.remote_visibility,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records every call in order, so tests assert on ordering as well as occurrence.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn log(&self, s: &str) -> Result<()> {
            self.calls.borrow_mut().push(s.into());
            Ok(())
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Transport for Fake {
        fn activate(&self) -> Result<()> {
            self.log("activate")
        }
        fn play(&self) -> Result<()> {
            self.log("play")
        }
        fn pause(&self) -> Result<()> {
            self.log("pause")
        }
        fn next(&self) -> Result<()> {
            self.log("next")
        }
        fn prev(&self) -> Result<()> {
            self.log("prev")
        }
        fn set_volume(&self, volume: u16) -> Result<()> {
            self.log(&format!("set_volume({volume})"))
        }
        fn shuffle(&self, on: bool) -> Result<()> {
            self.log(&format!("shuffle({on})"))
        }
        fn repeat(&self, on: bool) -> Result<()> {
            self.log(&format!("repeat({on})"))
        }
        fn repeat_track(&self, on: bool) -> Result<()> {
            self.log(&format!("repeat_track({on})"))
        }
    }

    #[test]
    fn refuse_when_inactive_neither_activates_nor_acts() {
        // ACT-002 and AC-019.
        let f = Fake::default();
        let err = dispatch(&f, false, InactivePolicy::Refuse, |s| s.play()).unwrap_err();
        assert!(f.calls().is_empty(), "nothing may run: {:?}", f.calls());
        // ACT-005 / AC-021: the refusal must name the cause, not fail silently.
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("device"),
            "refusal must explain the inactive state, got {msg:?}"
        );
    }

    #[test]
    fn steal_when_inactive_activates_before_acting() {
        // ACT-003 and AC-020. Order matters: activating after the action is a no-op.
        let f = Fake::default();
        let stole = dispatch(&f, false, InactivePolicy::Steal, |s| s.pause()).unwrap();
        assert!(stole);
        assert_eq!(f.calls(), vec!["activate", "pause"]);
    }

    #[test]
    fn active_device_never_activates_under_either_policy() {
        for policy in [InactivePolicy::Refuse, InactivePolicy::Steal] {
            let f = Fake::default();
            let stole = dispatch(&f, true, policy, |s| s.next()).unwrap();
            assert!(!stole, "{policy:?} reported a steal it did not perform");
            assert_eq!(f.calls(), vec!["next"], "{policy:?}");
        }
    }

    #[test]
    fn repeat_off_clears_both_states() {
        // Spec 4.1.2 [A-1.1]: `off` must clear track repeat too, or `track` -> `off`
        // silently leaves the track looping.
        let f = Fake::default();
        set_repeat(&f, "off").unwrap();
        assert_eq!(f.calls(), vec!["repeat(false)", "repeat_track(false)"]);
    }

    #[test]
    fn repeat_context_and_track_set_their_own_flag() {
        let f = Fake::default();
        set_repeat(&f, "context").unwrap();
        assert_eq!(f.calls(), vec!["repeat(true)"]);

        let f = Fake::default();
        set_repeat(&f, "track").unwrap();
        assert_eq!(f.calls(), vec!["repeat_track(true)"]);
    }

    #[test]
    fn repeat_rejects_an_unknown_state() {
        let f = Fake::default();
        assert!(set_repeat(&f, "sometimes").is_err());
        assert!(f.calls().is_empty());
    }

    #[test]
    fn durations_render_as_minutes_and_seconds() {
        assert_eq!(fmt_ms(0), "0:00");
        assert_eq!(fmt_ms(9_000), "0:09");
        assert_eq!(fmt_ms(225_400), "3:45");
        // Podcast episodes routinely exceed an hour.
        assert_eq!(fmt_ms(3_725_000), "1:02:05");
    }

    fn a_status() -> Status {
        Status {
            channel: Some(ChannelId::new(42)),
            draining: true,
            activated: true,
            playing: true,
            occupancy_ms: 180,
            buffer_depth_ms: 300,
            timer: Some(("PAUSED", Duration::from_secs(125))),
            remote_visibility: true,
        }
    }

    #[test]
    fn status_reports_every_field_ac_032_requires() {
        let t = status_text(&a_status());
        assert!(t.contains("<#42>"), "bound channel missing: {t}");
        assert!(t.contains("180"), "buffer occupancy missing: {t}");
        assert!(t.contains("300"), "buffer depth missing: {t}");
        assert!(t.contains("PAUSED"), "armed timer missing: {t}");
        // Remaining duration, not just the timer name.
        assert!(t.contains("2:05"), "timer remaining missing: {t}");
        let low = t.to_lowercase();
        assert!(low.contains("remote visibility"), "{t}");
        for word in ["active", "playing", "bound"] {
            assert!(low.contains(word), "{word} state missing: {t}");
        }
    }

    #[test]
    fn status_is_legible_when_nothing_is_bound_or_armed() {
        let t = status_text(&Status {
            channel: None,
            draining: false,
            activated: false,
            playing: false,
            timer: None,
            remote_visibility: false,
            ..a_status()
        });
        assert!(!t.contains("<#"), "must not claim a channel: {t}");
        let low = t.to_lowercase();
        assert!(low.contains("not bound"), "{t}");
        assert!(low.contains("none"), "unarmed timer must say so: {t}");
    }

    /// The two halves of "bound" fail independently, and a status line that hides which
    /// one broke is what sent this bug hunt down the wrong path once already.
    #[test]
    fn status_distinguishes_a_lost_call_from_a_lost_drain_role() {
        let stalled = status_text(&Status {
            draining: false,
            ..a_status()
        });
        assert!(stalled.contains("<#42>"), "still in the channel: {stalled}");
        assert!(
            !stalled.contains("bound to"),
            "must not claim health: {stalled}"
        );

        let orphaned = status_text(&Status {
            channel: None,
            ..a_status()
        });
        assert!(!orphaned.contains("<#"), "no channel to name: {orphaned}");
        assert!(
            !orphaned.to_lowercase().contains("not bound"),
            "a held drain role is not the same as nothing bound: {orphaned}"
        );
    }

    #[test]
    fn repeat_labels_cover_all_three_states() {
        assert_eq!(repeat_label(false, false), "off");
        assert_eq!(repeat_label(true, false), "context");
        assert_eq!(repeat_label(false, true), "track");
        // librespot can report both; track repeat is what the listener actually hears.
        assert_eq!(repeat_label(true, true), "track");
    }
}
