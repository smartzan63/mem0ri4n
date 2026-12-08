# Builds for the machine it runs on (x86_64 or aarch64). Build on the target:
#   docker build -t mem0ri4n .
# Runtime needs no system CA store: reqwest uses rustls with bundled
# webpki roots. curl is installed only for a container healthcheck
# (`curl -sf http://localhost:3000/health`); git so
# a team server can run `index-repo` on its own checkout.

FROM rust:1-slim-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY tools/console/template.html ./tools/console/template.html
RUN cargo build --release -j 2

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/mem0ri4n /usr/local/bin/mem0ri4n
COPY LICENSE.md /usr/share/doc/mem0ri4n/LICENSE.md
ENV MEM0RI4N_DB_PATH=/data/mem0ri4n.db
# The binary binds 127.0.0.1 by default; a published container port needs all interfaces.
ENV MEM0RI4N_BIND=0.0.0.0
EXPOSE 3000
ENTRYPOINT ["mem0ri4n"]
