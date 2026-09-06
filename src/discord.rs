//! The Discord side: voice binding and the `/speaker on` preflight.
//!
//! Binding, moving, and release. `speaker_off` is the single release path: `/speaker off`,
//! every idle timer expiry, and shutdown all call it (LIF-005).

use std::sync::Arc;

use anyhow::{anyhow, Context as _, Result};
use serenity::all::{ChannelId, ChannelType, GuildId, Permissions, UserId};
use serenity::client::Context;
use songbird::input::RawAdapter;
use songbird::tracks::PlayMode;
use songbird::{Event, EventContext, TrackEvent};
// songbird 0.6.0 re-exports opus2's Bitrate (`Bitrate::Bits`). This replaced songbird
// 0.5.0's own `Bitrate::BitsPerSecond` and is a breaking change its changelog does not list.
use songbird::driver::Bitrate;

use crate::audio::{AudioHub, VoiceReader, CHANNELS, SAMPLE_RATE};

/// Outcome of `/speaker on`, so the caller can phrase the reply.
pub enum BindOutcome {
    Bound {
        channel: ChannelId,
        warnings: Vec<String>,
    },
    Moved {
        channel: ChannelId,
    },
    AlreadyBound {
        channel: ChannelId,
    },
}

/// Section 4.7. Checks execute in order; the first failure aborts.
pub async fn speaker_on(
    ctx: &Context,
    hub: &Arc<AudioHub>,
    guild_id: GuildId,
    configured_guild: GuildId,
    user: UserId,
) -> Result<BindOutcome> {
    // CON-002: exactly one guild. Silent audio hijacking is a defect, so this is explicit.
    if guild_id != configured_guild {
        return Err(anyhow!(
            "nakatsu serves exactly one guild and it is not this one. \
             Only one Spotify Connect device and one voice channel are supported."
        ));
    }

    let mut warnings = Vec::new();
    let (target, afk_channel) = {
        let guild = ctx
            .cache
            .guild(guild_id)
            .ok_or_else(|| anyhow!("guild not in cache yet, try again in a moment"))?;
        let target = guild
            .voice_states
            .get(&user)
            .and_then(|vs| vs.channel_id)
            .ok_or_else(|| anyhow!("Join a voice channel first, then run `/speaker on`."))?;
        (
            target,
            guild.afk_metadata.as_ref().map(|m| m.afk_channel_id),
        )
    };

    let me = ctx.cache.current_user().id;

    // Already bound to the invoker's channel: no-operation, do not rebuild the track (CSM-003).
    let manager = songbird::get(ctx)
        .await
        .expect("songbird registered at client build");
    let current = manager.get(guild_id).and_then(|_| {
        ctx.cache
            .guild(guild_id)
            .and_then(|g| g.voice_states.get(&me).and_then(|vs| vs.channel_id))
    });
    if current == Some(target) && hub.voice_bound() {
        return Ok(BindOutcome::AlreadyBound { channel: target });
    }

    let channel = target
        .to_channel(&ctx.http)
        .await?
        .guild()
        .ok_or_else(|| anyhow!("target is not a guild voice channel"))?;

    // Joining a Stage as audience produces silence, which looks identical to a bug.
    if channel.kind == ChannelType::Stage {
        return Err(anyhow!(
            "`{}` is a Stage channel. nakatsu would join as audience and be inaudible. \
             Use a regular voice channel.",
            channel.name
        ));
    }

    // `GuildId::member` checks the cache and falls back to the REST route, which gateway
    // intents do not gate. Reading `guild.members` directly would have made the preflight
    // depend on the privileged GUILD_MEMBERS intent, which nakatsu deliberately does not
    // request: it needs exactly one member record, its own, and only at bind time.
    let me_member = guild_id
        .member(&ctx, me)
        .await
        .context("looking up nakatsu's own guild member record")?;
    let perms = {
        let guild = ctx
            .cache
            .guild(guild_id)
            .ok_or_else(|| anyhow!("guild not cached"))?;
        guild.user_permissions_in(&channel, &me_member)
    };
    if !perms.contains(Permissions::CONNECT) {
        return Err(anyhow!(
            "Missing the **Connect** permission in `{}`.",
            channel.name
        ));
    }
    if !perms.contains(Permissions::SPEAK) {
        return Err(anyhow!(
            "Missing the **Speak** permission in `{}`.",
            channel.name
        ));
    }

    // `user_limit` of 0 or absent means unlimited.
    if let Some(limit) = channel.user_limit.filter(|l| *l > 0) {
        let occupants = ctx
            .cache
            .guild(guild_id)
            .map(|g| {
                g.voice_states
                    .values()
                    .filter(|v| v.channel_id == Some(target))
                    .count()
            })
            .unwrap_or(0);
        if occupants as u32 >= limit && !perms.contains(Permissions::MOVE_MEMBERS) {
            return Err(anyhow!(
                "`{}` is full ({limit} users) and nakatsu lacks **Move Members** to enter anyway.",
                channel.name
            ));
        }
    }

    // Server mute is otherwise completely invisible: audio is sent and silently dropped.
    let server_muted = ctx
        .cache
        .guild(guild_id)
        .and_then(|g| g.voice_states.get(&me).map(|vs| vs.mute))
        .unwrap_or(false);
    if server_muted {
        warnings.push(
            "nakatsu is **server-muted** here. Nobody will hear it until that is lifted.".into(),
        );
    }
    if afk_channel == Some(target) {
        warnings.push(
            "This is the guild **AFK channel**. Discord may relocate listeners out of it.".into(),
        );
    }

    // Bound elsewhere in the same guild: move without dropping the reader, so audio is
    // uninterrupted and the drain role never bounces (AC-017).
    if hub.voice_bound() {
        manager.join(guild_id, target).await?;
        set_bitrate(&manager, guild_id, channel_bitrate(&channel)).await;
        return Ok(BindOutcome::Moved { channel: target });
    }

    attach(
        &manager,
        hub,
        guild_id,
        target,
        Some(channel_bitrate(&channel)),
    )
    .await?;

    Ok(BindOutcome::Bound {
        channel: target,
        warnings,
    })
}

