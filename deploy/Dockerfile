# Build context: repository root.
#   docker build -f deploy/Dockerfile -t mydesk-server .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p mydesk-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 mydesk && mkdir /data && chown mydesk /data
COPY --from=build /src/target/release/mydesk-server /usr/local/bin/mydesk-server
USER mydesk
ENV MYDESK_DB=/data/mydesk.redb \
    RUST_LOG=info
VOLUME /data
EXPOSE 21116/tcp 21117/tcp
ENTRYPOINT ["mydesk-server"]
