# The image for the server. Built by GitHub Actions (.github/workflows/deploy.yml), not on a developer PC.

# ============================================================
# Builder
# ============================================================
FROM rust:1-bookworm AS builder

WORKDIR /app

# Dependency layer: with only the manifest and an empty program, this layer is rebuilt only when a dependency changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

# The program itself. schema.sql is compiled into the binary (src/db.rs).
COPY schema.sql ./
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

# ============================================================
# Runtime
# ============================================================
FROM debian:bookworm-slim AS runtime

# TLS to the mail server, Smartsheet and the Claude API uses the system's OpenSSL and certificates.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/email_auto_engine /usr/local/bin/email_auto_engine

# config.toml is mounted here by docker-compose.prod.yml; passwords and keys come from the environment.
WORKDIR /app
USER nobody

# The GTP feed, open only when GTP_FEED_API_KEY is set.
EXPOSE 8080

# Without arguments it keeps running: one cycle every poll_seconds.
CMD ["email_auto_engine"]
