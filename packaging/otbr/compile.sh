#!/usr/bin/env bash
# Compiles otbr-agent for one architecture as a static binary, from the files fetch.sh brought.
# Runs in the build container without network (build.sh).
#
# Usage: compile.sh SOURCES DEB_ARCH OUT_DIR
# Writes to OUT_DIR:
#   otbr-agent      the agent, stripped
#   ot-rcp          OpenThread's simulated radio, for the tests only, never packaged
#   ot-cli-ftd      OpenThread's command line node on a simulated radio, for the tests only, never
#                   packaged
#   dependencies    every source and header file the agent is compiled from
#   copyright, licenses/   the licence texts of those parts (licenses.py)
set -euo pipefail

sources="$(realpath "${1:?usage: compile.sh SOURCES DEB_ARCH OUT_DIR}")"
arch="${2:?}"
out="$(realpath -m "${3:?}")"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=packaging/otbr/pin.env
. "$here/pin.env"

case "$arch" in
    amd64) cpu=x86_64 ;;
    arm64) cpu=aarch64 ;;
    *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac

# Fixed, so that no path of the machine gets into the binary.
work=/build
rm -rf "${work:?}"/*
mkdir -p "$work/tools" "$work/sysroot" "$out"
export SOURCE_DATE_EPOCH="$OTBR_COMMIT_TIME" LC_ALL=C TZ=UTC

echo "== unpack"
unzip -q "$sources/zig.whl" -d "$work/zig-wheel"
unzip -q "$sources/protoc.zip" -d "$work/protoc"
mkdir "$work/dbus" "$work/protobuf"
tar --no-same-owner -xJf "$sources/dbus.tar.xz" -C "$work/dbus" --strip-components=1
tar --no-same-owner -xzf "$sources/protobuf.tar.gz" -C "$work/protobuf" --strip-components=1
cp -a "$sources/ot-br-posix-$OTBR_COMMIT" "$work/ot-br-posix"
# With no repository around, no build script can ask git for a version that depends on the clone.
find "$work/ot-br-posix" -name .git -prune -exec rm -rf {} +
mv "$work/zig-wheel/ziglang" "$work/zig"
chmod +x "$work/zig/zig" "$work/protoc/bin/protoc"

export ZIG="$work/zig/zig" ZIG_TARGET="$cpu-linux-musl"
export ZIG_GLOBAL_CACHE_DIR="$work/zig-cache" ZIG_LOCAL_CACHE_DIR="$work/zig-cache"
for tool in cc c++ ar ranlib objcopy; do
    ln -s "$here/zig-tool.sh" "$work/tools/$tool"
done
# Only what is built here is found, nothing of the container's own libraries.
export PKG_CONFIG_LIBDIR="$work/sysroot/lib/pkgconfig" PKG_CONFIG_PATH=

# Zig refuses __DATE__ and __TIME__; with SOURCE_DATE_EPOCH clang makes them the time of the commit.
flags="-g0 -fPIC -fstack-protector-strong -Wno-date-time -ffile-prefix-map=$work=."

cat >"$work/toolchain.cmake" <<CMAKE
set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR $cpu)
set(CMAKE_C_COMPILER $work/tools/cc)
set(CMAKE_CXX_COMPILER $work/tools/c++)
set(CMAKE_AR $work/tools/ar)
set(CMAKE_RANLIB $work/tools/ranlib)
set(CMAKE_FIND_ROOT_PATH $work/sysroot)
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)
CMAKE

cat >"$work/meson.ini" <<MESON
[binaries]
c = '$work/tools/cc'
cpp = '$work/tools/c++'
ar = '$work/tools/ar'
pkg-config = 'pkg-config'
[built-in options]
c_args = [$(sed "s/[^ ]*/'&'/g; s/ /, /g" <<<"$flags")]
[properties]
needs_exe_wrapper = true
[host_machine]
system = 'linux'
cpu_family = '$cpu'
cpu = '$cpu'
endian = 'little'
MESON

cmake_build() {
    local source="$1" build="$2" target="$3"
    shift 3
    cmake -G Ninja -S "$source" -B "$build" -DCMAKE_TOOLCHAIN_FILE="$work/toolchain.cmake" \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_FLAGS="$flags" -DCMAKE_CXX_FLAGS="$flags" \
        -DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF \
        -DOT_LINKER_MAP=OFF "$@"
    ninja -C "$build" "$target"
}

echo "== libdbus (the library only: no bus daemon, no tools)"
meson setup "$work/dbus-build" "$work/dbus" --cross-file "$work/meson.ini" \
    --prefix=/usr --libdir=lib --sysconfdir=/etc --localstatedir=/var --buildtype=release \
    --default-library=static --wrap-mode=nofallback --auto-features=disabled \
    -Druntime_dir=/run -Dsystem_socket=/run/dbus/system_bus_socket \
    -Dmessage_bus=false -Dtools=false -Dinstalled_tests=false -Dintrusive_tests=false
ninja -C "$work/dbus-build" dbus/libdbus-1.a
mkdir -p "$work/sysroot/lib/pkgconfig" "$work/sysroot/include/dbus-1.0/dbus"
cp "$work/dbus-build/dbus/libdbus-1.a" "$work/sysroot/lib/"
cp "$work"/dbus/dbus/*.h "$work/dbus-build/dbus/dbus-arch-deps.h" \
    "$work/sysroot/include/dbus-1.0/dbus/"
cat >"$work/sysroot/lib/pkgconfig/dbus-1.pc" <<PC
Name: dbus
Description: static libdbus of this build
Version: $(sed -n "s/^ *version: *'\([0-9.]*\)'.*/\1/p" "$work/dbus/meson.build" | head -n 1)
Libs: -L$work/sysroot/lib -ldbus-1
Cflags: -I$work/sysroot/include/dbus-1.0 -DDBUS_STATIC_BUILD
PC

