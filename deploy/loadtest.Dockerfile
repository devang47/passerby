FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked --example loadtest

FROM debian:trixie-slim
COPY --from=build /src/target/release/examples/loadtest /usr/local/bin/loadtest
