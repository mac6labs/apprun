# Rust with cargo-chef already installed.
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.99.1-alpine@sha256:000cac9096459ebc31e55e1a99bed090b1ce3511f006b4b101fd2d4f4bcb4d1e AS chef

RUN apk add --no-cache sqlite-dev pkgconfig openssl-dev musl-dev

ENV RUSTFLAGS="-C target-feature=-crt-static"
WORKDIR /app

# ─────────────────────────────────────────────
# Stage 3: Generate dependency recipe
# ─────────────────────────────────────────────
FROM chef AS planner

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
COPY frontend/ ./frontend/
COPY migrations/ ./migrations/
RUN cargo chef prepare --recipe-path recipe.json

# ─────────────────────────────────────────────
# Stage 4: Build dependencies only (cached)
# ─────────────────────────────────────────────
FROM chef AS builder

COPY --from=planner /app/recipe.json recipe.json
# This layer is cached as long as Cargo.toml/Cargo.lock don't change
RUN --network=host cargo chef cook --release --locked --recipe-path recipe.json

# Now copy source and build only your code
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
COPY migrations/ ./migrations/

COPY .sqlx/ ./.sqlx/
COPY frontend/ ./frontend/
COPY DOCUMENTATION.md ./
COPY docs/ ./docs/

RUN --network=host SQLX_OFFLINE=true cargo build --release --locked --bin apprun

# ─────────────────────────────────────────────
# Stage 5: Minimal runtime image
# ─────────────────────────────────────────────
FROM alpine:3

RUN apk add --no-cache \
    ca-certificates \
    sqlite-libs \
    openssl \
    libgcc \
    curl

WORKDIR /app

COPY --from=builder /app/target/release/apprun ./apprun
COPY config/ ./config/

VOLUME ["/data"]

EXPOSE 3001 3080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:3001/api/v1/health || exit 1

CMD ["./apprun", "start"]
