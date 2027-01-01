#!/usr/bin/env bash
# Makes the two release keys that update images of matter-rs are signed with. Run it once, by
# the person who owns the releases, on a machine that person trusts.
#
# Usage: ./scripts/update-key.sh DIRECTORY
#
# DIRECTORY must be outside of every git repository (the tool refuses anything else) and should
# be on storage that can be taken offline. Two directories are made in it:
#
#   DIRECTORY/for-github/     the SIGNING key. Its private part becomes the secret
#                             UPDATE_SIGNING_KEY of the environment `release` at GitHub,
#                             which the release workflow signs every release with.
#   DIRECTORY/offline-only/   the RECOVERY key. Its private part never goes to GitHub or to any
#                             other service. It signs a release by hand on the day the signing
#                             key is lost or has to be replaced.
#
# Each holds a `.secret` file (the private key, readable by its owner only) and a `.public`
# file. The private keys are never printed, and no existing file is overwritten: run again in
# the same directory and the new keys go beside the old ones.
#
# Afterwards, as the tool says for each key:
#   1. the two lines it prints for RELEASE_KEYS go into crates/update-image/src/keys.rs (the
#      `.public` files hold them too, so they can be handed to whoever edits the source);
#   2. `gh secret set UPDATE_SIGNING_KEY --env release < DIRECTORY/for-github/<name>.secret`,
#      after the environment `release` was created and limited to the tags `v*`
#      (doc/self-update.md has the steps); never as a secret of the repository;
#   3. DIRECTORY/offline-only/ is moved to offline storage, with a second copy elsewhere.
set -euo pipefail

if [ $# -ne 1 ] || [ -z "$1" ]; then
    echo "usage: ./scripts/update-key.sh DIRECTORY (outside of every git repository)" >&2
    exit 2
fi

# An absolute path, because the tool runs in the checkout.
case "$1" in
/*) directory="$1" ;;
*) directory="$PWD/$1" ;;
esac

cd "$(dirname "$0")/.."

if command -v cargo >/dev/null 2>&1; then
    cargo=cargo
elif [ -x "$HOME/.cargo/bin/cargo" ]; then
    cargo="$HOME/.cargo/bin/cargo"
else
    echo "cargo not found: install Rust through rustup (https://rustup.rs)." >&2
    exit 1
fi

# The tool is built first, so that its output is not mixed with the compiler's.
"$cargo" build --quiet --package matter-rs-xtask

echo "== 1 of 2: the signing key (for GitHub)"
"$cargo" run --quiet --package matter-rs-xtask -- update-key new --role signing "$directory/for-github"
echo
echo "== 2 of 2: the recovery key (offline only)"
"$cargo" run --quiet --package matter-rs-xtask -- update-key new --role recovery "$directory/offline-only"
