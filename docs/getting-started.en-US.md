# Install and deploy Pangolin

[中文](./getting-started.md)

Install the self-hosted reverse proxy, connect a backend, and set up automatic
HTTPS for your domains. Start with a Linux package or a container image, or
use a release archive or build from source. Before exposing the gateway to
traffic, follow the [production checklist](#before-you-go-to-production).

## Quick start

### Install with a package manager

For Linux, use the project's signed package repository. Once you add the
repository, `apt` or `dnf` can install Pangolin and manage updates:

```bash
sudo apt install pangolin-ngx     # Debian / Ubuntu
sudo dnf install pangolin-ngx     # RHEL / Rocky / Alma
```

Add the repository before running the install command:

```bash
# Debian / Ubuntu
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
```

```ini
# RHEL / Rocky / Alma — /etc/yum.repos.d/pangolin.repo
[pangolin]
name=Pangolin
baseurl=https://kynocdn.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://kynocdn.github.io/pangolin/pangolin-archive-keyring.asc
```

Installing the package enables the gateway to start at boot but does not
start it immediately. Edit `/etc/pangolin/ngx.yml` before starting it:

```bash
sudo systemctl start pangolin-ngx
```

The tunnel client is a separate package (`sudo apt install pangolin-tun`).
The package leaves the service disabled. Register a tunnel node with matching
`(name, token)` credentials in the gateway's admin UI before connecting it.

The full procedure — the key's fingerprint, the supported distributions, upgrading, uninstalling, migrating from `/usr/local/pangolin` and the troubleshooting notes — is in [packaging.en-US.md](./packaging.en-US.md).

### Install with a container image

The official container image is available for `linux/amd64` and `linux/arm64`:

```bash
docker pull ghcr.io/kynocdn/pangolin-ngx:v0.3.0
```

> **The images moved to a new namespace.** The images are published under
> `ghcr.io/kynocdn/` now. The previous namespace `ghcr.io/cnlangzi/` is frozen at
> `v0.0.7`: the old command `docker pull ghcr.io/cnlangzi/pangolin-ngx:latest`
> still succeeds, but it silently yields a stale image. Use
> `ghcr.io/kynocdn/pangolin-ngx` instead.

The image contains the same binary and configuration as the Debian package.
The gateway reads `/etc/pangolin/ngx.yml` and listens on ports `80` and `443`.
Run the gateway:

```bash
docker run -d --name pangolin-ngx \
  -p 80:80 -p 443:443 -p 9081:9081 \
  -p 9001:9001/udp -p 9001:9001 \
  -v pangolin-data:/var/lib/pangolin \
  -v pangolin-logs:/var/log/pangolin \
  -v pangolin-cache:/var/cache/pangolin \
  ghcr.io/kynocdn/pangolin-ngx:v0.3.0
```

The named volumes persist the database and certificates, logs, and caches
when you remove or replace the container.

The tunnel client has its own image:

```bash
docker run -d --name pangolin-tun \
  -v pangolin-tun-data:/var/lib/pangolin-tun \
  ghcr.io/kynocdn/pangolin-tun:v0.3.0
```

The tunnel client does not need an inbound port. It opens an outbound
connection to the gateway, whose `tunnel.addr` listens on `0.0.0.0:9001` by
default. The gateway opens request streams back over that connection. Set
the client's `server` to a gateway address the container can reach.

Both images run as **root** inside the container. The packaged gateway
configuration uses the privileged ports 80 and 443.

⚠ **Before you go to production** (the full checklist is in [Before you
go to production](#before-you-go-to-production)):

- [ ] **Change `admin.password`.** The configuration in the image says
  `admin`, which is a public value, and the gateway does **not** warn
  about it.
- [ ] **Narrow `admin.addr`.** It is `0.0.0.0:9081`, which exposes the
  admin UI to the whole network.
- [ ] **Set `acme.email` to an address that can receive mail.** It is empty in
  the image.
- [ ] **Mount your configuration.** Mount the edited `ngx.yml` at
  `/etc/pangolin/ngx.yml` so the container reads your settings at startup.
- [ ] **If you use the tunnel, register the tunnel node first.** Create the
  `(name, token)` entry in the gateway's admin UI and use the matching
  credentials in the `tun.yml` you mount at `/etc/pangolin/tun.yml`.

The image contract and the publishing procedure are in
[release.md](./release.md).

### Build from source

Requires Rust 1.96.

```bash
git clone https://github.com/kynocdn/pangolin.git
cd pangolin
make build
```

`make build` produces two binaries:

```
./bin/pangolin-ngx
./bin/pangolin-tun
```

The first is the gateway; the second is the tunnel client. The build also
generates the admin UI stylesheet (`make build-css` downloads the Tailwind
CLI on its first run).

Run it with the repository's development configuration:

```bash
make start-ngx
```

The gateway reads `./ngx.yml` from the current directory, listens on `8000` /
`8443`, and serves the admin UI at `http://127.0.0.1:9081/` (default user and
password are both `admin`). **Read [Before you go to
production](#before-you-go-to-production) before putting this in front of
real traffic.**

### One-line installation

The one-line installer supports Linux (x86_64 and arm64) and macOS (Apple
silicon and Intel). Install one component per invocation: the gateway on the
public-facing host or the tunnel client on a host that can reach your private
backend.

```bash
# gateway
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# tunnel node
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

The script works in this order:

1. Detects the platform (`uname -s` / `uname -m`) and component (`ngx` / `tun`), and selects the matching release archive.
2. Resolves the version: the **latest stable release** by default (following the `releases/latest` redirect), or a specific version pinned with `PANGOLIN_VERSION=v0.3.0`.
3. Downloads the archive, `SHA256SUMS.txt` and the selected component's systemd unit, and verifies every SHA-256 digest.
4. Writes files only after verification succeeds: unpacks into `/usr/local/pangolin` and installs only the selected component's binary (`0755`) and configuration (`0600`); the gateway install also creates `certs/`, `logs/bots/`, `logs/referers/` and `logs/access/`.
5. For the gateway, rewrites five production settings in `ngx.yml` (ports, admin password, ACME email and log level); `tun.yml` is left untouched.
6. On Linux, creates the `pangolin` system user and installs the selected systemd unit. It enables and starts the gateway. The tunnel client stays stopped until you register the tunnel node, configure `tun.yml`, and run `systemctl enable --now pangolin-tun`.

If a digest does not match, the script exits **before writing anything**, leaving no files in the install directory. Re-running is safe: existing `ngx.yml` / `tun.yml` files are preserved, existing binaries and systemd units are renamed to `.bak` before replacement, and a running gateway is restarted with the new binary.

On Linux, the installer starts `pangolin-ngx` from `/usr/local/pangolin` as
a systemd service on ports `80` and `443`. The local admin UI is at
`http://<host>:9081/` (default user `admin`, default password `pangolin`).
Change those public defaults as described in the production checklist.

Arguments and environment variables:

| Argument / variable | Default | Description |
| --- | --- | --- |
| first argument / `PANGOLIN_COMPONENT` | required | Component to install: `ngx` (gateway) or `tun` (tunnel client). The recommended form is `... \| sudo sh -s -- ngx`; `PANGOLIN_COMPONENT=tun` also works |
| `PANGOLIN_VERSION` | empty (latest stable release) | Pins the version; `0.3.0` and `v0.3.0` both work. Only releases that **include the packaged configuration (`ngx.yml` / `tun.yml`) and systemd units** are supported; install older releases by hand |
| `PANGOLIN_INSTALL_DIR` | `/usr/local/pangolin` | Where the component is installed (must be an absolute path) |
| `PANGOLIN_BASE_URL` | `https://github.com/kynocdn/pangolin/releases/download` | Base URL for downloads |
| `PANGOLIN_LATEST_URL` | `https://github.com/kynocdn/pangolin/releases/latest` | URL used to resolve the latest version |
| `PANGOLIN_NO_SERVICE` | unset | Set to `1` to skip the system user, unit installation and all `systemctl` calls |
| `PANGOLIN_SYSTEMD_DIR` | `/etc/systemd/system` | Where the systemd unit is installed |

macOS has no systemd: the script only writes the files (rewriting the gateway configuration when installing `ngx`) and then prints the start command for the selected component. Ports `80` / `443` are privileged — run the gateway as root, or change `addr.http` / `addr.https` back to `8000` / `8443`.

### Install by hand

Every release publishes one archive per platform plus a checksum file on
GitHub Releases. Linux (`linux_amd64` / `linux_arm64`) and macOS
(`macos_arm64` / `macos_x64`) ship as `.tar.gz` containing four files:

| File | What it is |
| --- | --- |
| `pangolin-ngx` | The gateway binary |
| `pangolin-tun` | The tunnel client binary |
| `ngx.yml` | Gateway configuration template (holds the admin password, mode 0600) |
| `tun.yml` | Tunnel client configuration template (holds the bearer token, mode 0600) |

Windows (`windows_amd64` / `windows_arm64`) ships as a `.zip` holding only
`pangolin-tun.exe` and `tun.yml` — the gateway depends on Unix-only APIs,
so there is no Windows build of it.

Download, verify and unpack (`v0.3.0` below is an example — substitute the
version you want to install):

```bash
VERSION=v0.3.0
curl -LO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -LO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"

sha256sum -c SHA256SUMS.txt

sudo mkdir -p /usr/local/pangolin
sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

(The `v0.0.2` archive and the ones before it hold only the two binaries, not
the two configuration files.)

After unpacking, `/usr/local/pangolin` holds exactly the four files above.
Run it:

```bash
cd /usr/local/pangolin
./pangolin-ngx
```

The `ngx.yml` / `tun.yml` in the archive are **development defaults**, not a
production configuration — the ports, the admin password, the paths and the
token all have to change. The full list is in
[Before you go to production](#before-you-go-to-production).

> The example above is Linux amd64; on the other platforms substitute
> `linux_arm64` / `macos_arm64` / `macos_x64` for `linux_amd64` in the file
> name. The Windows `.zip` unpacks with Explorer or
> `tar -xf pangolin_${VERSION}_windows_amd64.zip`. The full artifact list
> and the platform policy are in [the release procedure](release.md).

## Connect your first site

1. In the local admin UI, add a site and set its backend address. If the
   gateway can reach it directly, use a backend such as
   `http://127.0.0.1:8080`. If the backend is private, register a tunnel node,
   connect `pangolin-tun`, and use a backend such as
   `office:http://192.168.1.100:8080`. See the [backend format](./features.en-US.md#the-backend-field-format).
2. Add each domain to the site. Point DNS at the gateway for a direct
   deployment, or use your CDN or load balancer's DNS setup. If Pangolin
   should manage HTTPS, enable automatic certificate issuance for each domain
   and choose a challenge compatible with your DNS and routing. Wildcard
   domains cannot use HTTP-01.
3. If a CDN or load balancer is in front, select its provider in the admin UI
   so logs, bot verification, and rate limits can use the forwarded client
   IP. To restrict direct access to the origin, configure origin protection
   with a nonempty allowlist for the upstream proxy's connection addresses.
   See the [provider guide](./design/provider.md).
4. Open the site over HTTPS and check the response and access log. For a
   site behind a proxy, confirm that the log shows your client IP. Use
   **Bot logs** (`/logs/bots`) to check verified crawler requests as they arrive.

The local admin UI opens on **Overview**. The optional **Dashboard** in
Settings is for managing a fleet; you do not need it to run a single gateway.

## Before you go to production

The configuration in the release archive is there so that `make start-ngx`
runs on a development machine without privileges. **It cannot be used
unchanged in production.** The one-line installer does part of the work;
the rest is yours, item by item — each with its reason:

### What the one-line installer already did

(If you installed the archive by hand, these are yours to change.)

- [x] **`addr.http` / `addr.https` → `0.0.0.0:80` / `0.0.0.0:443`.** The
  archive ships `8000` / `8443` (development defaults). Ports 80 and 443 are
  privileged and need root or `CAP_NET_BIND_SERVICE` — the packaged systemd
  unit grants the latter, so an unprivileged user can still bind them.
- [x] **`admin.password` → `pangolin`.** The archive ships `admin`. **But
  `pangolin` is a published value — still change it, see below.**
- [x] **`acme.email` → `pangolin@<host>.local`.** The archive ships an empty
  string. **But that is a placeholder, not a mailbox — still change it, see
  below.**
- [x] **`log.level` → `info`.** The archive ships `debug`. A noisy deployment
  can go down to `warn`.
- [x] **Installed modes**: the binaries `0755`, `ngx.yml` / `tun.yml` `0600`
  (they carry the admin password and the bearer token).
- [x] **Runtime directories**: `certs/`, `logs/bots/`, `logs/referers/`, `logs/access/`.
- [x] **The `pangolin` system user, the systemd units and a running gateway**
  (Linux; on macOS there is no systemd, so the script prints the start
  command instead).

### What is still left to do

- [ ] **`admin.password` — change it.** The script writes `pangolin`, which is
  a published value. The gateway emits **no** warning about the default, and
  nothing in the log will tell you.
- [ ] **`admin.addr` — narrow it.** The archive ships `0.0.0.0:9081`, which
  exposes the admin UI to the whole network. Use `127.0.0.1:9081` (and reach it
  over an SSH port-forward) or an address that is only reachable from your
  internal network.
- [ ] **`acme.email` — fill in a real address.** The script writes
  `pangolin@<host>.local` — a placeholder, not an address that receives mail.
- [ ] **`acme.cert_dir`, `log.file`, `log.bot.dir`, `log.referer.dir`,
  `log.access_log_dir` — make them absolute paths.** The archive ships relative
  paths (`./certs`, `./logs/bots`, `./logs/referers`, `./logs/access`) that
  follow the **working directory**. The
  systemd unit's working directory is `/usr/local/pangolin`, so your logs land
  somewhere you did not expect. `log.file` defaults to an empty string (stderr
  only, nothing on disk); give it an absolute path such as
  `/var/log/pangolin/pangolin.log` if you want a file.
- [ ] **If you use the tunnel, make `tunnel.addr` reachable from the client.**
  QUIC uses UDP 9001 by default, while the WebSocket/TCP fallback uses TCP
  9001. If only TCP is reachable and the client uses `transport: auto`,
  it falls back to the unencrypted transport.
- [ ] **Allow UDP 443 if Pangolin serves HTTP/3 directly.** The HTTP/3
  endpoint uses the same port number as HTTPS, but over UDP. If UDP is
  blocked, clients fall back to HTTP/2 or HTTP/1.1. If the gateway should
  not listen for HTTP/3, set `tls.enable_h3` to `false`. A reload cannot
  take over if HTTP/3 is enabled and the UDP socket cannot bind.
- [ ] **Set `tls.alt_svc_port` to advertise HTTP/3 for directly served sites.**
  Pangolin does not send `Alt-Svc` by default because it does not know which
  UDP port clients can reach. If the HTTP/3 endpoint is bound and clients can
  reach UDP 443, setting the key to `443` produces
  `Alt-Svc: h3=":443"; ma=300` on eligible responses.
- [ ] **`tun.yml`'s `server`, `token` and `name` — change all three.** They
  live in the entry of the `gateways` list; the archive ships
  `127.0.0.1:9001`, `dev` and `local`. `server` must point at the gateway's
  `tunnel.addr`; `token` must be a real token; `name` is this tunnel node's
  name. To reach more than one gateway, add another entry to the list — each
  gateway gets its own session.
- [ ] **Create the matching `(name, token)` row in the admin UI.** The gateway
  does **not** auto-register tunnel nodes — a handshake that finds no matching
  row is refused. Create the entry before starting the tunnel client with
  `systemctl enable --now pangolin-tun`.

Additionally: `ngx.yml` and `tun.yml` hold secrets, so keep their mode at
`0600` — the one-line installer and the archive both do.

## Operations

### Where the configuration files live

| Program | Default path | How to override |
| --- | --- | --- |
| `pangolin-ngx` | `./ngx.yml` in the current working directory | `--config <path>` (short form `-c`) |
| `pangolin-tun` | `./tun.yml` in the current working directory | `--config <path>` (short form `-c`) |

Pangolin reads the specified file without searching other directories.
The one-line installer's systemd unit uses
`WorkingDirectory=/usr/local/pangolin` and
`ExecStart=/usr/local/pangolin/pangolin-ngx --config /usr/local/pangolin/ngx.yml`.
The Linux packages use a [different layout](./packaging.en-US.md#what-is-in-the-packages).

### Environment-variable overrides

Both configuration files are loaded with `figment`, so environment variables
override the YAML **field by field**:

- prefix: `NGX_` for `ngx.yml`, `TUN_` for `tun.yml`;
- the nested-key separator is a **double underscore** `__`;
- variable names are matched to configuration keys in lower case;
- environment variables replace whole lists, not individual entries.
  `TUN_GATEWAYS` replaces the tunnel client's `gateways` list.

```bash
NGX_ADDR__HTTP=":8080" ./pangolin-ngx
NGX_ADMIN__PASSWORD=secret ./pangolin-ngx
NGX_ACME__CERT_DIR=/etc/pangolin/certs ./pangolin-ngx
TUN_GATEWAYS='[{server="gw.example.com:9001",token="abc123",name="office"}]' ./pangolin-tun
TUN_LOG__LEVEL=debug ./pangolin-tun
```

Precedence: environment variables already exported in the shell > the `.env`
file > the values in the YAML. The loader never scans the YAML text for `$VAR`
placeholders. The complete field reference is in
[`configuration.md`](./configuration.md).

### Log and JSONL output

| Key | Default | What it is |
| --- | --- | --- |
| `log.level` | `info` | `trace` / `debug` / `info` / `warn` / `error`. The archive ships `debug`. |
| `log.file` | empty | An empty string means stderr only, nothing on disk. |
| `log.bot.dir` | `./logs/bots` | The bot log directory; files are named `bot-YYYY-MM-DD.jsonl`. |
| `log.bot.cache_dir` | `./logs/bots/cache` | The root of the knownbots address-list cache. |
| `log.referer.dir` | `./logs/referers` | The referral JSONL directory; files are named `referer-YYYY-MM-DD.jsonl`. |
| `log.access_log_dir` | `./logs/access` | The access-log JSONL directory; files are named `access-YYYY-MM-DD.jsonl` and carry one line per proxied request. |

All three JSONL logs rotate daily at midnight UTC. A background task writes
the access log, so forwarding does not wait for disk writes. Traffic
statistics are in-memory only and reset on restart.

The database is SQLite, in a file fixed at **`pangolin.db` in the current
working directory** — that path has **no configuration key and no
command-line flag**, so use a different working directory to use a different
one. The field-by-field description of the fourteen tables is in
[the schema](./schema.md); the migration mechanism, the version history and
the database location are in [database migrations](./migrations.md).
