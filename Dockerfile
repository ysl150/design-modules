# Both stages on Debian trixie: a binary built against a newer glibc than the
# runtime image has exits at start (seen as exit code 1 on Cloudflare).
FROM rust:1.99-slim-trixie AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/design-modules /usr/local/bin/design-modules
ENV PORT=8080
EXPOSE 8080
USER nobody
CMD ["design-modules"]
