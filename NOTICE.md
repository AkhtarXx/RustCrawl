# Upstream attribution

This project is based on [Firecrawl](https://github.com/firecrawl/firecrawl). The audited source baseline is [commit `182a014c39a5d240762404e0072726900a31ba31`](https://github.com/firecrawl/firecrawl/tree/182a014c39a5d240762404e0072726900a31ba31). Upstream Firecrawl contributors wrote the original source. See the [upstream source and history](https://github.com/firecrawl/firecrawl) for their individual attribution.

This port, as audited on 17 December 2026, wraps and modifies files from `apps/api/native/crates/firecrawl-core` and implements the self-hosted orchestration through Rust crates. The [file ledger](docs/upstream-file-ledger.csv) identifies the retained and adapted paths.

The workspace declares AGPL-3.0-only and includes the [upstream license text](LICENSE). Upstream files retain their copyright and license terms. Independent dependencies have the licenses recorded by their own projects. The AGPL contains conditions for distributing modified source and for making corresponding source available to users of a modified network service. [Upstream license at the audited commit](https://github.com/firecrawl/firecrawl/blob/182a014c39a5d240762404e0072726900a31ba31/LICENSE)

## RustXNG

The Compose stack includes [RustXNG](https://github.com/sahenjp/RustXNG) (`ghcr.io/sahenjp/rustxng:0.41.0`) as the default metasearch service for `/v2/search`. RustXNG is a separate AGPL-3.0-or-later project based on SearXNG's design; its license and NOTICE are available in its [repository](https://github.com/sahenjp/RustXNG). RustCrawl talks to it over its SearXNG-compatible HTTP JSON API; no RustXNG source is merged into this workspace. The pinned source reference is kept in `vendor/rustxng` when the submodule is initialized.
