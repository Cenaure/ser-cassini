# Flood maps API (Rust). HiGHS bindings need clang/libclang, cmake and a C++ compiler.
FROM rust:1-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends clang libclang-dev cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Dependencies first (cached layer), then the real sources.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release && cp target/release/floodmaps /usr/local/bin/floodmaps

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libstdc++6 libgomp1 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/floodmaps /usr/local/bin/floodmaps
WORKDIR /app
EXPOSE 8080
ENTRYPOINT ["floodmaps"]
CMD ["serve"]
