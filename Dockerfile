FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

FROM debian:trixie-slim
COPY --from=build /src/target/release/passerby /usr/local/bin/passerby
COPY web /srv/web
ENV WEB_DIR=/srv/web
USER nobody
CMD ["passerby"]
