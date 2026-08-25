//! The three idle timers of spec 3.7, as one pure state machine plus a task that runs it.
//!
//! The machine takes `now` explicitly and owns no clock, so its whole behaviour is tested
//! without waiting and without `tokio::time` at all.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serenity::all::{ChannelId, GuildId, Http};
use songbird::Songbird;
use tokio::sync::{broadcast, watch};
use tokio::time::{sleep_until, Instant};

use crate::config::Timers;
use crate::spotify::AppEvent;

pub const EMPTY_CHANNEL: &str = "EMPTY_CHANNEL";
pub const PAUSED: &str = "PAUSED";
pub const TRANSFERRED: &str = "TRANSFERRED";

/// LIF-001. Three independent deadlines; whichever arrives first releases the voice
/// connection.
pub struct Idle {
    cfg: Timers,
    empty_channel: Option<Instant>,
    paused: Option<Instant>,
    transferred: Option<Instant>,
    bound: bool,
    playing: bool,
}

impl Idle {
    pub fn new(cfg: Timers) -> Self {
        Self {
            cfg,
            empty_channel: None,
            paused: None,
            transferred: None,
            bound: false,
            playing: false,
        }
    }

    pub fn on(&mut self, ev: &AppEvent, now: Instant) {
        // Every arm is gated on `bound`: with no voice connection there is nothing to
        // release, and Spotify is free to play through the Null Pacer forever (AC-006).
        let arm = |secs: u64| Some(now + Duration::from_secs(secs));
        match ev {
            AppEvent::Bound { occupied } => {
                self.bound = true;
                self.transferred = None;
                // LIF-003: never-activated counts as Stopped. Binding mid-track is the
                // exception, since no fresh Playing event follows a bind.
                self.paused = (!self.playing).then(|| arm(self.cfg.paused_secs)).flatten();
                // LIF-004: armed at bind time if and only if the channel is empty.
                self.empty_channel = (!occupied)
                    .then(|| arm(self.cfg.empty_channel_secs))
                    .flatten();
            }
            AppEvent::Released => {
                self.bound = false;
                self.empty_channel = None;
                self.paused = None;
                self.transferred = None;
            }
            AppEvent::Playing => {
                self.playing = true;
                self.paused = None; // LIF-002
            }
            AppEvent::Paused | AppEvent::Stopped => {
                self.playing = false;
                self.paused = self.bound.then(|| arm(self.cfg.paused_secs)).flatten();
            }
            AppEvent::Activated => self.transferred = None, // LIF-002
            AppEvent::Deactivated => {
                self.transferred = self.bound.then(|| arm(self.cfg.transferred_secs)).flatten()
            }
            AppEvent::Listeners(present) => {
                self.empty_channel = (self.bound && !present)
                    .then(|| arm(self.cfg.empty_channel_secs))
                    .flatten()
            }
        }
    }

    /// The soonest armed deadline, if any. Drives both `select!` and `/status`.
    pub fn armed(&self) -> Option<(&'static str, Instant)> {
        [
            (EMPTY_CHANNEL, self.empty_channel),
            (PAUSED, self.paused),
            (TRANSFERRED, self.transferred),
        ]
        .into_iter()
        .filter_map(|(name, at)| at.map(|at| (name, at)))
        .min_by_key(|(_, at)| *at)
    }
}

/// AC-007. One notice per activation, no matter how long playback runs unbound.
#[derive(Default)]
pub struct Notice {
    latched: bool,
}

impl Notice {
    /// `true` means post the notice now.
    pub fn on(&mut self, ev: &AppEvent, bound: bool) -> bool {
        match ev {
            // A new activation earns a new notice.
            AppEvent::Deactivated => {
                self.latched = false;
                false
            }
            AppEvent::Playing if !bound && !self.latched => {
                self.latched = true;
                true
            }
            _ => false,
        }
    }
}

