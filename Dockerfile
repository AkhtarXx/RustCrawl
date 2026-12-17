# syntax=docker/dockerfile:1

# The workspace uses edition 2024, which requires Rust 1.85+. The tag is
# pinned for reproducible builds; bump it deliberately when the toolchain
# moves (local integration toolchain: 1.100.1). The slim-bookworm builder
# image ships gcc + libc6-dev, which covers the C toolchain pdf-inspector
# needs at build time. The binaries link glibc (bookworm) and use rustls,
# so the runtime stage needs neither OpenSSL nor a compiler.
ARG RUST_IMAGE=rust:1.100.1-slim-bookworm

# --- chef: cargo-chef turns the dependency graph into a cacheable layer ------
FROM ${RUST_IMAGE} AS chef
RUN cargo install --locked cargo-chef
WORKDIR /app

# --- planner: snapshot Cargo.toml/Cargo.lock into recipe.json ---------------
# The recipe only changes when dependencies change, so the expensive
# dependency compile below is reused across source-only edits. This stage
# stays cheap on its own; invalidating it does not invalidate the cook layer.
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- builder: compile dependencies first, then the server binaries -------
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Dependencies only: this layer is cached until Cargo.lock changes.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo build --release --locked \
    --bin firecrawl-api \
    --bin firecrawl-worker \
    --bin firecrawl-browser \
    --bin firecrawl-html-to-markdown

# --- browser: the page-rendering service with its own Chromium ----------------
# Built with `--target browser`. A container cannot give Chromium the user
# namespaces its sandbox needs, so the container itself is the boundary:
# non-root, and docker-compose.yaml drops every capability.
FROM debian:bookworm-slim AS browser
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    ca-certificates chromium fonts-liberation fonts-noto-core fonts-noto-cjk \
  && rm -rf /var/lib/apt/lists/* \
  && useradd --system --user-group --create-home --shell /usr/sbin/nologin firecrawl
COPY --from=builder /app/target/release/firecrawl-browser /usr/local/bin/
ENV CHROME_NO_SANDBOX=true PORT=3000
USER firecrawl
EXPOSE 3000
CMD ["firecrawl-browser"]

# --- runtime: minimal glibc userland + CA certificates -----------------------
# glibc matches the builder (bookworm == bookworm, no ABI drift) and
# ca-certificates covers outbound HTTPS (scrape targets, LLM/search providers).
# A shell-less gcr.io/distroless/cc-debian12 is a drop-in alternative if a
# hardened runtime is preferred.
FROM debian:bookworm-slim AS runtime
# Scanned PDFs are read in English out of the box. For more languages build
# with e.g. OCR_PACKAGES="tesseract-ocr-urd tesseract-ocr-pol" and set
# OCR_LANGUAGES=eng+urd+pol.
ARG OCR_PACKAGES=""
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    ca-certificates poppler-utils tesseract-ocr ${OCR_PACKAGES} \
  && rm -rf /var/lib/apt/lists/* \
  && groupadd --system firecrawl \
  && useradd --system --gid firecrawl --create-home --home-dir /app \
    --shell /usr/sbin/nologin firecrawl
WORKDIR /app
# Country lookup for RESTRICTED_COUNTRIES: ip-location-db's public-domain data,
# refreshed whenever this layer is rebuilt.
ADD https://github.com/sapics/ip-location-db/releases/download/latest/user-country.mmdb /usr/share/firecrawl/country.mmdb
RUN chmod 644 /usr/share/firecrawl/country.mmdb
ENV GEOIP_COUNTRY_DB=/usr/share/firecrawl/country.mmdb
COPY --from=builder --chown=firecrawl:firecrawl \
  /app/target/release/firecrawl-api \
  /app/target/release/firecrawl-worker \
  /app/target/release/firecrawl-html-to-markdown \
  /usr/local/bin/
USER firecrawl
EXPOSE 3002
# firecrawl-api serves the HTTP API on $PORT (default 3002).
# firecrawl-worker (same image) consumes queue jobs; run it in its own
# container — see docker-compose.yaml.
CMD ["firecrawl-api"]
