FROM foundationdb/foundationdb@sha256:ac1d17084ca3f245d963168b9fc9abe8b38c747dad6fbcb2ee7390b06353a35a AS fdb
RUN library="$(find -L /usr /lib -name libfdb_c.so -print -quit 2>/dev/null)" && \
    test -n "$library" && cp -L "$library" /tmp/libfdb_c.so

FROM rust:1.100.1-slim-trixie AS build
RUN apt-get update -qq && apt-get install -y --no-install-recommends clang libclang-dev build-essential pkg-config cmake ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=fdb /tmp/libfdb_c.so /usr/local/lib/libfdb_c.so
ENV CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4 LIBRARY_PATH=/usr/local/lib
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    ldconfig && cargo build --locked -p firecrawl-nuq-fdb --features native && \
    cp /src/target/debug/firecrawl-nuq-fdb /usr/local/bin/firecrawl-nuq-fdb

FROM debian:trixie-slim
COPY --from=fdb /tmp/libfdb_c.so /usr/local/lib/libfdb_c.so
COPY --from=build /usr/local/bin/firecrawl-nuq-fdb /usr/local/bin/firecrawl-nuq-fdb
RUN ldconfig
USER 65534
ENTRYPOINT ["/usr/local/bin/firecrawl-nuq-fdb"]
