# Security

nakatsu is a self-hosted, single-operator application. It is not a service, it has no
users other than the person running it, and it is not designed to be one.

## What is secret

| Material | Where it lives | Notes |
|---|---|---|
| Discord bot token | `nakatsu.toml`, gitignored | The only secret in the configuration file |
| Spotify credential blob | `cache/credentials.json`, gitignored | Long-lived. Written by librespot after zeroconf pairing |

There is no Spotify client id, client secret, or redirect URI anywhere in this project,
and none may be added. nakatsu authenticates only through Spotify Connect zeroconf
pairing, so no Spotify credential is ever typed into it.

**`nakatsu.toml` holds a live bot token.** Anyone who obtains it can act as the bot in
any guild it has joined. If it is ever committed, pasted, or logged, revoke it
immediately with **Reset Token** in the Discord Developer Portal — rotating is the only
remedy, deleting the message is not.

**The credential cache is long-lived Spotify credential material.** The cache directory
is created with mode `0700` on Unix (SEC-001). On Windows nakatsu relies on the default
user-profile ACL, which is owner-only for a directory under the operator's own profile;
if you relocate `cache_dir` to a shared volume, set an explicit DACL yourself. Deleting
the blob is `/forget`, or just remove the file.

Setting `remote_visibility = false` disables credential caching entirely. nakatsu is then
discoverable only from the local network and must be re-paired after every restart.

## Do not publish this bot

nakatsu decodes Spotify audio through librespot, which is not an official or sanctioned
Spotify interface, and retransmits it into a Discord voice channel. Running it for
yourself is one thing; offering it to others is another.

Specifically (SEC-004), nakatsu must never be:

- listed on a public bot directory,
- submitted for Discord verification,
- hosted as a shared or multi-tenant service,
- or operated for any guild the operator does not personally control.

It is built for exactly one guild and one Spotify account by design (CON-002), and that
constraint is enforced in code rather than left to good intentions. A Spotify Premium
subscription is required, and retransmitting the stream to an audience may breach the
Spotify Terms of Service regardless of subscription status. That risk is the operator's
to carry, which is the whole reason it stays self-hosted.

## Reporting a vulnerability

Please report security issues privately rather than opening a public issue. Use GitHub's
**Report a vulnerability** button under the Security tab, or contact the maintainer
directly. Include the version or commit, what you observed, and how to reproduce it.

Expect an acknowledgement within a week. Since nakatsu is self-hosted with no deployed
instances, fixes ship as ordinary commits and there is no coordinated release process.
