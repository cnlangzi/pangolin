#!/bin/sh
# postinstall — prepare the directories, register the unit, tell the
# operator what is left to do.
#
# The script never starts anything.  A package is routinely installed
# by an unattended provisioning run, and a gateway that grabs 80/443
# the moment it is installed is a liability, not a feature.  It also
# never enables the tunnel node: a tun whose `(name, token)` row does
# not exist in the gateway's admin UI yet is rejected at the handshake
# and the unit would restart-loop.
#
# The script is package-agnostic on purpose — the same four scripts
# serve `pangolin-ngx` and `pangolin-tun`.  It tells the two apart by
# the unit files the package just laid down:
#
#   * `/usr/lib/systemd/system/pangolin-ngx.service` present → the
#     gateway's directories are prepared and the gateway is enabled;
#   * `/usr/lib/systemd/system/pangolin-tun.service` present → the
#     tunnel node's directory is prepared and nothing is enabled.
#
# Installing both packages therefore works: each script prepares its
# own directories and the gateway ends up enabled exactly once.
#
# `PANGOLIN_ROOT` prefixes every path the script touches.  It is empty
# in production — dpkg and rpm run the scriptlets against the real
# filesystem — and it exists so the regression test can drive the
# script against a throwaway directory without root.
#
# POSIX `sh`: dpkg runs maintainer scripts with `/bin/sh`, and so does
# rpm's scriptlet interpreter.

root="${PANGOLIN_ROOT:-}"

PANGOLIN_USER=pangolin
PANGOLIN_GROUP=pangolin

NGX_UNIT=pangolin-ngx.service
TUN_UNIT=pangolin-tun.service

# Is this an upgrade rather than a first install?
#
# dpkg calls `postinst configure` on a first install and
# `postinst configure <old-version>` on an upgrade; rpm's `%post`
# gets `$1=1` for an install and `$1=2` for an upgrade.  The two
# conventions are handled side by side, because the same four
# scripts serve both formats.
is_upgrade() {
    if [ "${1:-}" = "2" ]; then
        return 0
    fi
    [ -n "${2:-}" ]
}

say() {
    echo "pangolin: $*"
}

warn() {
    echo "pangolin: WARNING: $*" >&2
}

# The path of an installed unit file, or nothing.
unit_path() {
    for dir in "$root/usr/lib/systemd/system" "$root/lib/systemd/system" "$root/etc/systemd/system"; do
        if [ -f "$dir/$1" ]; then
            echo "$dir/$1"
            return 0
        fi
    done
    return 1
}

# Create a state directory owned by the service user.
#
# The package ships the directory as well, but the ownership is set
# here too: a directory that dpkg created while the `pangolin` group
# did not exist yet, or one the operator replaced, ends up with the
# wrong owner otherwise — and the service would then fail to write
# its database.
ensure_dir() {
    dir="$1"
    if [ ! -d "$dir" ]; then
        mkdir -p "$dir" 2>/dev/null || {
            warn "could not create $dir"
            return 1
        }
    fi
    chown "$PANGOLIN_USER:$PANGOLIN_GROUP" "$dir" 2>/dev/null || \
        warn "could not hand $dir over to $PANGOLIN_USER:$PANGOLIN_GROUP"
    chmod 0750 "$dir" 2>/dev/null || true
    return 0
}

# Enable a unit for the next boot.
#
# `deb-systemd-helper` is the Debian-native way: it manipulates the
# symlink itself and works without a running systemd, which is what
# makes it usable from inside a container.  `systemctl enable` is the
# fallback for the RPM family.  The hand-made symlink is the last
# resort for a host that has neither — it is exactly what
# `systemctl enable` creates for a `WantedBy=multi-user.target` unit.
enable_unit() {
    unit="$1"
    src="$(unit_path "$unit")" || {
        warn "cannot enable $unit — the unit file is not installed"
        return 1
    }
    link="$root/etc/systemd/system/multi-user.target.wants/$unit"

    if [ -x "$root/usr/bin/deb-systemd-helper" ]; then
        "$root/usr/bin/deb-systemd-helper" unmask "$unit" >/dev/null 2>&1 || true
        "$root/usr/bin/deb-systemd-helper" enable "$unit" >/dev/null 2>&1 || true
    fi

    if [ ! -e "$link" ] && command -v systemctl >/dev/null 2>&1; then
        systemctl enable "$unit" >/dev/null 2>&1 || true
    fi

    if [ ! -e "$link" ]; then
        mkdir -p "$(dirname "$link")" 2>/dev/null || true
        ln -sf "$src" "$link" 2>/dev/null || true
    fi

    if [ -e "$link" ]; then
        say "enabled $unit (it will not be started automatically)"
        return 0
    fi

    warn "could not enable $unit — enable it by hand with 'systemctl enable $unit'"
    return 1
}

# ── the state directories ───────────────────────────────────────────────────

if unit_path "$NGX_UNIT" >/dev/null 2>&1; then
    ensure_dir "$root/var/lib/pangolin"
    ensure_dir "$root/var/log/pangolin/bots"
    ensure_dir "$root/var/log/pangolin/referers"
    ensure_dir "$root/var/log/pangolin/access"
    ensure_dir "$root/var/cache/pangolin/bots"
    ensure_dir "$root/var/cache/pangolin/cache"
