#!/bin/sh
# Builds a package `matter-rs` for the test of the update helper, inside the test container:
# the real maintainer scripts and the real unit of the service around a program that is a
# shell script, the helper under test and the units of the package.
#
#   stub-package.sh VERSION KIND [HELPER]
#
# KIND says how the "service" of that version behaves:
#   good          runs and gives its sign of life
#   exits         ends at once
#   silent        runs, but gives no sign of life
#   restarts      gives its sign of life, then ends and is started again
#   badconfig     refuses the configuration when asked to check it
#   slowcheck     good, but it takes 20 seconds to check the configuration
#   slow          good, but its maintainer script takes 25 seconds
#   brokenhelper  good, but its update helper does not work
#
# /repo is the checkout (read-only), /out receives matter-rs_VERSION_amd64.deb and holds the
# helper under test as /out/matter-rs-update. HELPER names another file of /out to be the
# helper of this version: one that was built to trust other keys.
set -eu

version="$1"
kind="$2"
helper="${3:-matter-rs-update}"
stage="$(mktemp -d)"
chmod 755 "$stage"
# One file below /lib, which the real package no longer has: on a system with a merged /usr
# that is a link, which the way back must not take for a file of the package.
mkdir -p "$stage/usr/bin" "$stage/usr/lib/matter-rs" "$stage/usr/lib/systemd/system" \
    "$stage/lib/matter-rs" "$stage/usr/share/doc/matter-rs" "$stage/DEBIAN"
echo "matter-rs $version" >"$stage/lib/matter-rs/below-lib"
# Documentation, as the real package has it: a system that excludes it never installs it,
# and the way back must be built without it.
echo "matter-rs $version" >"$stage/usr/share/doc/matter-rs/README"

cat >"$stage/usr/bin/matter-rs" <<SCRIPT
#!/bin/sh
# A stand-in for the service, version $version, kind $kind.
version="$version"
kind="$kind"
SCRIPT
cat >>"$stage/usr/bin/matter-rs" <<'SCRIPT'
state=/var/lib/matter-rs
status=/var/lib/matter-rs-update/status.json

sign_of_life() {
    [ -r "$status" ] || return 0
    target="$(sed -n 's/.*"target":"\([^"]*\)".*/\1/p' "$status")"
    nonce="$(sed -n 's/.*"nonce":"\([^"]*\)".*/\1/p' "$status")"
    [ "$target" = "$version" ] || return 0
    mkdir -p "$state/self-update"
    printf 'nonce=%s\nversion=%s\n' "$nonce" "$version" >"$state/self-update/alive.new"
    mv "$state/self-update/alive.new" "$state/self-update/alive"
}

case "$1" in
--version)
    echo "matter-rs $version"
    ;;
init)
    # init --output PATH
    echo "stub = 1" >"$3"
    ;;
validate)
    # The new program must never be run as root, not for this check either.
    [ "$(id -u)" != 0 ] || exit 9
    [ "$kind" != badconfig ] || exit 1
    [ "$kind" != slowcheck ] || sleep 20
    ;;
run)
    # What the service stores: made once, and no update may touch it.
    [ -e "$state/fabrics.dat" ] || head -c 64 /dev/urandom >"$state/fabrics.dat"
    echo "$version" >>"$state/runs.log"
    case "$kind" in
    exits) exit 1 ;;
    silent) exec sleep infinity ;;
    restarts)
        sign_of_life
        sleep 4
        exit 1
        ;;
    *)
        sleep 1
        sign_of_life
        exec sleep infinity
        ;;
    esac
    ;;
esac
SCRIPT
chmod 755 "$stage/usr/bin/matter-rs"

if [ "$kind" = brokenhelper ]; then
    printf '#!/bin/sh\nexit 1\n' >"$stage/usr/lib/matter-rs/matter-rs-update"
    chmod 755 "$stage/usr/lib/matter-rs/matter-rs-update"
else
    install -m 755 "/out/$helper" "$stage/usr/lib/matter-rs/matter-rs-update"
fi
install -m 644 /repo/packaging/systemd/matter-rs.service \
    /repo/packaging/systemd/matter-rs-update.path \
    /repo/packaging/systemd/matter-rs-update.service \
    "$stage/usr/lib/systemd/system/"

sed -e "s/@VERSION@/$version/" -e "s/@ARCH@/amd64/" /repo/packaging/deb/control.in \
    >"$stage/DEBIAN/control"
for script in postinst prerm postrm; do
    install -m 755 "/repo/packaging/deb/$script" "$stage/DEBIAN/$script"
done
if [ "$kind" = slow ]; then
    # shellcheck disable=SC2016 # the $2 is the maintainer script's
    sed -i 's/^    configure)/    configure)\n        [ -z "$2" ] || sleep 25/' \
        "$stage/DEBIAN/postinst"
fi

dpkg-deb --root-owner-group --build "$stage" "/out/matter-rs_${version}_amd64.deb" >/dev/null
rm -rf "$stage"
