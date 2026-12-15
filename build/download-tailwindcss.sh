#!/bin/sh
#
# Download the tailwindcss CLI the admin UI's CSS is built with, and
# verify it against the official release's own checksum file.
#
# The release workflow builds `assets/app.css` on Linux and on macOS,
# and rust-embed snapshots that file into the published binary — so the
# CLI is a build input, not a convenience.  It is downloaded from the
# official tailwindcss release and checked against the `sha256sums.txt`
# that release publishes *before* it is installed: a download that does
# not verify leaves nothing behind.
#
# The CLI is installed into the tier-1 UI cache
# (`${PANGOLIN_UI_CACHE:-$HOME/.cache/pangolin-ui-tools}`) under the
# name the Makefile's `download-ui-tools` recipe looks for, and linked
# into `bin/tailwindcss`.  The Linux build then reuses the very file
# this script verified — unless a `tailwindcss` is already on the
# runner's `PATH`, which that recipe prefers over the cache.
#
# POSIX `sh` only.  macOS ships bash 3.2 and Linux bash 5.x, and a
# bashism breaks the script on one of the two platforms it exists to
# serve.
#
# Environment variables (all optional):
#
#   PANGOLIN_TAILWIND_BASE_URL  where the release is downloaded from.
#                               Default: https://github.com/tailwindlabs/tailwindcss/releases/download
#   PANGOLIN_UI_CACHE           where the CLI is cached.
#                               Default: $HOME/.cache/pangolin-ui-tools
#   PANGOLIN_TAILWIND_LINK_DIR  where the `tailwindcss` symlink goes.
#                               Default: the repository's `bin/`

set -eu

log() {
    printf '%s\n' "$*"
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

# ── configuration ───────────────────────────────────────────────────────────

# The tailwindcss release this script downloads.  The Makefile carries
# the same version for the local `download-ui-tools` recipe: the two
# have to agree, or the Linux build and the macOS build would produce
# their CSS with two different CLIs.  The regression test pins them
# together.
tailwind_version='3.4.17'

base_url_default='https://github.com/tailwindlabs/tailwindcss/releases/download'
base_url="${PANGOLIN_TAILWIND_BASE_URL:-$base_url_default}"

# A trailing slash would leak into the asset paths.
case "$base_url" in
    /) ;;
    */) base_url="${base_url%/}" ;;
esac

if [ -n "${PANGOLIN_UI_CACHE:-}" ]; then
    ui_cache="$PANGOLIN_UI_CACHE"
elif [ -n "${HOME:-}" ]; then
    ui_cache="$HOME/.cache/pangolin-ui-tools"
else
    die "neither PANGOLIN_UI_CACHE nor HOME is set — cannot work out where to cache the CLI"
fi

# The repository root, derived from the script's own location: the
# checkout can be anywhere, and the release workflow runs the script
# from the repository's root.  CDPATH is cleared so a `cd` on $PATH
# cannot print anything into the captured path.
script_dir=$(CDPATH= cd "$(dirname "$0")" && pwd)
repo_root=$(CDPATH= cd "$script_dir/.." && pwd)

link_dir="${PANGOLIN_TAILWIND_LINK_DIR:-$repo_root/bin}"

# ── the platform ────────────────────────────────────────────────────────────

# The official release publishes one CLI per platform, and the name of
# the asset carries the platform: `tailwindcss-macos-arm64`,
# `tailwindcss-linux-x64` and so on.  The same four names are in the
# Makefile's `download-ui-tools` recipe.
os_name=$(uname -s | tr '[:upper:]' '[:lower:]')
arch_name=$(uname -m)

case "$os_name" in
    darwin)
        case "$arch_name" in
            arm64) platform='macos-arm64' ;;
            *)     platform='macos-x64' ;;
        esac
        ;;
    linux)
        case "$arch_name" in
            aarch64|arm64) platform='linux-arm64' ;;
            # Every other architecture takes the x64 CLI, exactly as
            # the Makefile's recipe does.  A host that cannot run it
            # fails at the CSS build, not here.
            *)             platform='linux-x64' ;;
        esac
        ;;
    *)
        die "unsupported OS: $os_name — the tailwindcss CLI is published for macOS and Linux only"
        ;;
esac

# ── the download ────────────────────────────────────────────────────────────

