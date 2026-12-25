FROM rust:1.91.1-alpine AS chef

RUN apk add --no-cache sqlite-dev pkgconfig openssl-dev musl-dev
RUN --network=host cargo install cargo-chef --version 0.1.79 --locked

ENV RUSTFLAGS="-C target-feature=-crt-static"
WORKDIR /app

# ─────────────────────────────────────────────
# Stage 3: Generate dependency recipe
# ─────────────────────────────────────────────
FROM chef AS planner

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
COPY frontend/index.html ./frontend/index.html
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
COPY frontend/index.html ./frontend/index.html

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

EXPOSE 3001

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:3001/api/v1/health || exit 1

CMD ["./apprun", "start"]
