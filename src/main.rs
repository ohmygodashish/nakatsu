//! nakatsu: a Spotify Connect receiver that renders into a Discord voice channel.
//!
//! Spec: docs/spec-architecture-nakatsu.md
//! Pinned-library verification: docs/spec-verification-nakatsu.md

// Milestone 1 builds the audio path and voice binding. Several accessors exist and are
// tested but have no caller until /status, /nowplaying, and the idle timers land in
// milestones 2 and 3. Remove this once those are wired up.
#![allow(dead_code)]

mod audio;
mod config;
mod discord;
mod sink;
mod spotify;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use serenity::all::{
    Command, CommandInteraction, CreateCommand, CreateInteractionResponse,
    CreateInteractionResponseMessage, GatewayIntents, GuildId, Interaction,
};
use serenity::async_trait;
use serenity::client::{Context, EventHandler};
use songbird::SerenityInit;
use tokio::sync::broadcast;

use crate::audio::{null_pacer, AudioHub};
use crate::config::Config;
use crate::spotify::{AppEvent, NowPlaying};

struct Shared {
    hub: Arc<AudioHub>,
    guild_id: GuildId,
    #[allow(dead_code)] // read by /nowplaying and /status in milestone 2
    state: Arc<Mutex<NowPlaying>>,
}

impl serenity::prelude::TypeMapKey for Shared {
    type Value = Arc<Shared>;
}

struct Handler;

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: serenity::all::Ready) {
        let shared = shared(&ctx).await;
        tracing::info!("connected to Discord as {}", ready.user.name);

        // GUD-001: guild-scoped registration propagates immediately instead of over
        // roughly an hour.
        let cmds = vec![CreateCommand::new("speaker")
            .description("Bind or release nakatsu's voice output")
            .add_option(serenity::all::CreateCommandOption::new(
                serenity::all::CommandOptionType::SubCommand,
                "on",
                "Bind audio output to your current voice channel",
            ))
            .add_option(serenity::all::CreateCommandOption::new(
                serenity::all::CommandOptionType::SubCommand,
                "off",
                "Release the voice connection. The Spotify device stays visible",
            ))];
        if let Err(e) = shared.guild_id.set_commands(&ctx.http, cmds).await {
            tracing::error!("registering guild commands: {e}");
        }
        let _ = Command::set_global_commands(&ctx.http, vec![]).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Interaction::Command(cmd) = interaction else {
            return;
        };
        let shared = shared(&ctx).await;
        let reply = handle(&ctx, &shared, &cmd).await;
        let (text, ephemeral) = match reply {
            Ok(t) => (t, false),
            // ACT-005 / spec 4.1: every failed precondition replies, ephemerally, and never
            // fails silently.
            Err(e) => (format!("{e}"), true),
        };
        let msg = CreateInteractionResponseMessage::new()
            .content(text)
            .ephemeral(ephemeral);
        if let Err(e) = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Message(msg))
            .await
        {
            tracing::error!("replying to interaction: {e}");
        }
    }
}

async fn shared(ctx: &Context) -> Arc<Shared> {
    ctx.data
        .read()
        .await
        .get::<Shared>()
        .expect("Shared inserted at startup")
        .clone()
}

async fn handle(ctx: &Context, shared: &Arc<Shared>, cmd: &CommandInteraction) -> Result<String> {
    let guild_id = cmd.guild_id.context("nakatsu only works inside a guild")?;
    let sub = cmd
        .data
        .options
        .first()
        .map(|o| o.name.as_str())
        .unwrap_or("");

    match (cmd.data.name.as_str(), sub) {
        ("speaker", "on") => {
            use discord::BindOutcome::*;
            match discord::speaker_on(ctx, &shared.hub, guild_id, shared.guild_id, cmd.user.id)
                .await?
            {
                Bound { channel, warnings } => {
                    let mut s = format!(
                        "Bound to <#{channel}>. Select **nakatsu** in your Spotify device list."
                    );
                    for w in warnings {
                        s.push_str("\n:warning: ");
                        s.push_str(&w);
                    }
                    Ok(s)
                }
                Moved { channel } => Ok(format!("Moved to <#{channel}>.")),
                AlreadyBound { channel } => Ok(format!("Already bound to <#{channel}>.")),
            }
        }
        ("speaker", "off") => {
            discord::speaker_off(ctx, guild_id).await?;
            Ok("Released the voice channel. nakatsu is still in your Spotify device list.".into())
        }
        _ => Err(anyhow::anyhow!("Unknown command.")),
    }
}

fn main() -> Result<()> {
    // CON-012 / PLT-003 / AC-038. This must precede every other initialisation.
    //
    // Two rustls majors live in this tree: 0.22 (via tokio-tungstenite and hyper-proxy2)
    // and 0.23 (via reqwest and hyper-rustls). Only 0.23 has the process-wide provider
    // registry; 0.22 selects `ring` at compile time. Both resolve to ring 0.17, so
    // installing ring here gives one provider process-wide with no aws-lc-rs in the tree.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("a rustls CryptoProvider was already installed"))?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "nakatsu=info,librespot=warn,serenity=warn,songbird=warn".into()
            }),
        )
        .init();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| config::DEFAULT_PATH.into());
    let cfg = Config::load(&path)?;

    // AUD-001/AUD-002: the bounded ring is the pipeline's only clock.
    let (hub, pacer_rx) = AudioHub::new(cfg.audio.buffer_depth_ms);
    let cancel = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(NowPlaying::default()));
    let (tx, _rx) = broadcast::channel::<AppEvent>(64);

    // AUD-009: a consumer exists from this moment on, before Spotify can ever select us.
    // Without it the ring fills, Sink::write blocks, and the Spotify client appears frozen.
    tokio::spawn(null_pacer(hub.clone(), pacer_rx));

    let (spot, spirc_task, events) = spotify::build(&cfg, hub.ring.clone(), cancel.clone()).await?;
    let spirc_handle = tokio::spawn(spirc_task);
    tokio::spawn(spotify::pump_events(
        events,
        state.clone(),
        hub.ring.clone(),
        tx.clone(),
    ));

    let shared = Arc::new(Shared {
        hub: hub.clone(),
        guild_id: GuildId::new(cfg.discord.guild_id),
        state,
    });

    // EXT-002: GUILD_VOICE_STATES is what lets nakatsu see who is in the bound channel,
    // which the EMPTY_CHANNEL timer depends on.
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = serenity::Client::builder(&cfg.discord.token, intents)
        .event_handler(Handler)
        .register_songbird()
        .await
        .context("building the Discord client")?;
    client.data.write().await.insert::<Shared>(shared);

    let shard_manager = client.shard_manager.clone();
    let mut discord = tokio::spawn(async move { client.start().await });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("shutdown requested"),
        r = &mut discord => { tracing::error!("Discord client exited: {r:?}"); }
    }

    // LIF-008. Order matters: terminating the consumer before Spirc deadlocks the player
    // thread on a full ring buffer.
    let _ = spot.spirc.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), spirc_handle).await;
    cancel.store(true, Ordering::Relaxed);
    hub.ring.wake_writer();
    shard_manager.shutdown_all().await;
    tracing::info!("clean exit");
    Ok(())
}