/// LIF-001 and LIF-005. The sole owner of the three deadlines.
///
/// Release detection comes from the drain-role watch rather than from an event anyone
/// must remember to send, so a forced Discord disconnect disarms the timers exactly like
/// `/speaker off` does (AC-015).
#[allow(clippy::too_many_arguments)]
pub async fn run(
    idle: Arc<Mutex<Idle>>,
    mut events: broadcast::Receiver<AppEvent>,
    mut voice: watch::Receiver<bool>,
    manager: Arc<Songbird>,
    guild_id: GuildId,
    http: Arc<Http>,
    notify: Option<ChannelId>,
) {
    let mut notice = Notice::default();
    loop {
        let deadline = idle.lock().unwrap().armed();

        let expired = tokio::select! {
            // With nothing armed this branch parks forever and the task costs nothing.
            _ = async {
                match deadline {
                    Some((_, at)) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => deadline.map(|(name, _)| name),

            ev = events.recv() => {
                match ev {
                    Ok(ev) => {
                        let bound = *voice.borrow();
                        idle.lock().unwrap().on(&ev, Instant::now());
                        if notice.on(&ev, bound) {
                            post_notice(&http, notify).await;
                        }
                    }
                    // A lagged receiver has missed transitions, so the machine may hold a
                    // stale deadline. Releasing early is worse than releasing late, so
                    // disarm and wait for the next real event to re-arm.
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("idle timers missed {n} events, disarming");
                        idle.lock().unwrap().on(&AppEvent::Released, Instant::now());
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
                None
            }

            changed = voice.changed() => {
                if changed.is_err() {
                    return;
                }
                if !*voice.borrow_and_update() {
                    idle.lock().unwrap().on(&AppEvent::Released, Instant::now());
                }
                None
            }
        };

        if let Some(name) = expired {
            tracing::info!("{name} timer expired, releasing the voice connection");
            // Disarm *before* releasing. A deadline in the past makes the sleep branch
            // permanently ready, so leaving it armed across the await races the watch
            // branch and can release twice; and if the release fails, the loop would spin
            // on it at full speed.
            idle.lock().unwrap().on(&AppEvent::Released, Instant::now());
            // LIF-005: byte-for-byte the same call `/speaker off` makes.
            if let Err(e) = crate::discord::speaker_off(&manager, guild_id).await {
                tracing::error!("releasing voice on {name} expiry: {e}");
            }
        }
    }
}

async fn post_notice(http: &Arc<Http>, notify: Option<ChannelId>) {
    let Some(channel) = notify else {
        tracing::info!(
            "selected in Spotify but not bound to a voice channel; \
                        set text.notify_channel_id to be told in Discord"
        );
        return;
    };
    let msg = "nakatsu is selected in Spotify but is not in a voice channel, so nobody can \
               hear it. Join a voice channel and run `/speaker on`.";
    if let Err(e) = channel.say(http, msg).await {
        tracing::error!("posting the AC-007 notice to {channel}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> (Idle, Instant) {
        (Idle::new(Timers::default()), Instant::now())
    }

    /// Deadline as seconds from `t0`, so assertions read like the spec table.
    fn armed_secs(i: &Idle, t0: Instant) -> Option<(&'static str, u64)> {
        i.armed().map(|(n, at)| (n, (at - t0).as_secs()))
    }

    #[test]
    fn binding_an_empty_channel_arms_both_paused_and_empty_channel() {
        // LIF-003 and LIF-004: never-activated is Stopped, so PAUSED starts at bind time.
        // EMPTY_CHANNEL is the sooner of the two, so it is what `armed` reports.
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: false }, t0);
        assert_eq!(armed_secs(&i, t0), Some((EMPTY_CHANNEL, 60)));

        // AC-029 fires first; AC-028's 300 s is still behind it.
        i.on(&AppEvent::Listeners(true), t0);
        assert_eq!(armed_secs(&i, t0), Some((PAUSED, 300)));
    }

    #[test]
    fn binding_an_occupied_channel_leaves_empty_channel_disarmed() {
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: true }, t0);
        assert_eq!(armed_secs(&i, t0), Some((PAUSED, 300)));
    }

    #[test]
    fn binding_while_already_playing_does_not_arm_paused() {
        // Binding mid-track produces no fresh Playing event. Arming PAUSED regardless
        // would disconnect 300 s into a song that is audibly still playing.
        let (mut i, t0) = idle();
        i.on(&AppEvent::Playing, t0);
        i.on(&AppEvent::Bound { occupied: true }, t0);
        assert_eq!(armed_secs(&i, t0), None);
    }

    #[test]
    fn resuming_playback_cancels_the_paused_timer() {
        // LIF-002 and AC-027.
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: true }, t0);
        i.on(&AppEvent::Playing, t0);
        assert_eq!(armed_secs(&i, t0), None);

        // AC-025: pausing arms it again.
        i.on(&AppEvent::Paused, t0);
        assert_eq!(armed_secs(&i, t0), Some((PAUSED, 300)));
    }

    #[test]
    fn a_member_joining_cancels_the_empty_channel_timer() {
        // LIF-002. AC-024 is the other direction.
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: false }, t0);
        i.on(&AppEvent::Playing, t0);
        assert_eq!(armed_secs(&i, t0), Some((EMPTY_CHANNEL, 60)));

        i.on(&AppEvent::Listeners(true), t0);
        assert_eq!(armed_secs(&i, t0), None);

        i.on(&AppEvent::Listeners(false), t0);
        assert_eq!(armed_secs(&i, t0), Some((EMPTY_CHANNEL, 60)));
    }

    #[test]
    fn transfer_arms_ten_seconds_and_reactivation_cancels_it() {
        // AC-026. The Spirc session stays alive either way; only voice is released.
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: true }, t0);
        i.on(&AppEvent::Playing, t0);
        i.on(&AppEvent::Deactivated, t0);
        assert_eq!(armed_secs(&i, t0), Some((TRANSFERRED, 10)));

        i.on(&AppEvent::Activated, t0);
        assert_eq!(armed_secs(&i, t0), None);
    }

    #[test]
    fn nothing_arms_while_no_voice_connection_exists() {
        // AC-006/AC-008: Spotify may play through the Null Pacer indefinitely. There is
        // no voice connection to release, so no timer may run.
        let (mut i, t0) = idle();
        for ev in [
            AppEvent::Paused,
            AppEvent::Stopped,
            AppEvent::Deactivated,
            AppEvent::Listeners(false),
        ] {
            i.on(&ev, t0);
            assert_eq!(
                armed_secs(&i, t0),
                None,
                "{ev:?} armed a timer while unbound"
            );
        }
    }

    #[test]
    fn release_disarms_every_timer() {
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: false }, t0);
        i.on(&AppEvent::Deactivated, t0);
        assert!(i.armed().is_some());

        i.on(&AppEvent::Released, t0);
        assert_eq!(i.armed(), None);
        // And a stale Spotify event afterwards must not resurrect one.
        i.on(&AppEvent::Paused, t0);
        assert_eq!(i.armed(), None);
    }

    #[test]
    fn armed_reports_the_soonest_deadline_regardless_of_arming_order() {
        let (mut i, t0) = idle();
        i.on(&AppEvent::Bound { occupied: true }, t0); // PAUSED at +300
        let later = t0 + Duration::from_secs(200);
        i.on(&AppEvent::Deactivated, later); // TRANSFERRED at +210
        assert_eq!(armed_secs(&i, t0), Some((TRANSFERRED, 210)));
    }

    #[test]
    fn notice_posts_once_when_playback_starts_with_no_voice_connection() {
        // AC-007. The scenario is AC-006: Spotify selected nakatsu, the Null Pacer is
        // draining, and nothing is audible anywhere.
        let mut n = Notice::default();
        assert!(!n.on(&AppEvent::Activated, false));
        assert!(n.on(&AppEvent::Playing, false));
        // A four-hour album must not produce a second notice.
        assert!(!n.on(&AppEvent::Playing, false));
        assert!(!n.on(&AppEvent::Paused, false));
        assert!(!n.on(&AppEvent::Playing, false));
    }

    #[test]
    fn no_notice_is_posted_while_a_voice_connection_exists() {
        // AC-031: nakatsu posts nothing to a channel during ordinary bound playback.
        let mut n = Notice::default();
        for ev in [AppEvent::Activated, AppEvent::Playing, AppEvent::Paused] {
            assert!(!n.on(&ev, true), "{ev:?} posted while bound");
        }
    }

    #[test]
    fn the_latch_resets_for_the_next_activation() {
        let mut n = Notice::default();
        assert!(n.on(&AppEvent::Playing, false));
        assert!(!n.on(&AppEvent::Playing, false));

        // Playback moved to another device and came back: a new activation, so the
        // operator gets told again.
        n.on(&AppEvent::Deactivated, false);
        assert!(n.on(&AppEvent::Playing, false));
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_releases_once_at_the_earliest_deadline() {
        // AC-024 end to end through the real task: correct deadline, exactly one release,
        // and no armed timer left behind afterwards.
        let idle = Arc::new(Mutex::new(Idle::new(Timers::default())));
        let (tx, rx) = broadcast::channel(16);
        let (voice_tx, voice_rx) = watch::channel(false);
        tokio::spawn(run(
            idle.clone(),
            rx,
            voice_rx,
            Songbird::serenity(),
            GuildId::new(1),
            Arc::new(Http::new("Bot none")),
            None,
        ));

        // Bound to an empty channel while playing: EMPTY_CHANNEL only, at +60 s.
        voice_tx.send(true).unwrap();
        tx.send(AppEvent::Playing).unwrap();
        tx.send(AppEvent::Bound { occupied: false }).unwrap();

        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(
            idle.lock().unwrap().armed().map(|(n, _)| n),
            Some(EMPTY_CHANNEL),
            "released before the deadline"
        );

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            idle.lock().unwrap().armed(),
            None,
            "an expired timer must disarm itself, or the loop re-releases forever"
        );
    }
}