fi

if unit_path "$TUN_UNIT" >/dev/null 2>&1; then
    ensure_dir "$root/var/lib/pangolin-tun"
fi

# Is the tunnel node's configuration still in the flat format?
#
# The `gateways:` list replaced the flat `server:` / `token:` /
# `name:` keys.  The configuration file is a conffile
# (`config|noreplace`), so an upgraded host keeps the old one — and
# the new binary refuses it with "missing field gateways".  Detect
# that here: the unit would otherwise restart-loop with an error
# nobody reads.
#
# The check reads the file with the shell's own `read` rather than
# `grep`: the lifecycle scripts run with a minimal PATH, and the
# answer has to be the same everywhere.
tun_config_is_flat() {
    file="$root/etc/pangolin/tun.yml"
    [ -f "$file" ] || return 1
    while IFS= read -r line; do
        case "$line" in
            gateways:*) return 1 ;;
        esac
    done < "$file"
    return 0
}

# ── systemd ─────────────────────────────────────────────────────────────────

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || \
        warn "systemctl daemon-reload failed — systemd may not know the new unit"
else
    warn "systemctl was not found — the unit is installed but not registered"
fi

# On an upgrade the binary has been replaced, but the running process
# still holds the old executable: `Restart=on-failure` never fires,
# so the new binary would not take effect until the operator
# restarted the service by hand.  `try-restart` restarts the unit
# only when it is *running* — it never starts anything, so the "the
# package never starts the service" contract holds.
if is_upgrade "$@"; then
    if command -v systemctl >/dev/null 2>&1; then
        for unit in "$NGX_UNIT" "$TUN_UNIT"; do
            unit_path "$unit" >/dev/null 2>&1 || continue
            if [ "$unit" = "$TUN_UNIT" ] && tun_config_is_flat; then
                # The new binary cannot read the old configuration.
                # Restarting the unit would only start a restart
                # loop, so it is stopped instead — the operator
                # migrates the file and starts it again.
                systemctl stop "$TUN_UNIT" >/dev/null 2>&1 || true
                continue
            fi
            systemctl try-restart "$unit" >/dev/null 2>&1 || true
        done
    fi
fi

# Only the gateway is enabled.  The tunnel node stays disabled: it
# needs a `(name, token)` row in the gateway's admin UI before it can
# connect, and starting it without one is a restart loop.
#
# An upgrade does not re-enable: an operator who deliberately ran
# `systemctl disable` must not find the unit enabled again after the
# next package upgrade.
if unit_path "$NGX_UNIT" >/dev/null 2>&1; then
    if is_upgrade "$@"; then
        say "upgrade: leaving $NGX_UNIT's enable state alone"
    else
        enable_unit "$NGX_UNIT"
    fi
fi

# ── an older installation on the same host ─────────────────────────────────

for legacy in "$root/usr/local/pangolin/pangolin-ngx" "$root/usr/local/pangolin/pangolin-tun"; do
    if [ -e "$legacy" ]; then
        warn "an older Pangolin installation was found at /usr/local/pangolin"
        warn "the package installs into /usr/bin, /etc/pangolin and /var/lib —"
        warn "the two layouts do not share any path, and nothing was migrated."
        warn "stop the old service before starting the packaged one:"
        warn "  systemctl stop pangolin-ngx   (or 'pangolin-tun')"
        warn "move the old data over by hand — see docs/packaging.md"
    fi
done

# ── what is left to do ──────────────────────────────────────────────────────

if unit_path "$NGX_UNIT" >/dev/null 2>&1; then
    say "edit /etc/pangolin/ngx.yml before the first start:"
    say "  - admin.password is still the public default 'admin'"
    say "  - acme.email is empty — put a real mailbox in"
    say "  - admin.addr is 0.0.0.0:9081 — narrow it down"
    say "then start the gateway:"
    say "  systemctl start pangolin-ngx"
fi

if unit_path "$TUN_UNIT" >/dev/null 2>&1; then
    if tun_config_is_flat; then
        warn "the tunnel node's configuration is still in the old flat format"
        warn "  /etc/pangolin/tun.yml carries server:/token:/name: at the top"
        warn "  level.  The new binary reads a 'gateways:' list instead and"
        warn "  refuses the old file ('missing field gateways'), so the tunnel"
        warn "  node was NOT started.  Move the three keys under the list:"
        warn "    gateways:"
        warn "      - server: <the gateway's tunnel.addr>"
        warn "        token: <the token>"
        warn "        name: <the node's name>"
        warn "  then start the tunnel node:"
        warn "  systemctl start pangolin-tun"
    else
        say "edit /etc/pangolin/tun.yml before the first start:"
        say "  - the token of the gateway entry is empty — it must match a"
        say "    (name, token) row in the gateway's admin UI, or the"
        say "    handshake is rejected"
        say "  - the server of the gateway entry must point at the gateway's"
        say "    tunnel.addr"
        say "  - every further gateway entry needs its own pin_path and"
        say "    quic_failure_path under /var/lib/pangolin-tun/ — the"
        say "    derived ones land in /etc/pangolin/, which the service"
        say "    user cannot write to"
        say "then start the tunnel node:"
        say "  systemctl start pangolin-tun"
    fi
fi

exit 0
