# Server admin guide: running mvid-bridge + LiveKit

mvid works on **any** Mumble server (1.4 or newer) without server changes.
Clients then stream peer to peer, which works for small groups: each sharer
uploads one copy of the stream per viewer, up to 4 viewers by default.

If you run **mvid-bridge** next to your Murmur, clients in your server switch
to a LiveKit SFU automatically. Each sharer then uploads once, any number of
people can watch, and nobody's IP address is shown to other users.

What you deploy (`deploy/docker-compose.yml`):

| Service | Purpose |
|---|---|
| `livekit` | LiveKit SFU (single node, no Redis) |
| `mvid-bridge` | A Mumble bot: announces the SFU, issues per-channel tokens, keeps rooms in sync with channels |
| `caddy` | TLS (Let's Encrypt) for `wss://<your LiveKit domain>` |
| `mumble-server` | Only with `--profile test`: a throwaway Murmur for trying things out |

The bridge never sees or relays media. It only handles signalling and tokens.

## Requirements

- A Linux host with a public IPv4 address (IPv6 optional) and Docker Engine
  with the compose plugin (`docker compose version` ≥ 2.20). It can be the
  Murmur host or a different one.
- A DNS name for LiveKit, for example `lk.example.org`, pointing at that host.
- Roughly 1 vCPU and 1 GB RAM per few dozen concurrent video streams. An SFU
  forwards packets and does not transcode, so bandwidth is what matters:
  about 1.5–3 Mbit/s per screen share per viewer.
- Admin rights on your Murmur, to register the bot and edit the root channel
  description.

## 1. Get the files

```sh
git clone https://github.com/GameOneDev/mvid.git mvid && cd mvid/deploy
cp .env.example .env
cp mvid-bridge.example.toml mvid-bridge.toml
```

## 2. Configure

`.env`:

- `LIVEKIT_DOMAIN`: the DNS name above.
- `ACME_EMAIL`
- `LIVEKIT_API_KEY`: keep `mvid`, or change `webhook.api_key` in `livekit.yaml`
  to match.
- `LIVEKIT_API_SECRET`: at least 32 random characters, for example from
  `openssl rand -base64 48 | tr -d '\n/+='`.

`mvid-bridge.toml` (every option is commented in the file; the authoritative
schema is `crates/mvid-bridge/src/config.rs`). The file is parsed strictly:
an unknown section or key stops the bridge with `unknown field ...`.

- `[mumble] host` and `port`: your Murmur. With `--profile test`, use
  `host = "mumble-server"`.
- `username`, and `password` if the server has one (or put it in `.env` and
  pass it as `MVID_MUMBLE_PASSWORD`).
- `cert_path`: keep `/var/lib/mvid-bridge/cert.pem`, which is in the
  `bridge-data` volume. The key defaults to `key.pem` next to it.
- `server_cert_sha1`: **pin your Murmur's certificate.** The command to read
  it is in the file. Murmur's default certificate is self-signed, and without a
  pin the bridge verifies the certificate against the public CA roots for
  `host`, which fails for a self-signed certificate. Leave the pin unset only
  if Murmur has a CA-signed certificate (for example Let's Encrypt). There is
  no trust-on-first-use. `accept_invalid_cert = true` skips verification
  entirely and is only meant for the throwaway `--profile test` Murmur.
- `[livekit] public_url`: `wss://` followed by your `LIVEKIT_DOMAIN`. This is
  the URL every client receives, and compose does **not** fill it in from
  `.env`: set it in the TOML.
- `api_url = "http://livekit:7880"` (already set) lets the bridge reach the
  LiveKit API on the compose network.
- Leave `api_secret` out of the TOML. Compose passes `LIVEKIT_API_KEY` and
  `LIVEKIT_API_SECRET` from `.env` as `MVID_LIVEKIT_API_KEY` and
  `MVID_LIVEKIT_API_SECRET`, which override the file. These two and
  `MVID_MUMBLE_PASSWORD` are the only settings read from the environment.
- `[bridge]`: optional. `allowed_channels` limits tokens to some channels
  (ids or exact names; default all), `require_cert` (default `true`) refuses
  tokens to users without a client certificate, `server_key` fixes the
  room-name prefix
  (see the troubleshooting table), and `pacer_rate` / `pacer_burst` are
  covered in section 9.

Then check it:

```sh
docker compose build mvid-bridge
docker compose run --rm --no-deps mvid-bridge check-config
```

`check-config` prints warnings (for example a missing pin), the effective
settings, and the bot's certificate hash once it exists.

## 3. Create the bot's identity (certificate)

Clients trust the bridge by its **certificate hash**, the SHA-1 of its client
certificate. That is the same value Mumble shows for every user. The
certificate must therefore be persistent and backed up.

The simplest way is to let the bridge create it in its data volume and print
the hash and the root tag:

```sh
docker compose run --rm --no-deps mvid-bridge gen-cert
# certificate SHA-1: 3f2a...
# root channel tag:  mvid:v1;h=3f2a...
```

The bridge also creates `cert.pem` and `key.pem` by itself on first start if
both are missing, and logs the hash and tag (`bridge identity`). Running
`gen-cert` again later only prints them.

To use a certificate you created yourself (PEM certificate plus PKCS#8 key,
for example ECDSA P-256 from `../scripts/gen-bridge-cert.sh ./bridge-identity`), copy it into
the volume before the first start and give it to the container's `mvid` user
(uid 10001), because `docker compose cp` writes files as root:

```sh
docker compose create mvid-bridge
docker compose cp bridge-identity/. mvid-bridge:/var/lib/mvid-bridge/
docker compose run --rm --no-deps --user root --entrypoint chown mvid-bridge \
    -R 10001:10001 /var/lib/mvid-bridge
```

**Back up the `bridge-data` volume.** If the certificate is lost, every user
must trust the new bridge again, unless you use the root tag. With the root
tag, you only update the tag.

## 4. Start

```sh
docker compose up -d --build
docker compose logs -f mvid-bridge
```

The bot appears in your Mumble server's default channel (normally the root
channel) as `mvid-bridge`, muted and deafened.

## 5. Register the bot and set permissions

- **Register it.** In Mumble, right-click the bot and choose **Register**.
  This reserves the name for the bot's certificate, so nobody else can connect
  as `mvid-bridge`.
- **Permissions.** No special ACL is needed. Plugin messages are not subject
  to ACLs, and every client, the bot included, receives the state of all
  users. Make sure that:
  - The bot can connect: whitelist it if you use `certrequired`, a server
    password or a registration-only setup.
  - Nothing moves, kicks or bans it. Some admin bots kick idle or muted users.
    Exempt it.
  - It is allowed to stay muted and deafened.
- **Optional:** put it in a group such as `bots` and hide it with a
  restricted channel. The bot does not need to be in any particular channel.

## 6. Publish the trust tag (recommended)

Put the root tag printed in step 3 into the **root channel's description**:

```
mvid:v1;h=3f2a9c...(40 hex chars)
```

Keep the **whole** root description under **128 characters, HTML included**.
Mumble only sends shorter descriptions to clients when they connect. Longer
ones are fetched only when a user opens them, and until then mvid cannot see
the tag. The tag is 50 characters, which leaves room for a short welcome line.
Put longer server information in the welcome text instead (`welcometext` in
`mumble-server.ini`).

To edit it: right-click **Root** → **Edit** → description. Paste the tag into
the **Source Text** tab, so the rich-text editor does not wrap it in a long
HTML document. To check the result, look at mvid-app's status line once the
bridge has announced itself: `Bridge: <hash> (trusted: server tag)` means the
tag was read. A trust prompt or `(untrusted)` means it was not (description
too long, or a different hash).

Without the tag, clients still find the bridge, but each user is asked once
whether to trust it (trust on first use). Managed clients can also preinstall
the hash in `trusted_bridges` in the mvid-app config. Details are in
[PROTOCOL.md](PROTOCOL.md#trust-model).

## 7. Ports and firewall

| Port | Proto | Service | Required |
|---|---|---|---|
| 80 | TCP | Caddy (ACME HTTP-01, redirect) | yes |
| 443 | TCP | Caddy → LiveKit signalling (`wss://LIVEKIT_DOMAIN`) | yes |
| 443 | UDP | Caddy HTTP/3 | optional |
| 7881 | TCP | LiveKit ICE over TCP (fallback when UDP is blocked) | yes |
| 7882 | UDP | LiveKit ICE over UDP (single-port mux) | yes |
| 3478 | UDP | LiveKit TURN/UDP | only if TURN is enabled |
| 5349 | TCP | LiveKit TURN/TLS | only if TURN is enabled |
| 64738 | TCP+UDP | Murmur | already open for your Mumble server; `--profile test` only |
| 7880, 8090 | TCP | LiveKit API, bridge webhooks | **internal only. Do not publish.** |

The bridge needs outbound TCP to Murmur. LiveKit sends webhooks to
`http://mvid-bridge:8090` on the compose network.

`rtc.use_external_ip: true` makes LiveKit discover its public IP via STUN. On a
LAN-only test setup, set it to `false` and set `rtc.node_ip` to the LAN
address. Otherwise clients receive an unreachable candidate.

## 8. TURN/TLS on port 443 (restrictive networks)

Some corporate and hotel networks only allow outbound TCP 443. LiveKit's
embedded TURN server can relay media over TLS on 443. It needs its own
hostname, for example `turn.example.org`, and a certificate for that name.
Because Caddy already uses 443 on this host, pick one of these:

- **Port 5349.** Set `turn.enabled: true`, `domain`, `tls_port: 5349`,
  `cert_file` and `key_file` in `livekit.yaml`, publish `5349/tcp` and
  `3478/udp`, and mount the certificate. This is simple, but it does not help
  networks that only allow 443.
- **A second IP address.** Bind TURN to `<second IP>:443` in
  `docker-compose.yml` (`"203.0.113.2:443:5349/tcp"`).
- **SNI routing on one IP.** Put an L4 proxy on 443 that routes by SNI:
  `turn.example.org` → `livekit:5349`, everything else → Caddy. Options are
  Caddy built with the `layer4` module, HAProxy or nginx `stream`. Set
  `external_tls: true` if the proxy terminates TLS.

This embedded TURN only relays to this SFU. It does not help mvid's direct
P2P mode, which needs a general-purpose TURN server such as coturn.

## 9. Murmur plugin-message rate limits

Murmur limits plugin messages per user and **silently drops** the excess. The
`mumble-server.ini` settings are `pluginmessagelimit` (messages per second)
and `pluginmessageburst`. The code defaults are **4/s, burst 15**. Note that
the sample ini file shows a commented-out `1` / `5`, and some distributions
ship it uncommented.

- **Recommended:** keep the defaults (4 / 15) or raise them, for example to
  8 / 30 on busy servers. mvid paces itself at 2 msg/s, burst 8, and backs off
  to 0.8 msg/s, burst 1, when it detects drops.
- **Minimum:** 1 / 1 still works, but setting up a P2P stream then takes
  about 30 seconds.
- **The bridge is limited too.** Its announcements are batched, one message to
  up to 100 users, and everything it sends is paced by `pacer_rate` and
  `pacer_burst` in the `[bridge]` section of `mvid-bridge.toml` (default
  2 msg/s, burst 8). The bridge gets no feedback about drops and does not back
  off, so these **must not exceed** the server's `pluginmessagelimit` /
  `pluginmessageburst`. With a packaged ini that sets 1 / 5, use
  `pacer_rate = 1.0` and `pacer_burst = 4.0`. Token replies are single
  messages. The bridge re-announces itself to everyone every
  `announce_interval_secs` (default 60 s).

## 10. Upgrades and backups

```sh
git pull
docker compose pull          # livekit, caddy (versions are pinned in the file)
docker compose up -d --build
```

Back up the `bridge-data` volume (bot identity), `deploy/.env` and
`deploy/mvid-bridge.toml`. `caddy-data` holds the ACME account and
certificates, which are re-issued automatically if lost.

## Troubleshooting

| Symptom | Check |
|---|---|
| Clients say "no bridge" | `docker compose logs mvid-bridge`: did it reach ServerSync? Is the bot visible in Mumble? Is the plugin enabled on the client? (Plugin data only reaches enabled plugins.) The app learns about the bridge from its announcements: when the bridge connects, when a user connects, when a plugin in the bridge's channel probes it, and every `announce_interval_secs`. The plugin keeps the latest announcement and hands it to an app that connects later, so a late app does not have to wait for the periodic one. |
| Clients see the bridge but do not trust it | The root tag is missing, the description is too long (over 128 characters with HTML), or the tag hash differs from the bot's current certificate. Check with `scripts/gen-bridge-cert.sh --hash`. |
| "Video bridge refused: <reason>" in the app | The reason comes from the bridge: `channel_not_allowed` (the user's channel is not in `[bridge] allowed_channels`), `unknown_session` (the bridge's user mirror has not caught up yet), `bad_public_key` or `internal_error`. The app then uses P2P. |
| "The video bridge requires a Mumble certificate" in the app | The bridge answered `cert_required`: the user has no client certificate and `[bridge] require_cert` is on (the default). Mumble's Certificate Wizard creates one; the user must reconnect to the server afterwards. Until then the app uses P2P and does not ask the bridge again. |
| "Video bridge is busy (rate_limited)" in the app | The user asked for tokens more than `token_requests_per_minute` times. The app retries after 5, 15 and 30 s, then uses P2P. A bridge whose outbound queue is full drops token requests silently (`busy`); the app retries those too. |
| Users join, then are kicked after about 1 s | Webhook channel check: the bridge's channel mirror disagrees. Look for reconnect loops in the bridge log. |
| Webhook errors in the LiveKit log | `webhook.api_key` in `livekit.yaml` must equal `LIVEKIT_API_KEY`, and the secret must match on both sides. |
| Signalling works, video never starts | UDP 7882 or TCP 7881 is not reachable from outside, or `use_external_ip` picked the wrong address. Test from outside with `nc -vz <host> 7881`, and check `docker compose logs livekit` for the advertised IP. |
| Caddy cannot get a certificate | DNS does not point at the host yet, or ports 80/443 are blocked. |
| Bridge cannot connect: certificate errors in its log | Without `server_cert_sha1`, a self-signed Murmur certificate is rejected (only CA-signed certificates pass). Set the pin. After a Murmur certificate change the old pin no longer matches: update `server_cert_sha1`. The room-name prefix defaults to the pin, so also set `[bridge] server_key` if you want room names to survive certificate changes. |
| Bridge exits with `invalid config` | `unknown field ...`: the key or section does not exist (compare with `deploy/mvid-bridge.example.toml`). `invalid config value ...`: a required value is missing or out of range. `docker compose run --rm --no-deps mvid-bridge check-config` shows the same messages without starting the bot. |
| P2P works but SFU does not | `[livekit] public_url` in `mvid-bridge.toml` must be `wss://<LIVEKIT_DOMAIN>`; it is not taken from `.env`. Compare it with `check-config` output, and run `curl -I https://LIVEKIT_DOMAIN`, which should return HTTP 200 from LiveKit. |

Logs: `docker compose logs -f livekit mvid-bridge caddy`. For more detail, set
`RUST_LOG=debug,mvid_bridge=trace` in `.env`, or `logging.level: debug` in
`livekit.yaml`.

## Running without Docker

`cargo build --release -p mvid-bridge` produces a single static-ish binary.
Start from `crates/mvid-bridge/mvid-bridge.example.toml` (relative paths in it
are resolved against the config file's directory). The subcommands are `run`
(the default), `check-config` and `gen-cert`; `--config` (or
`MVID_BRIDGE_CONFIG`) selects the file, default `./mvid-bridge.toml`. Run it as
`mvid-bridge --config /etc/mvid-bridge/config.toml` under systemd, with a
dedicated user and a writable state directory (`StateDirectory=mvid-bridge`)
for `cert_path`. Set `[livekit] webhook_listen` to the address LiveKit's
webhooks should reach (default `0.0.0.0:8090`; `GET /healthz` answers there
too). Run livekit-server with the same
`livekit.yaml`, setting the webhook URL to wherever the bridge listens, and a
reverse proxy that provides TLS.
