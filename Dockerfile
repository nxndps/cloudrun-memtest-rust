# Run the Rust toolchain natively on the build machine (arm64 Podman or amd64
# Cloud Build) with zero QEMU emulation.
# Podman passes the already-built :deps image so a source-only change does not
# rebuild the toolchain. This ARG has to stay above the first FROM. Cloud Build
# leaves the default, which is the deps stage below.
ARG DEPS_IMAGE=deps
FROM --platform=$BUILDPLATFORM rust:1.100-slim AS deps

# gcc-x86-64-linux-gnu is only the linker. rustc ships the musl runtime.
# ring's C files need a compiler that targets x86_64-linux-musl. The glibc
# cross gcc includes the build machine's /usr/include/stdint.h and dies on
# bits/libc-header-start.h.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        xz-utils \
        gcc-x86-64-linux-gnu \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl

# zig cc runs on either build arch and emits x86_64 musl objects.
ARG ZIG_VERSION=0.14.1
RUN set -eux; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      amd64) zig_arch=x86_64-linux ;; \
      arm64) zig_arch=aarch64-linux ;; \
      *) echo "unsupported build arch: $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://ziglang.org/download/${ZIG_VERSION}/zig-${zig_arch}-${ZIG_VERSION}.tar.xz" -o /tmp/zig.tar.xz; \
    tar -xJf /tmp/zig.tar.xz -C /opt; \
    rm /tmp/zig.tar.xz; \
    ln -s "/opt/zig-${zig_arch}-${ZIG_VERSION}/zig" /usr/local/bin/zig

COPY docker/x86_64-linux-musl-cc /usr/local/bin/x86_64-linux-musl-cc
RUN chmod +x /usr/local/bin/x86_64-linux-musl-cc

ENV CC_x86_64_unknown_linux_musl=/usr/local/bin/x86_64-linux-musl-cc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-gnu-gcc

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY egress/Cargo.toml egress/Cargo.toml
COPY cgroup/Cargo.toml cgroup/Cargo.toml
COPY environment/Cargo.toml environment/Cargo.toml
COPY ipinfo/Cargo.toml ipinfo/Cargo.toml
COPY memory/Cargo.toml memory/Cargo.toml
COPY metadata/Cargo.toml metadata/Cargo.toml
COPY network/Cargo.toml network/Cargo.toml
COPY processes/Cargo.toml processes/Cargo.toml
COPY uptime/Cargo.toml uptime/Cargo.toml
COPY authinfo/Cargo.toml authinfo/Cargo.toml

# Cache compiled dependencies separately from source. Section crates are
# stubbed here and replaced in the builder stage.
RUN mkdir -p src \
 && echo 'fn main() {}' > src/main.rs \
 && for crate in egress cgroup environment ipinfo memory metadata network processes uptime authinfo; do \
      mkdir -p "$crate/src"; \
      echo '' > "$crate/src/lib.rs"; \
    done \
 && cargo build --release --target x86_64-unknown-linux-musl \
      --config 'lints.cargo.unused_dependencies="allow"' \
 && rm -rf src \
 && for crate in egress cgroup environment ipinfo memory metadata network processes uptime authinfo; do \
      rm -rf "$crate/src" \
             "target/x86_64-unknown-linux-musl/release/.fingerprint/${crate}-"*; \
      rm -f "target/x86_64-unknown-linux-musl/release/deps/lib${crate}-"* \
            "target/x86_64-unknown-linux-musl/release/deps/${crate}-"*; \
    done \
 && rm -f target/x86_64-unknown-linux-musl/release/memprobe \
          target/x86_64-unknown-linux-musl/release/memprobe.d \
 && rm -rf target/x86_64-unknown-linux-musl/release/.fingerprint/memprobe-* \
 && rm -f target/x86_64-unknown-linux-musl/release/deps/memprobe-* \
          target/x86_64-unknown-linux-musl/release/deps/libmemprobe-*

# -- end of deps stage --
FROM ${DEPS_IMAGE} AS builder
COPY egress ./egress
COPY cgroup ./cgroup
COPY environment ./environment
COPY ipinfo ./ipinfo
COPY memory ./memory
COPY metadata ./metadata
COPY network ./network
COPY processes ./processes
COPY uptime ./uptime
COPY authinfo ./authinfo
COPY src ./src

# Build static binary with symbols stripped
RUN RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-s" \
    cargo build --release --target x86_64-unknown-linux-musl

# Fail fast if any dynamic library slipped in
RUN if ldd target/x86_64-unknown-linux-musl/release/memprobe 2>/dev/null | grep -q "=> /"; then \
      echo "ERROR: Binary is dynamically linked!" && exit 1; \
    fi

FROM scratch
# Required if memprobe makes outbound HTTPS calls (e.g. GCP APIs, webhooks)
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
COPY --from=builder /src/target/x86_64-unknown-linux-musl/release/memprobe /memprobe

USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/memprobe"]