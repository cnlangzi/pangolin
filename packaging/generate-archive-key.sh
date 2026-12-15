#!/usr/bin/env bash
# Generate the Pangolin archive signing key pair.
#
# The public half is committed at packaging/keys/pangolin-archive-keyring.asc
# (and deployed to the apt/rpm repository site).  The private half must never
# enter the repository: it goes into the repository secrets
# PANGOLIN_REPO_SIGNING_KEY (base64 of the armored private key) and
# PANGOLIN_REPO_SIGNING_PASSPHRASE.
#
# Usage:
#   packaging/generate-archive-key.sh [--out-dir DIR] [--install-key]
#                                     [--set-secrets] [--repo OWNER/REPO]
#
# Options:
#   --out-dir DIR    Where to write the generated files
#                    (default: ~/.config/pangolin/archive-key).
#   --install-key    Copy the new public key over
#                    packaging/keys/pangolin-archive-keyring.asc.
#   --set-secrets    Upload the private key and passphrase with `gh secret set`.
#   --repo OWNER/REPO
#                    Repository used by --set-secrets (default: cnlangzi/pangolin).
#   --force          Overwrite an existing output directory.
#   --no-passphrase  Generate an unprotected key (not recommended).
#
# The passphrase is taken from PANGOLIN_REPO_SIGNING_PASSPHRASE when set;
# otherwise a random one is generated and saved next to the key.

set -euo pipefail
umask 077

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)

uid="Pangolin Archive Key <noreply@github.com>"
out_dir="${HOME}/.config/pangolin/archive-key"
repo="cnlangzi/pangolin"
install_key=0
set_secrets=0
force=0
no_passphrase=0

usage() {
    sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --out-dir)
            [ "$#" -ge 2 ] || { echo "--out-dir needs a value" >&2; exit 2; }
            out_dir="$2"
            shift 2
            ;;
        --uid)
            [ "$#" -ge 2 ] || { echo "--uid needs a value" >&2; exit 2; }
            uid="$2"
            shift 2
            ;;
        --repo)
            [ "$#" -ge 2 ] || { echo "--repo needs a value" >&2; exit 2; }
            repo="$2"
            shift 2
            ;;
        --install-key) install_key=1; shift ;;
        --set-secrets) set_secrets=1; shift ;;
        --force) force=1; shift ;;
        --no-passphrase) no_passphrase=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

command -v gpg >/dev/null 2>&1 || { echo "gpg is required" >&2; exit 1; }
command -v base64 >/dev/null 2>&1 || { echo "base64 is required" >&2; exit 1; }
if [ "$set_secrets" -eq 1 ]; then
    command -v gh >/dev/null 2>&1 || { echo "gh is required for --set-secrets" >&2; exit 1; }
fi

if [ -e "$out_dir" ]; then
    if [ "$force" -eq 0 ] && [ -n "$(ls -A "$out_dir" 2>/dev/null)" ]; then
        echo "output directory $out_dir is not empty; pass --force to overwrite" >&2
        exit 1
    fi
fi
mkdir -p "$out_dir"
chmod 700 "$out_dir"

tmp=$(mktemp -d)
cleanup() { rm -rf "$tmp"; }
trap cleanup EXIT INT TERM
GNUPGHOME="$tmp/gnupg"
mkdir -m 700 "$GNUPGHOME"
export GNUPGHOME

pass_file="$tmp/passphrase"
generated_passphrase=0
if [ "$no_passphrase" -eq 1 ]; then
    : > "$pass_file"
elif [ -n "${PANGOLIN_REPO_SIGNING_PASSPHRASE:-}" ]; then
    printf '%s' "$PANGOLIN_REPO_SIGNING_PASSPHRASE" > "$pass_file"
else
    # 32 random bytes as hex: no quoting or newline surprises in a secret.
    od -An -N32 -tx1 /dev/urandom | tr -d ' \n' > "$pass_file"
    generated_passphrase=1
fi
chmod 600 "$pass_file"

gpg --batch --pinentry-mode loopback --passphrase-file "$pass_file" \
    --quick-generate-key "$uid" rsa4096 sign never

fpr=$(gpg --batch --with-colons --list-secret-keys \
    | awk -F: '$1 == "fpr" { print $10; exit }')
[ -n "$fpr" ] || { echo "could not read the new key fingerprint" >&2; exit 1; }

pub_out="$out_dir/pangolin-archive-keyring.asc"
priv_out="$out_dir/archive-private-key.asc"
b64_out="$out_dir/archive-private-key.b64"
pass_out="$out_dir/passphrase"

gpg --batch --armor --export "$fpr" > "$pub_out"
chmod 644 "$pub_out"

gpg --batch --pinentry-mode loopback --passphrase-file "$pass_file" \
    --armor --export-secret-keys "$fpr" > "$priv_out"
chmod 600 "$priv_out"

base64 < "$priv_out" | tr -d '\n' > "$b64_out"
chmod 600 "$b64_out"

# Always keep the passphrase used for this key next to it, so it can be
# recovered later if this shell exits before the secrets are uploaded.
cp "$pass_file" "$pass_out"
chmod 600 "$pass_out"

# The revocation certificate lets the key be retired if it ever leaks.
if [ -f "$GNUPGHOME/openpgp-revocs.d/$fpr.rev" ]; then
    cp "$GNUPGHOME/openpgp-revocs.d/$fpr.rev" "$out_dir/revocation-cert.asc"
    chmod 600 "$out_dir/revocation-cert.asc"
fi

if [ "$install_key" -eq 1 ]; then
    cp "$pub_out" "$repo_root/packaging/keys/pangolin-archive-keyring.asc"
    chmod 644 "$repo_root/packaging/keys/pangolin-archive-keyring.asc"
fi

if [ "$set_secrets" -eq 1 ]; then
    gh secret set PANGOLIN_REPO_SIGNING_KEY --repo "$repo" < "$b64_out"
    gh secret set PANGOLIN_REPO_SIGNING_PASSPHRASE --repo "$repo" < "$pass_out"
fi

echo
echo "fingerprint: $fpr"
if [ "$generated_passphrase" -eq 1 ]; then
    echo "a random passphrase was generated: $pass_out"
fi
echo "public key : $pub_out"
echo "private key: $priv_out  (keep out of the repository)"
echo "base64 key : $b64_out    -> PANGOLIN_REPO_SIGNING_KEY"
echo "passphrase : $pass_out   -> PANGOLIN_REPO_SIGNING_PASSPHRASE"
if [ "$install_key" -eq 1 ]; then
    echo "public key installed into packaging/keys/pangolin-archive-keyring.asc"
fi
if [ "$set_secrets" -eq 1 ]; then
    echo "secrets uploaded to $repo"
else
    echo
    echo "next steps:"
    echo "  gh secret set PANGOLIN_REPO_SIGNING_KEY --repo $repo < $b64_out"
    echo "  gh secret set PANGOLIN_REPO_SIGNING_PASSPHRASE --repo $repo < $pass_out"
    echo "  packaging/generate-archive-key.sh --install-key ...  (or copy $pub_out)"
    echo "  update the fingerprint in docs/packaging.md, docs/packaging.en-US.md, docs/release.md"
fi
