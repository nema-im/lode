# lode as a tiny image to copy into other builds:
#
#   COPY --from=<registry>/lode:0.1 /usr/local/bin/lode /usr/local/bin/lode
#
# Static musl binary: runs on Alpine, Debian, Ubuntu alike.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && strip target/release/lode

FROM scratch
COPY --from=build /src/target/release/lode /usr/local/bin/lode
ENTRYPOINT ["/usr/local/bin/lode"]