mkdir -p "$ui_cache" || die "cannot create the UI cache directory $ui_cache"

# The cache path is absolute from here on: the symlink below stores it
# verbatim, and a relative target would be resolved against the link's
# own directory instead of against the cache.
ui_cache=$(CDPATH= cd "$ui_cache" && pwd) \
    || die "cannot enter the UI cache directory $ui_cache"

# The cache file's name carries the version and the platform, exactly
# like the Makefile's `tailwindcss-v$(TAILWIND_VERSION)-$platform`: the
# Linux build looks the file up under that name and skips its own
# download when it finds it.
cache_path="$ui_cache/tailwindcss-v$tailwind_version-$platform"
bin_tmp="$cache_path.tmp"
sums_tmp="$cache_path.sums.tmp"

# Nothing is installed before the download is verified, so the temporary
# files are the only thing a failed run can leave behind — and the trap
# takes them with it.
cleanup() {
    rm -f "$bin_tmp" "$sums_tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

sums_url="$base_url/v$tailwind_version/sha256sums.txt"
bin_url="$base_url/v$tailwind_version/tailwindcss-$platform"

# The checksum file first: it is a few hundred bytes, and a release
# that does not publish this platform's CLI is worth knowing about
# before the 40 MB binary is fetched.
log "Downloading $sums_url"
curl -fL --retry 3 --retry-connrefused -o "$sums_tmp" "$sums_url" \
    || die "could not download $sums_url"

log "Downloading $bin_url"
curl -fL --retry 3 --retry-connrefused -o "$bin_tmp" "$bin_url" \
    || die "could not download $bin_url"

# ── the verification ────────────────────────────────────────────────────────

# The digest tool: sha256sum (GNU coreutils) and shasum -a 256 (macOS,
# Perl).  macOS has no sha256sum, most Linux hosts have no shasum.
if [ "$os_name" = 'darwin' ] && command -v shasum >/dev/null 2>&1; then
    digest_tool='shasum'
elif command -v sha256sum >/dev/null 2>&1; then
    digest_tool='sha256sum'
elif command -v shasum >/dev/null 2>&1; then
    digest_tool='shasum'
else
    die "no SHA-256 tool found — install one of sha256sum or shasum and run the command again"
fi

digest_of() {
    case "$digest_tool" in
        shasum) shasum -a 256 "$1" | cut -d' ' -f1 ;;
        *)      sha256sum "$1" | cut -d' ' -f1 ;;
    esac
}

# The digest the release records for one file.  `sha256sums.txt` lists
# every platform's CLI, one per line, in `sha256sum` format — the
# digest, two spaces and the file name with a `./` prefix — so the
# entry is looked up instead of checking the whole file.
recorded_digest() {
    awk -v want="$1" '
        {
            file = $2
            sub(/^\*/, "", file)
            sub(/^\.\//, "", file)
            if (file == want) {
                print $1
                exit
            }
        }
    ' "$2"
}

expected=$(recorded_digest "tailwindcss-$platform" "$sums_tmp" | tr 'A-Z' 'a-z')
if [ -z "$expected" ]; then
    die "sha256sums.txt has no entry for tailwindcss-$platform — refusing to install"
fi

actual=$(digest_of "$bin_tmp" | tr 'A-Z' 'a-z')
if [ "$actual" != "$expected" ]; then
    die "checksum mismatch for tailwindcss-$platform
  expected: $expected
  got:      $actual
Nothing was installed — the download is corrupt or the mirror is wrong."
fi

# ── the installation ────────────────────────────────────────────────────────

# The mode is set on the temporary file, before it is moved into place:
# the cache holds an executable or nothing at all.
chmod 0755 "$bin_tmp" || die "cannot make $bin_tmp executable"
mv "$bin_tmp" "$cache_path" || die "cannot install $cache_path"

# The link is the last thing that happens, so a failed download never
# replaces the link of a working checkout.  `bin/` is gitignored and
# does not exist in a fresh checkout — the script creates it.
mkdir -p "$link_dir" || die "cannot create the link directory $link_dir"
ln -sf "$cache_path" "$link_dir/tailwindcss" || die "cannot link $link_dir/tailwindcss"

log "  tailwindcss v$tailwind_version ($platform) → $cache_path"
log "  $link_dir/tailwindcss → $cache_path"
