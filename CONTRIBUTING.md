# Contributing

Use the Rust toolchain selected by [rust-toolchain.toml](rust-toolchain.toml). Run the checks from the workspace root.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

An isolated Redis is required for the queue integration suite. Set `REDIS_URL` to that instance before running `cargo test -p firecrawl-queue --features integration --locked integration`. The [CI workflow](.github/workflows/ci.yml) also defines the Docker builds and scrape smoke test.

For a change in extraction, include an input fixture, its expected output, and the API behavior it affects. For a claimed speedup, record the versions, workload, successful results, and timing. Use the [paired test procedure](docs/BENCHMARKS.md) when comparing with upstream. Update the [source map](scripts/audit/source-map.tsv) when a contribution changes port coverage.

Keep local environment files, build artifacts, and infrastructure credentials out of commits. Refer to [upstream attribution](NOTICE.md) when working on inherited code.
