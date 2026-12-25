# Installing with a package manager

[中文](./packaging.md)

On Linux, install the gateway from Pangolin's signed `apt` or `dnf`
repository. Add the repository for your distribution first, then use your
package manager to install and upgrade Pangolin.

```bash
sudo apt install pangolin-ngx     # Debian / Ubuntu
sudo dnf install pangolin-ngx     # RHEL / Rocky / Alma
```

On Linux and macOS, you can also use the [one-line installer](./getting-started.en-US.md#one-line-installation)
(`curl … | sudo sh`) or [install a release archive manually](./getting-started.en-US.md#install-by-hand).
With either option, you manage upgrades yourself.

The [container images](./getting-started.en-US.md#install-with-a-container-image)
use the packaged binaries and configuration: `ghcr.io/kynocdn/pangolin-ngx`
for the gateway and `ghcr.io/kynocdn/pangolin-tun` for the tunnel client. For
example, `docker pull ghcr.io/kynocdn/pangolin-ngx:v0.3.0`.

## Before you install

### Supported distributions

The build derives the package's minimum glibc version from the highest
`GLIBC_x.y` symbol version the binary requires. The current minimum is
**2.34**.

| Distribution | glibc | Supported |
| --- | --- | --- |
| Debian 12 / 13 | 2.36 / 2.41 | yes |
| Ubuntu 22.04 / 24.04 | 2.35 / 2.39 | yes |
| Rocky 9 / Alma 9 / RHEL 9 | 2.34 | yes |
| Debian 11 | 2.31 | no |
| RHEL 8 / CentOS 7 | 2.28 / 2.17 | no |

If the system's glibc is too old, `apt` or `dnf` reports an unsatisfied
dependency.

### Architectures

`amd64` and `arm64` are both built. The rpm repository carries one set of metadata for both; `dnf` picks the package that matches the machine.

## Debian / Ubuntu

### 1. Install the public key

Install the project's public key so `apt` can verify the repository metadata.
Compare it with the [published fingerprint](#the-public-keys-fingerprint).

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
```

### 2. Add the source

```bash
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
```

### 3. Install

```bash
sudo apt update
sudo apt install pangolin-ngx
```

The package enables the gateway to start at boot but does not start it
immediately. Edit `/etc/pangolin/ngx.yml` before starting it: set a new admin
password, restrict the admin listener, and set a contact address for ACME.
See the [production checklist](./getting-started.en-US.md#before-you-go-to-production).

```bash
sudo systemctl start pangolin-ngx
```

Install the tunnel client separately on the host that can reach the private
backend:

```bash
sudo apt install pangolin-tun
```

The package leaves `pangolin-tun` disabled. Register a tunnel node in the
gateway's admin UI and put the matching `(name, token)` credentials in
`/etc/pangolin/tun.yml` before starting the service.

## RHEL / Rocky / Alma

### 1. Add the repository

```bash
sudo tee /etc/yum.repos.d/pangolin.repo > /dev/null <<'EOF'
[pangolin]
name=Pangolin
baseurl=https://kynocdn.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://kynocdn.github.io/pangolin/pangolin-archive-keyring.asc
EOF
```

`gpgcheck=1` verifies package signatures. `repo_gpgcheck=1` verifies
repository metadata.

### 2. Install

```bash
sudo dnf install pangolin-ngx
```

Edit `/etc/pangolin/ngx.yml` before starting the gateway. See the
[production checklist](./getting-started.en-US.md#before-you-go-to-production).

```bash
sudo systemctl start pangolin-ngx
```

## The public key's fingerprint

To check the downloaded repository key, compare its fingerprint with the
value below:

```bash
gpg --show-keys --with-fingerprint /etc/apt/keyrings/pangolin-archive-keyring.gpg
```

```
pub   rsa4096 2026-12-15 [SC]
      8F20 3336 C201 90AA B01D  4C36 2181 D83D 6610 8B18
uid                      Pangolin Archive Key <noreply@github.com>
```

**Fingerprint: `8F203336C20190AAB01D4C362181D83D66108B18`**

The archive key signs `apt` and RPM repository metadata and the RPM packages
in the repository. It does not sign the release archives and is separate from
personal keys. See the [release procedure](./release.md#packages-and-the-repository)
for key rotation.

## What is in the packages

> The maintainer address in the package metadata is still the placeholder `Pangolin maintainers <noreply@github.com>` — replace it with a real contact address before the first release.

| Package | What it installs |
| --- | --- |
| `pangolin-ngx` | The gateway: `/usr/bin/pangolin-ngx`, the systemd unit, `/etc/pangolin/ngx.yml` |
| `pangolin-tun` | The tunnel client: `/usr/bin/pangolin-tun`, the systemd unit, `/etc/pangolin/tun.yml` |

The gateway's runtime directories:

| Path | Mode / owner | What lands there |
| --- | --- | --- |
| `/var/lib/pangolin/` | 0750 pangolin:pangolin | `pangolin.db` (SQLite), `certs/` (the ACME certificates) |
| `/var/log/pangolin/bots/` | 0750 pangolin:pangolin | the bot log JSONL |
| `/var/log/pangolin/referers/` | 0750 pangolin:pangolin | the referral log JSONL |
| `/var/log/pangolin/access/` | 0750 pangolin:pangolin | the access log JSONL |
| `/var/cache/pangolin/bots/` | 0750 pangolin:pangolin | the knownbots address-list cache |
| `/var/cache/pangolin/cache/` | 0750 pangolin:pangolin | the edge cache's disk tier (the static-asset cache — see [design/cache.md](design/cache.md)) |
| `/etc/tmpfiles.d/pangolin.conf` | 0644 root:root | creates the three log directories; the retention is the gateway's own (`system_config` row, issue #406) |

The tunnel client stores its trust-on-first-use pin and QUIC failure record
under `/var/lib/pangolin-tun/`. It writes logs to stderr, which systemd
captures in the journal. It does not write separate log files.

The packages do not ship runtime state. The running service creates the
database, certificates, and logs in the directories the package provides.

Install only `pangolin-tun` on a private backend host that needs a tunnel.
The client uses an outbound connection and does not bind ports 80 or 443.
On the gateway, HTTP uses TCP 80, HTTPS uses TCP 443, and HTTP/3 for directly
served sites uses UDP 443. The tunnel listener uses UDP 9001 for QUIC and
TCP 9001 for WebSocket/TCP fallback by default. See the
[production checklist](./getting-started.en-US.md#before-you-go-to-production)
for when to expose those ports.

### The configuration files are conffiles

The packages mark `/etc/pangolin/ngx.yml` and `/etc/pangolin/tun.yml` as
configuration files (`config|noreplace` in the package definition). Keep your
local copy when the package manager offers a replacement, and review any new
template separately.

> **Upgrading from the old tunnel client configuration.** `tun.yml`
> used to be flat (`server:` / `token:` / `name:`) and is now a
> `gateways:` list, one entry per gateway. The current binary can't read a
> retained flat file (`missing field gateways`). On upgrade, the postinstall
> script detects this format, stops the tunnel client, and prints the keys
> to move. Start it again with
> `systemctl start pangolin-tun` once the file is migrated; the
> migration is described in
> [`configuration.md`](./configuration.md#migrating-from-the-flat-format).

### Versions

The package version comes from the release tag: the leading `v` is dropped and the Debian revision is `1`.

| Tag | deb | rpm |
| --- | --- | --- |
| `v0.3.0` | `0.3.0-1` | `0.3.0-1` (Version 0.3.0 / Release 1) |
| `v1.2.3-rc1` | `1.2.3~rc1-1` | `1.2.3~rc1-1` |

A prerelease uses `~` so it sorts before the corresponding final release:
`1.2.3~rc1-1 < 1.2.3-1`.

The binary's `--version` reports the compiled workspace version, in the
form `v0.3.0`. It does not include the package revision.

## Upgrading

> **The source address changed.** The repository moved from `cnlangzi` to `kynocdn`
> in December 2026, and the old source address
> `https://cnlangzi.github.io/pangolin` no longer serves the package repository.
> Before you upgrade, change the source address to
> `https://kynocdn.github.io/pangolin`:
>
> - Debian / Ubuntu: edit `/etc/apt/sources.list.d/pangolin.list`
> - RHEL / Rocky / Alma: edit `/etc/yum.repos.d/pangolin.repo`
>
> Leave it alone and `apt update` fails with a 404, and `dnf upgrade` finds no
> package.

```bash
sudo apt update && sudo apt upgrade        # Debian / Ubuntu
sudo dnf upgrade                           # RHEL / Rocky / Alma
```

An upgrade replaces the binary and the systemd unit. It normally restarts
running services with `systemctl try-restart` and does not start stopped
services. A running tunnel client with the old flat configuration is
stopped for migration. To restart the gateway yourself:

```bash
sudo systemctl restart pangolin-ngx
```

An upgrade leaves the enable state alone: a unit you disabled with `systemctl disable` stays disabled.

## Uninstalling

```bash
sudo apt remove pangolin-ngx               # Debian / Ubuntu
sudo dnf remove pangolin-ngx               # RHEL / Rocky / Alma
```

The uninstall stops the service and takes the unit out of the boot sequence, but it does **not** delete the runtime data — the database and the certificates under `/var/lib/pangolin/` are still there. Remove them by hand once you are sure:

```bash
sudo rm -rf /var/lib/pangolin
```

On Debian and Ubuntu, `apt remove` keeps `/etc/pangolin/ngx.yml`. To remove
that configuration too, use `purge`:

```bash
sudo apt purge pangolin-ngx      # Debian / Ubuntu
```

## Migrating from `/usr/local/pangolin`

If you installed an archive or used the [one-line installer](./getting-started.en-US.md#one-line-installation),
your data may be in `/usr/local/pangolin/`. The packages use `/usr/bin`,
`/etc/pangolin`, and `/var/lib` instead.

The postinstall script warns when it finds an older installation. It does not
migrate or delete data, and it does not stop the installation.

By hand:

```bash
# 1. Stop the old service
sudo systemctl stop pangolin-ngx        # the old script installs the same unit name

# 2. Install the package
sudo apt install pangolin-ngx

# 3. Move the database (the gateway's database is relative to the
#    working directory and its file name is fixed)
sudo cp -a /usr/local/pangolin/pangolin.db /var/lib/pangolin/pangolin.db
sudo chown pangolin:pangolin /var/lib/pangolin/pangolin.db

# 4. Move the certificates (if you use self-signed certificate blobs)
sudo cp -a /usr/local/pangolin/certs/. /var/lib/pangolin/certs/
sudo chown -R pangolin:pangolin /var/lib/pangolin/certs

# 5. Fix the configuration: the paths are different now
#    /usr/local/pangolin/ngx.yml  →  /etc/pangolin/ngx.yml
#    and cert_dir, log.bot.dir and log.referer.dir inside it have to
#    become /var/lib/… and /var/log/…
sudo vi /etc/pangolin/ngx.yml

# 6. Start the new one
sudo systemctl start pangolin-ngx
```

Step 5 cannot be skipped: the old configuration's paths are relative to the working directory, the new one's are absolute, and the two mean different things.

Once the new gateway is serving, the old directory can go:

```bash
sudo rm -rf /usr/local/pangolin
```

## Troubleshooting

### `NO_PUBKEY` / `The following signatures couldn't be verified`

The public key is missing or wrong.

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
sudo apt update
```

If the fingerprint does not match, verify whether the project rotated its
key before trusting the downloaded key. See [the fingerprint](#the-public-keys-fingerprint).

### `apt update` says `Release file expired`

The Pangolin repository does not publish `Valid-Until`. Check which source
the error names, then retry `sudo apt update` after correcting the source if
needed. See [Upgrading](#upgrading) for the current Pangolin source URL.

### `apt install` says `libc6 (>= 2.34) ... but your version of libc6 is older`

The machine's glibc is below the measured floor. See the [supported distributions](#supported-distributions) table.

### `dnf install` says `package ... requires glibc >= 2.34`

The system's glibc is below the package minimum. See
[supported distributions](#supported-distributions).

### The service does not come up after the installation

```bash
sudo systemctl status pangolin-ngx
sudo journalctl -u pangolin-ngx -n 50
```

If the journal reports an address already in use, another service may be
listening on 80 or 443. `sudo ss -tlnp | grep ':80'` shows which process is
listening on port 80.

Before serving traffic, also change the default `admin.password`, restrict
`admin.addr` from `0.0.0.0:9081`, and set `acme.email` to an address that can
receive mail in `/etc/pangolin/ngx.yml`. These are production configuration
steps, not explanations for a port conflict.

### The tunnel node restarts in a loop

```bash
sudo journalctl -u pangolin-tun -n 50
```

If the gateway rejects the handshake, check that its admin UI has a tunnel
node with the same `(name, token)` as the client configuration. After
correcting the credentials, run `systemctl start pangolin-tun`.

### `sudo apt install pangolin-ngx` says `trying to overwrite ... which is also in package`

The message identifies another package that owns the file. Check the
reported package and path before retrying. An unmanaged install in
`/usr/local/pangolin` does not itself cause a package ownership conflict; use
the [migration steps](#migrating-from-usrlocalpangolin) if you also have that
installation.

### Checking which version is installed

```bash
dpkg -l pangolin-ngx        # Debian / Ubuntu
rpm -q pangolin-ngx         # RHEL / Rocky / Alma
/usr/bin/pangolin-ngx --version
```

The first two are the package version; the third is what the binary reports itself.
