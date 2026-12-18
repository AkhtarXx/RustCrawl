# Staged routing across releases

Across the equally weighted fixture, engine calls fell from 162 to 153
and first-place hits rose from 72 to 78 out of 108 searches. Misleading
signals cost nine extra calls in sparse searches and lost all six previous
hits in dense searches. The aggregate depends on the mix of queries.

Each cell shows the `v0.40.0` (`d77aa82`) and `v0.40.1` (`a7968c9`)
baseline (both revisions produce identical counts) followed by the candidate
revision containing this document. Each group contains 18 searches per
condition.

| Intent signal | Sparse calls | Sparse hits@1 | Dense calls | Dense hits@1 |
| --- | ---: | ---: | ---: | ---: |
| Neutral | 36 → 36 | 18 → 18 | 18 → 18 | 6 → 6 |
| Matching | 36 → 18 | 18 → 18 | 18 → 18 | 6 → 18 |
| Misleading | 36 → 45 | 18 → 18 | 18 → 18 | 6 → 0 |
| Total | 108 → 99 | 54 → 54 | 54 → 54 | 18 → 24 |

## Method

The [integration test](../../../tests/routing_efficiency.rs) calls
`Searcher::search` with `SearchStrategy::Staged`, tier size 1 and target 1.
Each trial starts with a fresh searcher, empty health history and three
offline engines. All three are eligible for general search. Each also has one
specialty (code, news or science). Local indexes, official-site lookup and
site-scoped retries are disabled.

Each group has three fixed queries (one each in English, Japanese and Korean)
and one gold URL per specialty. The gold source is assigned by the fixture.
For example, the Rust release query has its answer on the code source even
though “latest” signals news. Every query runs in all six registry orders
under both conditions, giving 108 searches per revision.

- **Sparse**. Only the gold engine returns an item. The other two return
  empty lists, so a poor first choice costs extra calls.
- **Dense**. Every engine returns one item. An incorrect first choice can
  stop search before the gold URL is seen.

Requests count actual calls to `search_offline`. A hit means the first URL
in the final response equals the assigned gold URL. The fixture tests
source selection with synthetic coverage. It cannot estimate real query
frequencies, warm-engine behavior, network latency or live relevance.

## Reproduce

Run from the repository root with locked dependencies cached locally.
Use a fresh temporary directory per archived revision (`v0.40.0`, `v0.40.1`,
and `HEAD` for the revision containing this document) with the same test file.

```sh
set -eu
export CARGO_NET_OFFLINE=true
for rev in v0.40.0 v0.40.1 HEAD; do
    dir=$(mktemp -d)
    git archive "$rev" | tar -x -C "$dir"
    cp tests/routing_efficiency.rs "$dir/tests/"
    (cd "$dir" && CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked -j2 --test routing_efficiency -- --nocapture)
    rm -rf "$dir"
done
```
