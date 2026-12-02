FROM rust:1.93-bookworm AS dependencies
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/main.rs && cargo fetch --locked

FROM dependencies AS build
COPY src ./src
COPY console.html ./
RUN cargo build --release --locked --bins

# Keep the existing shell's Python interpreter available for workspace scripts.
FROM python:3.12-slim
RUN apt-get update && apt-get install -y --no-install-recommends bubblewrap ripgrep && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/remote-tools
COPY --from=build /build/target/release/remote-tools /build/target/release/command-init ./
USER 1000:1000
ENTRYPOINT ["/opt/remote-tools/remote-tools", "--container"]
