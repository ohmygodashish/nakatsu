# Discord Bot Setup

This walkthrough takes you from nothing to a Discord bot application that nakatsu can drive.
Everything in it is free and takes about ten minutes.

You will finish with exactly two values:

| Value | Goes in `nakatsu.toml` as | Collected in |
|---|---|---|
| **Bot token** | `[discord] token` | [Section B](#b-the-bot-tab-and-your-token) |
| **Guild ID** | `[discord] guild_id` | [Section E](#e-find-your-guild-id) |

Those two are all nakatsu needs from Discord. There is no Spotify credential to collect here or
anywhere else; Spotify pairing happens over your local network at first run and is covered in
the [README](../README.md#first-run-and-pairing).

Sections C, D, and F exist because their defaults are wrong for this kind of bot, or because
they are where installs quietly fail. None of them is optional reading if something does not
work later.

## Contents

- [A. Create the application](#a-create-the-application)
- [B. The Bot tab and your token](#b-the-bot-tab-and-your-token)
- [C. The Installation tab](#c-the-installation-tab)
- [D. Inviting the bot to your server](#d-inviting-the-bot-to-your-server)
- [E. Find your Guild ID](#e-find-your-guild-id)
- [F. Channel-level permission overrides](#f-channel-level-permission-overrides)
- [What nakatsu deliberately does not need](#what-nakatsu-deliberately-does-not-need)

## A. Create the application

1. Go to **https://discord.com/developers/applications** and sign in with the Discord account
   that owns (or can manage) the server you want the bot in.
2. Click **New Application** in the top right.
3. Give it a name. This is the name shown in your server's member list, so `nakatsu` is a
   reasonable choice. Tick the ToS box and click **Create**.
4. You land on **General Information**. Two things here matter:
   - **Application ID**: copy this now. You need it to build the invite URL in Section D. It is
     a long number, and unlike the token it is not a secret.
   - **Icon**: optional, but the bot shows up in your voice channel member list, so it is worth
     setting.

Everything else on this page (description, tags, privacy policy URL) is only used for public
bot listings, which nakatsu must never be part of. Leave it blank.

## B. The Bot tab and your token

Open **Bot** in the left sidebar. This page produces the token and controls what the bot is
allowed to see.

### B.1 Generating the token

The modern portal does **not** show you the token when the bot is created. You have to reset it
to reveal it.

1. Under the bot's username, find the **Token** section and click **Reset Token**.
2. Confirm the dialog. If your Discord account has 2FA enabled, you will be prompted for a code
   here. If you do not have 2FA on the account, Discord may require you to enable it before it
   will let you manage a bot at all.
3. The token is now displayed. **Copy it immediately.**

The token is shown exactly once. Navigating away, refreshing, or closing the tab loses it
permanently, and your only recourse is to reset again (which invalidates the previous one). If
nakatsu is already running when you reset, it will be disconnected and will need the new token.

A token looks roughly like `MTIzNDU2Nzg5MDEyMzQ1Njc4.GaBcDe.FgHiJkLmNoPqRsTuVwXyZ...`, three
dot-separated segments. If what you copied has no dots in it, you have copied the Application
ID or the Public Key by mistake.

**The token is a password.** Anyone holding it can act as your bot, in every server it has been
added to, with every permission it holds. It goes in `nakatsu.toml`, which is gitignored. If it
ever ends up in a commit, a screenshot, a paste site, or a log, hit **Reset Token** at once.
Discord also scans public GitHub repositories for leaked tokens and will invalidate them
automatically, which is a safety net, not a plan.

### B.2 Authorization flow toggles

Below the token, set these two:

| Setting | Value | What it does |
|---|---|---|
| **Public Bot** | **OFF** | When on, anyone with your Application ID can add the bot to their own server. nakatsu is a private, single-guild, self-hosted tool and rebroadcasts a licensed audio stream; it must not be addable by strangers |
| **Requires OAuth2 Code Grant** | **OFF** | This forces a full OAuth2 authorization-code exchange on install, which only makes sense if you are running a web service to complete it. Turning it on will make the invite link in Section D fail |

Turning **Public Bot** off is not merely a preference. It is the mechanism that enforces
SEC-004 in the specification: nakatsu is not to be publicly listed, verified, or distributed as
a hosted service.

### B.3 Privileged Gateway Intents

Scroll to **Privileged Gateway Intents**. There are three, and **nakatsu needs none of them**:

| Intent | Setting | Why nakatsu does not need it |
|---|---|---|
| **Presence Intent** | **OFF** | nakatsu never inspects who is online or what they are playing |
| **Server Members Intent** | **OFF** | The only member record nakatsu ever needs is its own, and it fetches that over the REST API at bind time. REST is not gated by gateway intents |
| **Message Content Intent** | **OFF** | nakatsu is driven entirely by slash commands and never reads message text |

If any of these are on, turn them off. Enabling a privileged intent you do not use has two real
costs: it widens what a leaked token exposes, and it forces you through Discord's bot
verification review once the bot reaches 100 servers.

The two intents nakatsu **does** use, `GUILDS` and `GUILD_VOICE_STATES`, are non-privileged.
They are requested in code and need no portal toggle. `GUILD_VOICE_STATES` is what lets nakatsu
see who is sitting in the bound voice channel, which the empty-channel idle timer depends on.

### B.4 Other settings on this page

- **Server Members Intent** aside, the **Bot Permissions** grid near the bottom of this page is
  only a default suggestion for the portal's own install link. If you use the URL from Section
  D, this grid is ignored. Setting it does no harm.
- Leave **Interactions Endpoint URL** blank. That is for HTTP-based interaction handling, which
  requires a public HTTPS endpoint. nakatsu receives interactions over the gateway, which needs
  no inbound connectivity at all.

## C. The Installation tab

Open **Installation** in the left sidebar. This tab is newer than most bot tutorials on the
internet, and its defaults are wrong for nakatsu.

### C.1 Installation Contexts

Discord now supports two kinds of install, and new applications default to allowing both:

| Context | What it means | nakatsu |
|---|---|---|
| **Guild Install** | The app is added to a server. It gets a member entry, can hold permissions, and can join voice channels | **Required** |
| **User Install** | The app is attached to a user account and follows them around, usable in DMs and in servers where it is not a member | **Must be off** |

Tick **Guild Install**. Untick **User Install**.

A user-installed app has no guild member record and therefore cannot hold voice permissions or
join a voice channel. Leaving it enabled produces an install path that appears to succeed and
then cannot do anything, which is a confusing failure to debug.

### C.2 Install Link

The dropdown offers three options:

| Option | Use it when |
|---|---|
| **Discord Provided Link** | You want the portal to generate and host the invite for you. Fine, and the simplest choice |
| **Custom URL** | You have your own landing page. Not applicable here |
| **None** | You will construct your own OAuth2 URL, as described in Section D |

Either **Discord Provided Link** or **None** works. If you pick the provided link, you must
configure the defaults below, because that is what the link will request.

### C.3 Default Install Settings

Visible only when Install Link is set to **Discord Provided Link**. Under the **Guild Install**
heading:

**Scopes** (add both):

| Scope | Purpose |
|---|---|
| `bot` | Adds the application to the server as a bot member. Without this it is not a bot |
| `applications.commands` | Permits registering and receiving slash commands. Without this, `/speaker` and every later command silently never appear |

**Permissions** (add these):

| Permission | Needed for |
|---|---|
| `Connect` | Joining the voice channel |
| `Speak` | Transmitting audio once joined |
| `View Channel` | Only if you plan to use `notify_channel_id` |
| `Send Messages` | Only if you plan to use `notify_channel_id` |

Do not grant Administrator. It is a common shortcut in bot tutorials and it is a bad habit:
it makes every permission problem invisible until something unrelated breaks, and it hands a
leaked token complete control of your server.

Save your changes at the bottom of the page.

## D. Inviting the bot to your server

Two routes. They produce the same result, so pick either.

### D.1 Route one: the OAuth2 URL Generator

1. Open **OAuth2** in the left sidebar, then find the **URL Generator** section.
2. Under **Scopes**, tick:
   - `bot`
   - `applications.commands`
3. A **Bot Permissions** panel appears once `bot` is ticked. Under the **Voice Permissions**
   column, tick:
   - `Connect`
   - `Speak`
4. If you intend to use `notify_channel_id`, also tick `View Channel` and `Send Messages` under
   Text Permissions.
5. Copy the **Generated URL** from the bottom of the page.

### D.2 Route two: build the URL yourself

Substitute your Application ID from Section A:

```
https://discord.com/oauth2/authorize?client_id=YOUR_APPLICATION_ID&scope=bot+applications.commands&permissions=3145728
```

The `permissions` parameter is a bitfield. To compute your own:

| Permission | Bit | Decimal value |
|---|---|---|
| View Channel | 1 << 10 | 1024 |
| Send Messages | 1 << 11 | 2048 |
| Connect | 1 << 20 | 1048576 |
| Speak | 1 << 21 | 2097152 |

Add the ones you want:

| Configuration | Sum | Value |
|---|---|---|
| Voice only | 1048576 + 2097152 | **3145728** |
| Voice plus the notify channel | 1024 + 2048 + 1048576 + 2097152 | **3148800** |

### D.3 Completing the install

1. Open the URL in a browser where you are signed in to Discord.
2. Pick your server from the **Add to Server** dropdown. Only servers where you hold **Manage
   Server** appear here; if yours is missing, that is why.
3. Review the permission list. It should show exactly Connect and Speak (plus the two text
   permissions if you added them). If it shows a long list, you have the wrong permissions
   integer.
4. Click **Authorize** and complete the captcha.

### D.4 What to expect afterwards

- The bot appears in your server's member list, shown as **offline**. This is correct. A bot is
  only online while its process is running, and you have not started nakatsu yet.
- Slash commands do **not** exist yet either. nakatsu registers them guild-scoped when it
  connects, which happens on first run. Guild-scoped registration propagates immediately, as
  opposed to the roughly one hour that global commands take.
- If you later change the permissions you want the bot to have, re-running the invite URL with
  a new permissions value updates them. You do not need to kick and re-add it.

## E. Find your Guild ID

"Guild" is Discord's internal word for a server.

1. In the Discord client, open **User Settings** (the gear icon next to your name, bottom
   left).
2. Go to **Advanced** and turn on **Developer Mode**.
3. Close settings. Right-click your server's icon in the left rail, or its name at the top of
   the channel list, and choose **Copy Server ID**.

That is your `guild_id`. It is an 18 to 19 digit number.

While Developer Mode is on, you can also right-click any text channel and choose **Copy Channel
ID** if you want to set the optional `notify_channel_id`.

## F. Channel-level permission overrides

This is the single most common reason `/speaker on` fails after a correct install.

Discord permissions apply at the server level but can be **overridden per channel**. A bot with
server-wide Connect and Speak can still be denied both in one specific voice channel.

1. Right-click your target voice channel and choose **Edit Channel**.
2. Open the **Permissions** tab.
3. Confirm that nakatsu's role (Discord creates one named after your application) is not denied
   **Connect** or **Speak**, either directly or through `@everyone`.

nakatsu checks both before joining and names the missing permission in its reply rather than
failing silently, so you will be told which one is wrong.

## What nakatsu deliberately does not need

Worth stating explicitly, because most bot setup guides ask for some of these and you may
wonder whether you have missed a step.

| Not needed | Why |
|---|---|
| Any privileged gateway intent | See Section B.3. The two intents nakatsu uses are non-privileged and need no toggle |
| An Interactions Endpoint URL | Interactions arrive over the gateway. nakatsu needs no inbound connectivity, no public hostname, and no TLS certificate |
| Bot verification | Verification applies at 100 servers. nakatsu is deliberately single-guild, and must not be submitted for verification (SEC-004) |
| A Spotify client ID, client secret, or redirect URI | nakatsu makes no Spotify Web API calls at all. The Discord bot token is the only secret in the project (SEC-002) |
| Administrator permission | Connect and Speak are sufficient. See Section C.3 |
| Port forwarding or a reverse proxy | All Discord traffic is outbound. The only inbound requirement is UDP 5353 on your LAN, for mDNS |

## Next steps

With your token and guild ID in hand, continue at
[Configuration](../README.md#configuration) in the README, then
[First run and pairing](../README.md#first-run-and-pairing).