/// Joins and hands the drain role over. Order below is significant (PAT-003, spec 9.6).
///
/// `bitrate` of `None` leaves the driver's existing setting alone, which is what a
/// reconnect to an already-configured call wants.
async fn attach(
    manager: &songbird::Songbird,
    hub: &Arc<AudioHub>,
    guild_id: GuildId,
    target: ChannelId,
    bitrate: Option<i32>,
) -> Result<()> {
    let call = manager.join(guild_id, target).await?;
    let mut driver = call.lock().await;
    // GUD-002: match the channel rather than leaving songbird at its default.
    if let Some(b) = bitrate {
        driver.set_bitrate(Bitrate::Bits(b));
    }

    hub.ring.flush(); // FLS-003
    hub.voice_tx.send(true)?; // transfer the drain role BEFORE constructing the reader
    let reader = VoiceReader::new(hub);
    // One permanent track for the lifetime of the connection, never per Spotify track
    // (CSM-003). Track volume is left at 1.0 forever (AUD-010, validation item 12).
    //
    // Spec 9.6. Without the error handler the only symptom of a dead track is silence:
    // songbird stops it, `VoiceReader::drop` quietly hands the drain role back, and
    // nakatsu keeps sitting in the channel. CON-016 hid here for exactly that reason.
    //
    // Chained rather than bound: AUD-010 keeps gain exclusively in librespot's SoftMixer,
    // and the `TrackHandle` is the only route to a second one. Leaving it an unnamed
    // temporary makes `set_volume` unreachable rather than merely unused, which is what
    // the item 12b check in CI enforces.
    driver
        .play_only_input(RawAdapter::new(reader, SAMPLE_RATE, CHANNELS).into())
        .add_event(Event::Track(TrackEvent::Error), TrackErrorLog)?;
    Ok(())
}

