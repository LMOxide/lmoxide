# Hosting a server

[← README](../README.md)

This runs a public LMOxide server from the published images, with Docker. Nothing is built, so
you don't need Rust or Node.

| Service | Image | What it is |
|---|---|---|
| `lmoxide` | `ghcr.io/lmoxide/lmoxide` | the game server (every game mode), the REST API and the patch server, in one process |
| `caddy` | `caddy:2` | HTTPS in front of everything on the HTTP side (certificates from Let's Encrypt) |
| `webui` | `ghcr.io/lmoxide/lmoxide-webui` | the website: server status, registration, accounts, the admin console |
| `dev-ui` | `ghcr.io/lmoxide/lmoxide-dev-ui` | the debugger and the world editor |
| `discord-bot` | `ghcr.io/lmoxide/lmoxide-discord-bot` | optional (the `discord` profile): accounts and GM levels through Discord |

## What you need

- A Linux machine with a public IP address, Docker and the Docker Compose plugin.
- A host name (e.g. `lmo.example.org`) with a DNS record pointing at the machine. Players,
  browsers and Caddy's certificate all use it.
- **Your own copies of the game client**, extracted: the Windows client and the Linux client.
  LMOxide can't distribute them. The patch server builds player installs from them (patched for
  your server), so players don't need a copy of their own.

## Ports

| Port | Protocol | What |
|---|---|---|
| 80 | TCP | HTTP: certificates, the redirect to HTTPS, and the patch server for the game client (it speaks only plain HTTP) |
| 443 | TCP, UDP | HTTPS: the web UI, the dev UI, the API (`/api/`), the patch server for LMOxide patchers |
| 7100, 7103, 7104 | TCP | the game modes' universe ports: Progression, Maxxed, World Editor |
| 7101, 7102 | TCP | territory and game |
| 7200 | TCP | chat |

Open these in the firewall. Nothing else needs to be reachable: the API and the patch server
listen on port 8080 inside the compose network only. To leave a game mode out, remove it from
`modes` in `docker/lmoxide.toml` and its port from `docker-compose.yml`.

The game ports are published straight from the `lmoxide` container, so the server sees each
player's address. If they have to go through a TCP proxy instead (Traefik, HAProxy, nginx
`stream`), turn on the PROXY protocol on both sides: see "Behind a TCP proxy" below. Without it
every player has the proxy's address, and one person guessing passwords locks everyone out.

## Addresses

Everything on the HTTP side shares the one host name (`docker/Caddyfile`):

