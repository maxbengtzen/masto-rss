# Built in the Rust image (musl, statically linked). What runs is just the binary and two empty
# directories. The time zones (jiff) and the root certificates (webpki-roots) are embedded in the
# binary, and SQLite is compiled in. The Rust version is pinned to a patch version; Dependabot
# proposes new ones.
FROM rust:1.100.1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# The dependencies first, in a layer of their own: they change less often than the code.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY VERSION ./
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked \
 && mkdir -p /out/data /out/fs/tmp && chmod 1777 /out/fs/tmp && cp target/release/masto-rss /out/

# CI builds this target (fmt, clippy and the tests); it isn't part of the image.
FROM build AS test
RUN rustup component add clippy rustfmt
COPY examples ./examples
COPY testdata ./testdata
RUN cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked

FROM scratch
COPY --from=build /out/masto-rss /masto-rss
# The database lives in /data, a mounted directory. With read_only, /tmp needs to be a tmpfs.
COPY --from=build --chown=1000:1000 /out/data /data
# /tmp is copied via its parent so its permissions (1777) come along; a tmpfs inherits them.
COPY --from=build /out/fs/ /
USER 1000:1000
# The status page (/status) for Homepage; only reachable from inside the network.
EXPOSE 8080
# The process writes /tmp/masto-rss.alive every minute. If the file is older than 3 minutes, the loop has stalled.
HEALTHCHECK --interval=60s --timeout=5s --start-period=30s --retries=3 CMD ["/masto-rss", "healthcheck"]
ENTRYPOINT ["/masto-rss"]
