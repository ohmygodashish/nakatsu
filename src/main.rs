//! Process wiring: startup order, the serenity event handler, the session supervisor, and
//! the LIF-008 shutdown sequence. Everything else lives in the library (`src/lib.rs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serenity::all::{
    ChannelId, Command, CreateInteractionResponse, CreateInteractionResponseMessage,
    GatewayIntents, GuildId, Interaction, VoiceState,
};
use serenity::async_trait;
use serenity::client::{Context, EventHandler};
use songbird::SerenityInit;
use tokio::sync::broadcast;

use nakatsu::audio::{null_pacer, AudioHub};
use nakatsu::commands::Shared;
use nakatsu::config::Config;
use nakatsu::spotify::{AppEvent, NowPlaying};
use nakatsu::timers::Idle;
use nakatsu::{commands, config, discord, spotify, timers};

struct Handler;

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: serenity::all::Ready) {
        let shared = shared(&ctx).await;
        tracing::info!("connected to Discord as {}", ready.user.name);

        // GUD-001: guild-scoped registration propagates immediately instead of over
        // roughly an hour.
        // Both arms log: the success path is emitted after the round trip, so silence
        // after "connected" is never evidence that registration worked.
        match shared
            .guild_id
            .set_commands(&ctx.http, commands::register())
            .await
        {
            Ok(cmds) => tracing::info!("registered {} guild commands", cmds.len()),
            Err(e) => tracing::error!("registering guild commands: {e}"),
        }
        let _ = Command::set_global_commands(&ctx.http, vec![]).await;
    }

    /// LIF-002 and LIF-004. Recomputed on every voice state change in the guild, because
    /// the interesting transitions are "last listener left" and "first listener joined"
    /// and both arrive as somebody else's update.
    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        let shared = shared(&ctx).await;
        if new.guild_id != Some(shared.guild_id) {
            return;
        }
        let manager = songbird::get(&ctx)
            .await
            .expect("songbird registered at client build");
        let Some(channel) = discord::bound_channel(&manager, shared.guild_id).await else {
            return;
        };
        let _ = shared
            .events
            .send(AppEvent::Listeners(discord::has_listeners(
                &ctx,
                shared.guild_id,
                channel,
            )));
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let Interaction::Command(cmd) = interaction else {
            return;
        };
        let shared = shared(&ctx).await;
        let msg = match commands::handle(&ctx, &shared, &cmd).await {
            Ok(m) => m,
            // ACT-005 / spec 4.1: every failed precondition replies, ephemerally, and never
            // fails silently.
            Err(e) => CreateInteractionResponseMessage::new()
                .content(format!("{e}"))
                .ephemeral(true),
        };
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
    let (tx, timer_rx) = broadcast::channel::<AppEvent>(64);

    // AUD-009: a consumer exists from this moment on, before Spotify can ever select us.
    // Without it the ring fills, Sink::write blocks, and the Spotify client appears frozen.
    tokio::spawn(null_pacer(hub.clone(), pacer_rx));

    let (spot, spirc_task, events) = spotify::build(&cfg, hub.ring.clone(), cancel.clone()).await?;
    let mut spirc_handle = tokio::spawn(spirc_task);
    tokio::spawn(spotify::pump_events(
        events,
        state.clone(),
        hub.ring.clone(),
        tx.clone(),
    ));

    let guild_id = GuildId::new(cfg.discord.guild_id);
    let spot = Arc::new(Mutex::new(Arc::new(spot)));
    let idle = Arc::new(Mutex::new(Idle::new(cfg.timers.clone())));
    let shared = Arc::new(Shared {
        hub: hub.clone(),
        guild_id,
        state: state.clone(),
        spot: spot.clone(),
        cfg: cfg.clone(),
        idle: idle.clone(),
        events: tx.clone(),
    });

    // Built here rather than by `register_songbird` so the idle timer task can hold the
    // same manager and call the identical release path `/speaker off` uses (LIF-005).
    let manager = songbird::Songbird::serenity();

    // EXT-002: GUILD_VOICE_STATES is what lets nakatsu see who is in the bound channel,
    // which the EMPTY_CHANNEL timer depends on.
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = serenity::Client::builder(&cfg.discord.token, intents)
        .event_handler(Handler)
        .register_songbird_with(manager.clone())
        .await
        .context("building the Discord client")?;
    client.data.write().await.insert::<Shared>(shared);

    tokio::spawn(timers::run(
        idle,
        timer_rx,
        hub.voice_tx.subscribe(),
        manager.clone(),
        guild_id,
        client.http.clone(),
        cfg.text.notify_channel_id.map(ChannelId::new),
    ));

    let shard_manager = client.shard_manager.clone();
    let mut discord = tokio::spawn(async move { client.start().await });

    // LIF-006. The Spirc task ending is the only signal that the session died: host sleep,
    // hibernation, and network loss all terminate it, and it never self-recovers.
    let supervisor = {
        let (cfg, hub, cancel, state, tx, spot, manager) = (
            cfg.clone(),
            hub.clone(),
            cancel.clone(),
            state.clone(),
            tx.clone(),
            spot.clone(),
            manager.clone(),
        );
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                let _ = (&mut spirc_handle).await;
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                tracing::warn!("Spotify session ended, rebuilding");

                // Retry inside this loop rather than the outer one: `spirc_handle` has
                // already completed and polling it a second time panics.
                loop {
                    tokio::time::sleep(backoff).await;
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    // Capped so a long outage does not turn into an hour of silence.
                    backoff = (backoff * 2).min(Duration::from_secs(60));

                    match spotify::build(&cfg, hub.ring.clone(), cancel.clone()).await {
                        Ok((next, task, events)) => {
                            backoff = Duration::from_secs(1);
                            spirc_handle = tokio::spawn(task);
                            tokio::spawn(spotify::pump_events(
                                events,
                                state.clone(),
                                hub.ring.clone(),
                                tx.clone(),
                            ));
                            *spot.lock().unwrap() = Arc::new(next);
                            tracing::info!("Spotify session rebuilt");

                            // LIF-007. A no-op unless the voice connection was lost too,
                            // which is the host-sleep case rather than plain session death.
                            match discord::restore(&manager, &hub, guild_id).await {
                                Ok(Some(c)) => tracing::info!("restored voice connection to {c}"),
                                Ok(None) => {}
                                Err(e) => tracing::error!("restoring voice connection: {e}"),
                            }
                            break;
                        }
                        Err(e) => tracing::error!("rebuilding the Spotify session: {e}"),
                    }
                }
            }
        })
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("shutdown requested"),
        r = &mut discord => { tracing::error!("Discord client exited: {r:?}"); }
    }

    // LIF-008 and AC-035. Order matters: terminating the consumer before Spirc deadlocks
    // the player thread on a full ring buffer.
    //
    // `cancel` goes first only so the supervisor does not race in with a rebuild; it also
    // releases a writer already blocked on a full ring, which is what keeps the 5 s budget
    // reachable in the worst case.
    cancel.store(true, Ordering::Relaxed);
    let _ = spot.lock().unwrap().clone().spirc.shutdown();
    hub.ring.wake_writer();
    let _ = tokio::time::timeout(Duration::from_secs(2), supervisor).await;
    // AC-035 allows 5 s in total, and `shutdown_all` waits on the gateway.
    let _ = tokio::time::timeout(Duration::from_secs(2), shard_manager.shutdown_all()).await;
    tracing::info!("clean exit");
    Ok(())
}
