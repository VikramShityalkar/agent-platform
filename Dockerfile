# One image per binary: docker build --build-arg BIN=platform-api .
# BIN ∈ platform-api | platform-worker | tool-gateway | platformctl
FROM rust:1-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG BIN
ENV SQLX_OFFLINE=true
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin ${BIN} && cp target/release/${BIN} /app/service

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /app/service /usr/local/bin/service
USER nonroot
ENTRYPOINT ["/usr/local/bin/service"]