echo "== Protocol Buffers, lite runtime"
cmake_build "$work/protobuf" "$work/protobuf-build" libprotobuf-lite.a \
    -Dprotobuf_BUILD_TESTS=OFF -Dprotobuf_BUILD_PROTOC_BINARIES=OFF -Dprotobuf_WITH_ZLIB=OFF
cp "$work/protobuf-build/libprotobuf-lite.a" "$work/sysroot/lib/"

echo "== otbr-agent"
# - No web interface, no REST interface.
# - No readline (GPL) and no in-process nftables firewall (libnftnl is GPL).
# - Own directories, so that another border router on the same machine is not touched.
# - The version strings are given, not asked from git.
# - musl has no execinfo.h, so a crash logs no back trace.
# - A macro of musl's socket.h compares signed with unsigned, which upstream's -Werror refuses.
defines="-DOPENTHREAD_POSIX_CONFIG_BACKTRACE_ENABLE=0 -Wno-error=sign-compare"
# - OpenThread always compiles its TCP stack (TCPlp) but does not use it with TCP switched off. One
#   of its files has a licence with an advertising clause, so an empty library takes its place: the
#   link fails if the agent ever needs it.
tcplp=third_party/openthread/repo/third_party/tcplp/libtcplp-ftd.a
flags="$flags $defines" cmake_build "$work/ot-br-posix" "$work/otbr-build" "$tcplp" \
    -DCMAKE_EXE_LINKER_FLAGS="-static -pie -s -Wl,-z,relro,-z,now" \
    -DOTBR_DBUS=ON -DOTBR_REST=OFF -DOTBR_WEB=OFF -DOTBR_READLINE=OFF -DOTBR_NFTABLES=OFF \
    -DOTBR_VENDOR_NAME=matter-rs -DOTBR_PRODUCT_NAME=BorderRouter \
    -DOTBR_VERSION="$OTBR_PACKAGE_VERSION" -DOT_PACKAGE_VERSION="${OTBR_COMMIT:0:12}" \
    -DOT_POSIX_SETTINGS_PATH='"/var/lib/matter-rs-otbr"' \
    -DOT_POSIX_FACTORY_CONFIG=/etc/matter-rs-otbr/openthread-factory.conf \
    -DOT_POSIX_PRODUCT_CONFIG=/etc/matter-rs-otbr/openthread-product.conf \
    -DProtobuf_INCLUDE_DIR="$work/protobuf/src" \
    -DProtobuf_LITE_LIBRARY="$work/sysroot/lib/libprotobuf-lite.a" \
    -DProtobuf_LIBRARY="$work/sysroot/lib/libprotobuf-lite.a" \
    -DProtobuf_PROTOC_EXECUTABLE="$work/protoc/bin/protoc"
printf '!<arch>\n' >"$work/otbr-build/$tcplp"
ninja -C "$work/otbr-build" otbr-agent
[ "$(stat -c %s "$work/otbr-build/$tcplp")" = 8 ] || { echo "TCPlp was linked" >&2; exit 1; }
install -m 0755 "$work/otbr-build/src/agent/otbr-agent" "$out/otbr-agent"

echo "== simulated radio (tests only)"
cmake_build "$work/ot-br-posix/third_party/openthread/repo" "$work/rcp-build" ot-rcp \
    -DCMAKE_EXE_LINKER_FLAGS=-s -DOT_PLATFORM=simulation -DOT_FTD=OFF -DOT_MTD=OFF -DOT_RCP=ON -DOT_APP_CLI=OFF \
    -DOT_PACKAGE_VERSION="${OTBR_COMMIT:0:12}"
install -m 0755 "$(find "$work/rcp-build" -type f -name ot-rcp)" "$out/ot-rcp"

echo "== simulated Thread device (tests only)"
# OpenThread's command line node on the same simulated radio: the device that joins the network of
# the agent in the tests.
cmake_build "$work/ot-br-posix/third_party/openthread/repo" "$work/cli-build" ot-cli-ftd \
    -DCMAKE_EXE_LINKER_FLAGS=-s -DOT_PLATFORM=simulation -DOT_FTD=ON -DOT_MTD=OFF -DOT_RCP=OFF -DOT_APP_CLI=ON \
    -DOT_APP_NCP=OFF -DOT_APP_RCP=OFF \
    -DOT_PACKAGE_VERSION="${OTBR_COMMIT:0:12}"
install -m 0755 "$(find "$work/cli-build" -type f -name ot-cli-ftd)" "$out/ot-cli-ftd"

echo "== licences"
# Ninja knows every file each object was compiled from. Left out are the objects that are not in
# the agent: TCPlp (see above) and OpenThread's command line client.
python3 - "$work" otbr-build protobuf-build dbus-build >"$out/dependencies" <<'PYTHON'
import os
import subprocess
import sys

root, builds = sys.argv[1], sys.argv[2:]
files = set()
for build in builds:
    directory = os.path.join(root, build)
    listing = subprocess.run(
        ["ninja", "-C", directory, "-t", "deps"], check=True, capture_output=True, text=True
    ).stdout
    used = False
    for line in listing.splitlines():
        if line.startswith("    "):
            if used:
                files.add(os.path.relpath(os.path.join(directory, line.strip()), root))
        elif line:
            used = "/tcplp-ftd.dir/" not in line and "/ot-ctl.dir/" not in line
print("\n".join(sorted(files)))
PYTHON
"$here/licenses.py" --components "$here/components.toml" --root "$work" \
    --files "$out/dependencies" --out "$out"
