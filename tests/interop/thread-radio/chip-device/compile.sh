#!/usr/bin/env bash
# The part of build.sh that runs inside the build image: fetches connectedhomeip at the pinned
# commit with the submodules of the platform `linux`, sets up its build tools and builds the one
# example. Usage: compile.sh WORK OUT, with pin.env in the environment.
set -euo pipefail

work="${1:?usage: compile.sh WORK OUT}"
out="${2:?usage: compile.sh WORK OUT}"
jobs="${CHIP_BUILD_JOBS:-$(nproc)}"
source="$work/connectedhomeip"

echo "== fetch connectedhomeip $CHIP_COMMIT"
# The directory belongs to the user of the machine, not to the user of the image.
git config --global --add safe.directory '*'
if [ "$(git -C "$source" rev-parse HEAD 2>/dev/null || true)" != "$CHIP_COMMIT" ]; then
    rm -rf "$source"
    git init -q "$source"
    git -C "$source" fetch -q --depth 1 "$CHIP_REPOSITORY" "$CHIP_COMMIT"
    git -C "$source" checkout -q FETCH_HEAD
fi
[ "$(git -C "$source" rev-parse HEAD)" = "$CHIP_COMMIT" ] || { echo "not the pinned commit" >&2; exit 1; }
cd "$source"
scripts/checkout_submodules.py --allow-changing-global-git-config --shallow --platform linux

echo "== set up the build tools the commit names"
export PW_NO_CIPD_CACHE_DIR=1 PW_ENVSETUP_NO_BANNER=1
set +eu
# shellcheck disable=SC1091  # a file of the sources that were just fetched
source scripts/bootstrap.sh -p all,linux
set -eu

echo "== build $CHIP_TARGET with $jobs jobs"
scripts/build/build_examples.py --target "$CHIP_TARGET" --ninja-jobs "$jobs" build
program="out/$CHIP_TARGET/$CHIP_PROGRAM"
strip -o "$out/$CHIP_PROGRAM-amd64" "$program"
chmod 0755 "$out/$CHIP_PROGRAM-amd64"
# What the program needs from the machine it runs on.
ldd "$program" | awk '{ print $1 }' | sort >"$out/$CHIP_PROGRAM-amd64.libraries"
echo "$CHIP_COMMIT" >"$out/$CHIP_PROGRAM-amd64.commit"
ls -l "$out"
