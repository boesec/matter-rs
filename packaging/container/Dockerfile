# Container image of the matter-rs service, built with the controller, Bluetooth, lent
# Bluetooth radios and the support for a Thread radio like the release packages. It starts as a bridge until the configuration says
# `mode = "controller"`. A Bluetooth adapter of the host is not visible inside a container; the
# controller borrows the radio of another machine instead (`[bluetooth.proxy]`, which needs
# `[management]`), see doc/controller.md. Devices on the network are commissioned as usual.
# A Thread radio does not work in a container either: the image has no border router agent, no
# system D-Bus and none of the rights an agent needs (doc/builds.md).
#
# Build from the repository root:
#
#   docker build -f packaging/container/Dockerfile -t matter-rs .
#
# Run with the host network: Matter commissioning finds the node over multicast DNS, which does
# not cross Docker's bridge network.
#
#   docker run -d --name matter-rs --network host \
#     -v /srv/matter-rs/config.toml:/etc/matter-rs/config.toml:ro \
#     -v matter-rs-state:/var/lib/matter-rs \
#     matter-rs
#
# A starter configuration comes from the image itself; the service user (uid 10001) must be
# able to read it, and nobody else should, because it holds the setup passcode:
#
#   docker run --rm --user "$(id -u)" -v "$PWD:/out" matter-rs init --output /out/config.toml
#   sudo chown 10001:10001 config.toml && sudo chmod 0600 config.toml

# --- build stage: the toolchain pinned in rust-toolchain.toml ----------------------------------
FROM debian:bookworm-slim AS build

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    CARGO_INCREMENTAL=0

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --no-modify-path --profile minimal --default-toolchain none

WORKDIR /src
# The toolchain file first, so that the toolchain layer is reused while the sources change.
COPY rust-toolchain.toml ./
RUN rustup toolchain install && rustc --version

COPY . .
# The features are the same as in .github/workflows/release.yml. Without the symbol table, like the
# binaries of the release packages: with it the binary is near the size limit for no gain.
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
RUN cargo build --release --locked -p matter-rs --features role-controller,ble,host-wifi,ble-proxy,thread-radio,self-update \
    && packaging/deb/check-size.sh target/release/matter-rs \
    && install -D -m 0755 target/release/matter-rs /out/matter-rs

# --- final stage -------------------------------------------------------------------------------
FROM debian:bookworm-slim

# The system's root certificates: the controller fetches the attestation roots over HTTPS, and
# `mqtts://` without `tls_ca` trusts them.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 matter-rs \
    && useradd --system --uid 10001 --gid matter-rs --home-dir /var/lib/matter-rs \
        --shell /usr/sbin/nologin matter-rs \
    && install -d -m 0755 /etc/matter-rs \
    && install -d -m 0700 -o matter-rs -g matter-rs /var/lib/matter-rs

COPY --from=build /out/matter-rs /usr/bin/matter-rs

# The configuration is read from /etc/matter-rs/config.toml (the Linux default); the state
# directory of the non-root service user resolves to /var/lib/matter-rs through XDG_STATE_HOME.
ENV XDG_STATE_HOME=/var/lib
# glibc keeps per-thread malloc arenas with free memory after start-up, a few kB per bridged
# endpoint; two arenas return most of that slack (musl ignores the variable).
ENV MALLOC_ARENA_MAX=2
VOLUME ["/var/lib/matter-rs"]
USER matter-rs:matter-rs
# Documentation only: with --network host the ports are the host's.
EXPOSE 5540/udp 5353/udp

# `docker stop` sends SIGTERM, which stops the node cleanly; its default grace period of
# 10 seconds is enough, `--time 20` matches the systemd unit.
STOPSIGNAL SIGTERM
ENTRYPOINT ["matter-rs"]
CMD ["run"]
