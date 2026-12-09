FROM rust:1-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends libssl3 ca-certificates && rm -rf /var/lib/apt/lists/*
# Chung Sen offers DHE with a 1024-bit key, which OpenSSL rejects; drop DHE so it falls back to static RSA
RUN printf 'openssl_conf = openssl_init\n[openssl_init]\nssl_conf = ssl_sect\n[ssl_sect]\nsystem_default = sys\n[sys]\nCipherString = DEFAULT:!kDHE\n' > /etc/ssl/no-dhe.cnf
ENV OPENSSL_CONF=/etc/ssl/no-dhe.cnf
COPY --from=build /app/target/release/property-auction /usr/local/bin/property-auction
CMD ["property-auction"]