/// Names the one fault nothing else reports (CSM-003).
struct TrackErrorLog;

#[serenity::async_trait]
impl songbird::EventHandler for TrackErrorLog {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(states) = ctx else {
            return None;
        };
        for (state, _) in *states {
            if let PlayMode::Errored(e) = &state.playing {
                tracing::error!(
                    "songbird stopped the voice track: {e}. Nothing is audible in the \
                     voice channel; `/status` will report the drain role as lost, and \
                     `/speaker on` rebuilds the track."
                );
            }
        }
        None
    }
}

/// LIF-007. Reattaches after a session rebuild if the voice connection was lost but not
/// deliberately released.
///
/// The discriminator is songbird's own call registry: `/speaker off` and every timer
/// expiry go through `speaker_off`, which calls `remove`, so an intentional release
/// leaves nothing here to restore.
pub async fn restore(
    manager: &songbird::Songbird,
    hub: &Arc<AudioHub>,
    guild_id: GuildId,
) -> Result<Option<ChannelId>> {
    if hub.voice_bound() {
        return Ok(None); // the reader survived; nothing was lost
    }
    let Some(call) = manager.get(guild_id) else {
        return Ok(None);
    };
    let channel = call.lock().await.current_channel();
    // ponytail: songbird forgets the channel once it gives up reconnecting, and nakatsu
    // does not shadow it. That case needs a fresh `/speaker on`. Store the last channel
    // id here if live testing shows songbird dropping calls across host sleep.
    let Some(channel) = channel else {
        return Ok(None);
    };
    let channel = ChannelId::new(channel.0.get());
    attach(manager, hub, guild_id, channel, None).await?;
    Ok(Some(channel))
}

/// LIF-004. Whether anyone who is not a bot is in `channel`.
///
/// Reads `voice_states`, never `guild.members`: Discord populates `VoiceState::member` in
/// the gateway payload itself, so this needs no privileged intent (D-7).
pub fn has_listeners(ctx: &Context, guild_id: GuildId, channel: ChannelId) -> bool {
    let me = ctx.cache.current_user().id;
    ctx.cache
        .guild(guild_id)
        .map(|g| {
            g.voice_states
                .values()
                .filter(|vs| vs.channel_id == Some(channel))
                .any(|vs| vs.user_id != me && !vs.member.as_ref().is_some_and(|m| m.user.bot))
        })
        .unwrap_or(false)
}

/// The channel nakatsu is currently connected to, according to songbird.
pub async fn bound_channel(manager: &songbird::Songbird, guild_id: GuildId) -> Option<ChannelId> {
    let call = manager.get(guild_id)?;
    let c = call.lock().await.current_channel()?;
    Some(ChannelId::new(c.0.get()))
}

/// Discord's own default for a voice channel that reports none.
const DEFAULT_BITRATE: i32 = 64_000;

fn channel_bitrate(channel: &serenity::all::GuildChannel) -> i32 {
    channel.bitrate.map(|b| b as i32).unwrap_or(DEFAULT_BITRATE)
}

async fn set_bitrate(manager: &songbird::Songbird, guild_id: GuildId, bitrate: i32) {
    if let Some(call) = manager.get(guild_id) {
        call.lock().await.set_bitrate(Bitrate::Bits(bitrate));
    }
}

/// The single release path. Timer expiry uses this too (LIF-005).
///
/// Dropping the call drops the `VoiceReader`, whose `Drop` restores the drain role to the
/// Null Pacer (CSM-004). Nothing here touches `voice_tx` directly, by design.
pub async fn speaker_off(manager: &songbird::Songbird, guild_id: GuildId) -> Result<()> {
    // SPT-005: only the Discord side is torn down. The Spirc session stays alive and
    // nakatsu remains visible in the Spotify device list.
    manager.remove(guild_id).await?;
    Ok(())
}
