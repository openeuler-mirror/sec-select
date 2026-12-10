# Match the Debian runtime release for glibc compatibility.
FROM rust:1.90-bookworm AS builder
ENV RUSTUP_DIST_SERVER=https://rsproxy.cn \
    RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
WORKDIR /build
COPY .cargo/config.toml .cargo/config.toml
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked --bin ratls

FROM debian:bookworm-slim AS client
RUN sed -i 's|deb.debian.org|mirrors.ustc.edu.cn|g' /etc/apt/sources.list.d/debian.sources \
    && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 ratls \
    && useradd --uid 10001 --gid ratls --no-create-home --shell /usr/sbin/nologin ratls \
    && install -d -o ratls -g ratls /etc/ratls/certs
COPY --from=builder /build/target/release/ratls /usr/local/bin/ratls
WORKDIR /etc/ratls
USER 10001:10001
EXPOSE 10080 10443
# client-serve handles SIGINT through tokio::signal::ctrl_c().
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/ratls"]
CMD ["client-serve", "--config", "/etc/ratls/client.yaml"]
