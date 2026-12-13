# syntax=docker/dockerfile:1
FROM rust:1-trixie AS rust-build
WORKDIR /repo
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/repo/target \
    cargo build --locked --release -p worldmesh-character \
    && cp target/release/worldmesh-character /usr/local/bin/worldmesh-character

FROM debian:trixie-slim AS server
COPY --from=rust-build /usr/local/bin/worldmesh-character /usr/local/bin/worldmesh-character
ENTRYPOINT ["worldmesh-character"]

FROM node:22-alpine AS web-build
WORKDIR /repo
COPY package.json package-lock.json ./
COPY packages/ packages/
COPY examples/medieval/client/package.json examples/medieval/client/package.json
COPY examples/character/client/ examples/character/client/
RUN --mount=type=cache,target=/root/.npm \
    npm ci --no-audit --no-fund \
    && npm run build -w character-client

FROM nginx:alpine AS client
COPY examples/character/nginx.conf /etc/nginx/conf.d/default.conf
COPY --from=web-build /repo/examples/character/client/dist/ /usr/share/nginx/html/