| Path | Goes to |
|---|---|
| `/` and every other path | the web UI |
| `/api/...` | the REST API (`/api` is stripped: `/api/v1/status` is the API's `/v1/status`) |
| `/dev/` | the dev UI (`/dev/debugger/`, `/dev/editor/`) |
| `/control/`, `/patch/`, `/auth/`, `/track`, `/rest/`, `/banner`, `/lmoxide/`, `/client-kit.tar.gz` | the patch server, on HTTP (port 80) and HTTPS |

Both UIs call the API at `/api` on their own origin, so there is no CORS to set up. Players
point their patcher at `https://lmo.example.org` (or `http://`).

The client sends every chat line it is about to send, tells included, to `/rest/chat_filter`
with the text in the query string. The patch server logs only its length (at debug); keep that
path out of a proxy's access log too, or log it without the query string.

## First start

1. Get the compose files. Clone the repository, or download `docker-compose.yml`, `docker/` and
   this file from it:

   ```sh
   git clone https://github.com/LMOxide/lmoxide.git && cd lmoxide
   ```

   The rest happens in that folder. `content/` (a submodule) is not needed: the image has it.

2. Copy the settings and fill them in:

   ```sh
   cp docker/.env.example .env
   cp docker/lmoxide.example.toml docker/lmoxide.toml
   mkdir -p patchers     # patcher builds for self-updates (below); Docker would make it root's
   ```

   | File | Set |
   |---|---|
   | `.env` | `LMOXIDE_PUBLIC_HOST` (your host name); `LMOXIDE_WINDOWS_CLIENT` and `LMOXIDE_LINUX_CLIENT` (the client folders on this machine) |
   | `docker/lmoxide.toml` | `public_host`, and the host name in `api-url` and `website`; `server-name`; `registration` (below) |

   The client folders are mounted read-only. They must be readable by the container's user
   (uid 10001).

3. Start it:

   ```sh
   docker compose up -d
   docker compose logs -f lmoxide
   ```

   The first start hashes both clients for the patch server, which takes a minute or two.

4. Create your admin account (GM level 4). The password is asked for:

   ```sh
   docker compose exec lmoxide lmoxide game account create <you> --gm-level 4
   ```

5. Open `https://lmo.example.org` and sign in. The admin console is there. The dev UI is at
   `https://lmo.example.org/dev/`.

Players install the client with the [LMOxide patcher](https://github.com/LMOxide/lmoxide-patcher/releases)
pointed at `https://lmo.example.org`.

### Who may register

`registration` in the `[api]` table of `docker/lmoxide.toml`:

| Value | |
|---|---|
| `closed` | only admins create accounts (web UI, or `lmoxide game account create`) |
| `open` | anyone, from the web UI's register page |
| `discord` | only through the Discord bot, for members of your Discord server |

### Other admin commands

```sh
docker compose exec lmoxide lmoxide game account --help      # create, passwd, gm, ban, unban, list, delete
docker compose exec lmoxide lmoxide game account gm <user> 2  # 1 alpha tester, 2 contributor, 3 moderator, 4 admin (docs/SECURITY.md)
docker compose exec lmoxide lmoxide api key create <name> --scope read   # an API key for a script
```

## The Discord bot

Optional. It needs a Discord application, an API key and its settings. The bot's
[DEPLOYING.md](https://github.com/LMOxide/lmoxide-discord-bot/blob/main/docs/DEPLOYING.md)
explains the Discord side (the token, the Server Members intent, inviting it, role order).

1. The API key (the secret is printed once):

   ```sh
   docker compose exec lmoxide lmoxide api key create discord-bot --scope discord
   ```

2. The two secrets, readable by the bot's user (uid 10002):

   ```sh
   mkdir -p secrets
   printf '%s' '<Discord bot token>' > secrets/discord_token
   printf '%s' 'lmox_...' > secrets/discord_bot_key
   sudo chown 10002 secrets/discord_token secrets/discord_bot_key
   sudo chmod 400 secrets/discord_token secrets/discord_bot_key
   ```

3. Its settings: `cp docker/discord-bot.example.toml docker/discord-bot.toml`, then fill in
   your Discord server's id, the bot admins, the roles and `webui_url`.

4. Turn it on: uncomment `COMPOSE_PROFILES=discord` in `.env`, then `docker compose up -d`.
   Set `registration = "discord"` in `docker/lmoxide.toml` if the bot should be the only way to
   get an account (`docker compose restart lmoxide`).

The bot talks to the API on the compose network (`http://lmoxide:8080`) and opens no ports. Its
database (the members' account keys) is in the `discord-bot-data` volume.

## Patcher self-updates

The GUI patcher updates itself when the server offers a newer build. The patch server offers
whatever is in the folder `LMOXIDE_PATCHER_DIR` (`./patchers` by default), mounted at
`/patchers` (`patcher-dir` in `docker/lmoxide.toml`). Files must be named
`<name>-<version>-<platform>[.exe]`, and the
[patcher's releases](https://github.com/LMOxide/lmoxide-patcher/releases) already are:

```sh
mkdir -p patchers && cd patchers
v=0.2.0
curl -fLO https://github.com/LMOxide/lmoxide-patcher/releases/download/v$v/lmoxide-patcher-gui-$v-windows.exe
curl -fLO https://github.com/LMOxide/lmoxide-patcher/releases/download/v$v/lmoxide-patcher-gui-$v-linux
cd .. && docker compose kill -s HUP lmoxide     # rescan the folder (or restart lmoxide)
```

`kill -s HUP` doesn't stop the server: the patch server rescans and re-signs (a few seconds).

The newest version of each name and platform is offered, signed with the server's manifest key.
A patcher takes it only if it trusts that key (it has installed from this server before). The
command-line patcher's releases (`lmoxide-patcher-<version>-linux`, `-windows.exe` from
[lmoxide's releases](https://github.com/LMOxide/lmoxide/releases)) work the same way, for
`lmoxide-patcher self-update`. macOS builds don't update themselves.

## Updating

```sh
tools/docker-update.sh
```

does everything: `git pull` (compose files, `docker/Caddyfile`), `docker compose pull`,
`docker compose up -d`, and recreates Caddy when the Caddyfile changed (a running Caddy keeps
the file it started with). It is safe to run unattended, e.g. hourly from cron:
`0 * * * * cd /srv/lmoxide && tools/docker-update.sh >>update.log 2>&1`. With images built from
source: `tools/docker-update.sh --build`.

By hand, the same without the Caddy step:

```sh
git pull
docker compose pull
docker compose up -d
```

`latest` follows the newest release. To stay on one, set the versions in `.env`
(`LMOXIDE_VERSION=0.2.0`, ...) and change them when you update. Read the release notes first:
a release can need new settings in `docker/lmoxide.toml`, and the compose files may change
(`git pull`).

The game data (`content/`) comes with the `lmoxide` image, so it updates with it.

## Backups

The `data` volume holds everything that matters:

| File | What |
|---|---|
| `lmoxide.db` | the database: accounts, characters, friendships, bans, API keys, the audit log, and the login key (patched into every client the server hands out: a new one means every player has to update) |
| `patch-data/manifest-signing.key` | the patch server's signing key (patchers trust it: a new one makes them ask again) |
| `patch-data/` | the patch server's caches |
| `content-work/`, `content-work-review.json` | the world editor's working copy (with the contributors' branches) and the admins' decisions on their commits, if you use it |

Stop the server for a consistent copy:

```sh
docker compose stop lmoxide
docker run --rm --volumes-from "$(docker compose ps -aq lmoxide)" -v "$PWD":/backup \
  debian:bookworm-slim tar czf /backup/lmoxide-data-$(date +%F).tar.gz -C /data .
docker compose start lmoxide
```

Restore by extracting such a file into the volume the same way (`tar xzf ... -C /data`) while
the server is stopped. With the bot, back up the `discord-bot-data` volume as well.

## The world editor

The World Editor mode (port 7104) saves into a git checkout of the content in the data volume
(`editor-content-dir`, `/data/content-work`). The server makes it on its first start (a copy of
the content the image plays, committed, its `origin` the content repository); without it the
World Editor's worlds would be empty. At every start after that it takes the image's content again
(committed on top) when the copy has no unpublished edits, so after `docker compose pull` the
World Editor edits what players play. With unpublished edits it keeps the copy as it is and logs
a warning ("content working copy ... not brought up"): commit and merge or discard them, then restart.

The web UI's **Push** sends merged branches on. The image's own content folder can't take them,
so point it at your copy of the content repository: create an SSH key in the data volume
(`ssh-keygen -t ed25519 -N "" -f /data/content-push-key`), add `content-push-key.pub` to that
repository as a deploy key with write access (GitHub: Settings → Deploy keys; no account is
needed for the server), and set `content-push = "git@github.com:<you>/lmoxide-content.git"` and
`content-push-key = "/data/content-push-key"`. Servers take pushed content in from their next
start, once their image or `content/` has it.

How edits are reviewed and published: [WORLD-EDITOR-CONTENT.md](WORLD-EDITOR-CONTENT.md).

## Variations

<details>
<summary>The dev UI on its own host name</summary>

Instead of `/dev/`, give the dev UI e.g. `dev.lmo.example.org` (a second DNS record) with its own
`/api`, in `docker/Caddyfile`:

```caddy
dev.lmo.example.org {
	encode zstd gzip
	handle_path /api/* {
		reverse_proxy lmoxide:8080
	}
	handle {
		reverse_proxy dev-ui:8080
	}
}
```

</details>

<details>
<summary>Behind a TCP proxy (Traefik, HAProxy)</summary>

The game ports speak their own TCP protocol, so a proxy can only pass them through as TCP, and
the server would see the proxy's address for every player. The login lockout (10 failed logins
per address in 15 minutes) and the connection cap (`max-connections-per-ip`) would then hit all
players at once. The proxy has to send the PROXY protocol header (version 1 or 2), and the server
has to be told which addresses are proxies, in the `[game]` table of `docker/lmoxide.toml`:

```toml
# the proxy's address or network (here: the compose network Traefik runs in)
proxy-protocol-from = "172.18.0.0/16"
```

Connections from those addresses must start with a PROXY header (others are refused); the
address in it is the player's. Connections from anywhere else are taken as they are, so ports
published directly keep working. Set it to the proxy's own address or network only: whoever can
connect from there can claim any address.

Traefik (file provider), one TCP router and service per port (7100, 7101, 7102, 7103, 7104,
7200), each port an entry point:

```yaml
tcp:
  routers:
    lmo-7100:
      entryPoints: [lmo-7100]
      rule: HostSNI(`*`)
      service: lmo-7100
  services:
    lmo-7100:
      loadBalancer:
        proxyProtocol:
          version: 2
        servers:
          - address: lmoxide:7100
```

HAProxy: `server lmoxide lmoxide:7100 send-proxy-v2` in a `mode tcp` backend per port.

The game client reaches territory, game and chat at `public_host` and the ports the server was
given, so the proxy must listen on the same port numbers. Remove the game ports from
`docker-compose.yml`'s `lmoxide` service when only the proxy should reach them. The HTTP side
(Caddy or Traefik's HTTP routers) needs nothing new: the API reads `X-Forwarded-For`
(`trust-forwarded-for`).

</details>

<details>
<summary>Building the images yourself</summary>

With the web UI, dev UI and bot repositories checked out next to this one:

```sh
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
```

The web UI's Discord invite button is set when it is built:
`docker build --build-arg VITE_DISCORD_INVITE=https://discord.gg/... -t lmoxide-webui:latest ../lmoxide-webui`.

</details>

<details>
<summary>Without Docker</summary>

Each release has `lmoxide-<version>-x86_64-linux.tar.gz`: the binaries (`bin/`), `content/`,
the Linux client overlay (`linux-overlay/`), `reference/` and `lmoxide.example.toml`. It runs on Linux with
glibc 2.36 or newer (Debian 12, Ubuntu 24.04). Set `LMOXIDE_CONTENT_DIR` to the `content/`
folder and `LMOXIDE_REFERENCE_DIR` to `reference/` (the world editor's catalogs), change the paths in
the config (`data_dir`, the client folders, `linux-overlay-dir`) and
run `bin/lmoxide --config lmoxide.toml`. Put a reverse proxy in front as `docker/Caddyfile`
does, and serve the web UI and dev UI from their release files.

</details>

<details>
<summary>On Pelican Panel</summary>

[`pelican/egg-lmoxide.json`](../pelican/egg-lmoxide.json) is an egg for [Pelican Panel](https://pelican.dev).
It installs the release tarball and runs `lmoxide` from it. The server's variables and allocations set the
ports, the public host, registration and the client folders. [pelican/README.md](../pelican/README.md) lists
the variables, the ports and how to mount the game clients read-only.

</details>

Before opening the server to the internet, read the deployment checklist in
[SECURITY.md](SECURITY.md).
