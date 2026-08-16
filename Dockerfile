# DSHC-Hub 最小部署镜像（§15 推荐拓扑：reverse proxy → dshc-hub serve → PostgreSQL）。
FROM rust:1.97-bookworm AS builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/dshc-hub /usr/local/bin/dshc-hub
# 安全审查 minor 10：以非 root 运行。
RUN useradd --system --uid 10001 --create-home dshc
USER dshc
EXPOSE 8080
ENTRYPOINT ["dshc-hub"]
CMD ["serve"]
