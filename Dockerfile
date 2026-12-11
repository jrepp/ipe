# Stage 1: Build the v2 IPE runtime and integration control-plane binaries
# and assemble a minimal scratch rootfs with ONLY the exact dynamic linker,
# C/C++ runtime libraries, CA bundle, and non-root writable directories.
FROM rust:1-slim AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    cmake \
    libclang-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY vendor ./vendor
COPY tools/integration-host ./tools/integration-host
COPY tools/github-contract ./tools/github-contract
COPY design/tokens.css ./design/tokens.css
COPY licenses ./licenses

RUN cargo build --locked --release \
    --package ipe-server --bin ipe-server \
    --package ipe-integration --bin ipe-integration

# Assemble minimal rootfs for FROM scratch (zero shell, zero apt, zero curl)
RUN set -eux; \
    ROOTFS=/rootfs; \
    mkdir -p \
      "${ROOTFS}/usr/local/bin" \
      "${ROOTFS}/usr/share/licenses/ipe" \
      "${ROOTFS}/etc/ssl/certs" \
      "${ROOTFS}/etc/ipe" \
      "${ROOTFS}/var/lib/ipe" \
      "${ROOTFS}/var/lib/ipe-control-plane" \
      "${ROOTFS}/tmp"; \
    cp /app/target/release/ipe-server "${ROOTFS}/usr/local/bin/ipe-server"; \
    cp /app/target/release/ipe-integration "${ROOTFS}/usr/local/bin/ipe-integration"; \
    strip "${ROOTFS}/usr/local/bin/ipe-server" "${ROOTFS}/usr/local/bin/ipe-integration"; \
    cp -r /app/licenses/. "${ROOTFS}/usr/share/licenses/ipe/"; \
    cp /etc/ssl/certs/ca-certificates.crt "${ROOTFS}/etc/ssl/certs/ca-certificates.crt"; \
    printf 'ipe:x:1000:1000:IPE:/:/sbin/nologin\n' > "${ROOTFS}/etc/passwd"; \
    printf 'ipe:x:1000:\n' > "${ROOTFS}/etc/group"; \
    for bin in "${ROOTFS}/usr/local/bin/ipe-server" "${ROOTFS}/usr/local/bin/ipe-integration"; do \
      ldd "${bin}" | awk '/=> \// {print $3} /^[[:space:]]*\// {print $1}' | while read -r lib; do \
        [ -e "${lib}" ] && mkdir -p "${ROOTFS}$(dirname "${lib}")" && cp -L "${lib}" "${ROOTFS}${lib}"; \
      done; \
    done; \
    chown -R 1000:1000 "${ROOTFS}/var/lib/ipe" "${ROOTFS}/var/lib/ipe-control-plane" "${ROOTFS}/etc/ipe" "${ROOTFS}/tmp"; \
    chmod 700 "${ROOTFS}/var/lib/ipe" "${ROOTFS}/var/lib/ipe-control-plane"

# Stage 2: Minimal FROM scratch image (zero OS packages, zero shell)
FROM scratch

COPY --from=builder /rootfs /

USER 1000:1000
WORKDIR /

EXPOSE 9001

ENTRYPOINT ["/usr/local/bin/ipe-server"]
