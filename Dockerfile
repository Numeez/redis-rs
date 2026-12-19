# ---------- stage 1: build ----------
FROM rust:1.88 AS builder
WORKDIR /app
COPY . .
RUN cargo build --release

# ---------- stage 2: run ----------
FROM debian:bookworm-slim

COPY --from=builder /app/target/release/redis-rs /usr/local/bin/redis-rs

RUN useradd --system redis && mkdir /data && chown redis /data
USER redis

ENV REDIS_RS_BIND=0.0.0.0:6969
ENV REDIS_RS_METRICS_BIND=0.0.0.0:9001
ENV REDIS_RS_DATA_DIR=/data
EXPOSE 6969
EXPOSE 9001
CMD ["redis-rs"]
