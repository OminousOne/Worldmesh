# syntax=docker/dockerfile:1
FROM rust:1-trixie AS rust-build
WORKDIR /repo
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/repo/target \
    cargo build --locked --release -p worldmesh-flight \
    && cp target/release/worldmesh-flight /usr/local/bin/worldmesh-flight

FROM debian:trixie-slim AS server
COPY --from=rust-build /usr/local/bin/worldmesh-flight /usr/local/bin/worldmesh-flight
ENTRYPOINT ["worldmesh-flight"]

FROM node:22-alpine AS web-build
WORKDIR /repo
COPY package.json package-lock.json ./
COPY packages/ packages/
COPY examples/medieval/client/package.json examples/medieval/client/package.json
COPY examples/flight/client/ examples/flight/client/
RUN --mount=type=cache,target=/root/.npm \
    npm ci --no-audit --no-fund \
    && npm run build -w flight-client

FROM nginx:alpine AS client
COPY examples/flight/nginx.conf /etc/nginx/conf.d/default.conf
COPY --from=web-build /repo/examples/flight/client/dist/ /usr/share/nginx/html/
