# Upstream attribution

This project is based on [Firecrawl](https://github.com/firecrawl/firecrawl). The original source baseline is [commit `182a014c39a5d240762404e0072726900a31ba31`](https://github.com/firecrawl/firecrawl/tree/182a014c39a5d240762404e0072726900a31ba31). Upstream Firecrawl contributors wrote the original source. See the [upstream source and history](https://github.com/firecrawl/firecrawl) for their individual attribution.

The [updated source audit](docs/UPSTREAM-REVIEW.md) covers Firecrawl through [`9d4422d`](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0). The port incorporates [upstream html.rs](https://github.com/firecrawl/firecrawl/blob/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/native/crates/firecrawl-core/src/html.rs) from this revision, including its DOM scoping fix and metadata extraction.

This port wraps and modifies files from `apps/api/native/crates/firecrawl-core` and implements the self-hosted orchestration through Rust crates. The [file ledger](docs/upstream-file-ledger.csv) identifies the retained and adapted paths.

The workspace declares AGPL-3.0-only and includes the [upstream license text](LICENSE). Upstream files retain their copyright and license terms. Independent dependencies have the licenses recorded by their own projects. The AGPL contains conditions for distributing modified source and for making corresponding source available to users of a modified network service. [Upstream license at the audited commit](https://github.com/firecrawl/firecrawl/blob/182a014c39a5d240762404e0072726900a31ba31/LICENSE)

## RustXNG

The Compose stack builds RustXNG `v0.41.0` from the unmodified source snapshot at `vendor/rustxng`, pinned to upstream commit `170d74f7bb07051b403ca5dbc2f61696b2925fbb`. RustXNG is a separate AGPL-3.0-or-later project based on SearXNG's design. Its [license](vendor/rustxng/LICENSE) and [notices](vendor/rustxng/NOTICE) accompany the source. RustCrawl talks to it over its SearXNG-compatible HTTP JSON API.
