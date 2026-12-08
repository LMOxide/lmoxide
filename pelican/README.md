# Pelican Panel egg

[← Hosting a server](../docs/HOSTING.md)

[`egg-lmoxide.json`](egg-lmoxide.json) runs LMOxide on [Pelican Panel](https://pelican.dev) (egg format
`PLCN_v3`). Import it in the panel under Admin → Eggs → Import. It runs the game server, the API and the
patch server in one process, as `docker-compose.yml`'s `lmoxide` service does. The web UI, dev UI and
Discord bot aren't part of the egg.

- **Images:** `ghcr.io/pelican-eggs/yolks:debian` runs the server. `ghcr.io/pelican-eggs/installers:debian`
  runs the install.
- **Install:** downloads the release tarball (`LMOXIDE_VERSION`, `latest` by default) and checks it against
  the release's `SHA256SUMS`. It replaces `bin/`, `content/`, `reference/` and `linux-overlay/`, and writes
  `lmoxide.toml` only if the file is missing. A reinstall (or a new version) keeps `data/` and `lmoxide.toml`.
- **Config:** `lmoxide.toml` uses dotted keys (`game.modes = ...`) and no `[tables]`, so the panel can rewrite
  each managed line at every start from the server's variables and allocations: `public_host`, `http.bind`,
  `game.modes`, `game.territory-port`, `game.game-port`, `game.chat-port`, `game.play-gm-level`,
  `game.auto-register`, `api.registration`, `api.trust-forwarded-for`, `patch.server-name`, `patch.client-dir`,
  `patch.linux-client-dir` and `patch.public-http-port`. Lines you add yourself (`patch.api-url`,
  `patch.website`, `game.proxy-protocol-from`, ...) are kept. Don't add `[game]`-style tables to this file:
  TOML can't mix them with dotted keys for the same table.
- **Ready** when the console shows `http: API, patch server`.

## Ports

Each port needs its own allocation on the server. All of them are TCP.

| Variable | Default | What |
|---|---|---|
| primary allocation | | universe port of the Progression mode |
| `MAXED_PORT` | 7103 | universe port of the Maxxed mode |
| `EDITOR_PORT` | 7104 | universe port of the World Editor mode |
| `TERRITORY_PORT` | 7101 | territory |
| `GAME_PORT` | 7102 | game |
| `CHAT_PORT` | 7200 | chat |
| `HTTP_PORT` | 8080 | the API (`/v1/...`) and the patch server |
| `PUBLIC_HTTP_PORT` | 8080 | the HTTP port given to game clients and patchers: `HTTP_PORT`, or 80 if a reverse proxy serves the patch paths there |

## Other variables

| Variable | Default | What |
|---|---|---|
| `LMOXIDE_VERSION` | `latest` | release to install, e.g. `0.1.8` (reinstall to apply) |
| `PUBLIC_HOST` | `127.0.0.1` | host name or IP players reach the server at |
| `SERVER_NAME` | `LMOxide` | name shown by the patcher |
| `REGISTRATION` | `closed` | `open`, `discord` or `closed` (see "Who may register" in HOSTING.md) |
| `AUTO_REGISTER` | `false` | LAN convenience: an unknown login name creates the account |
| `PLAY_GM_LEVEL` | `0` | lowest GM level allowed to play Progression and Maxxed |
| `TRUST_FORWARDED_FOR` | `false` | `true` only behind a reverse proxy that sets `X-Forwarded-For` |
| `WINDOWS_CLIENT_DIR` | `/home/container/clients/windows` | the extracted Windows client |
| `LINUX_CLIENT_DIR` | `/home/container/clients/linux` | the extracted Linux client |
| `RUST_LOG` | `info` | log filter |

## Game clients

The patch server needs your extracted Windows and Linux clients (several GB each). You can upload them to
`clients/windows` and `clients/linux`. To share one copy between servers, create read-only Pelican mounts
instead (Admin → Mounts, e.g. target `/clients/windows`) and set `WINDOWS_CLIENT_DIR` / `LINUX_CLIENT_DIR` to
the targets. Wings only mounts a source that is listed under `allowed_mounts` in its `config.yml`. It also
refuses a source when any directory above it is writable by group or others, or is owned by the user servers
run as. If Wings itself runs in Docker, the source must exist at the same path inside the Wings container.

## Data

| Path | What |
|---|---|
| `data/` | the SQLite database, the login key, the world editor's content working copy, the patch server's cache (back it up) |
| `lmoxide.toml` | the config |
| `patchers/` | GUI patcher builds for their self-update |
| `clients/` | empty unless you upload the clients |

The first start takes about a minute while it makes the content working copy. Once the server is ready, the
patch server hashes the client files in the background, which takes about two minutes for the Windows client.
