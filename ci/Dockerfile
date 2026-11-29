# Job image for GitLab CI: kaniko (builds images without a Docker daemon)
# with lode in it, so one job can install node_modules from the runner's
# shared lode store and build the production image.
#
#   docker build -f ci/Dockerfile -t <registry>/lode/kaniko:0.1 .
ARG KANIKO=gcr.io/kaniko-project/executor:v1.23.2-debug

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && strip target/release/lode

FROM ${KANIKO}
COPY --from=build /src/target/release/lode /kaniko/lode
