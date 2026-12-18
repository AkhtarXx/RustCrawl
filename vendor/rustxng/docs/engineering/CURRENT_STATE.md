# CURRENT_STATE — RustXNG

基準日 2026-11-25。リリース対象は `rustxng 0.40.1`、直近の起点は `main` の `a4456f0` です。

## 何であるか

RustXNG はセルフホスト型のメタ検索エンジンです。外部プロバイダーとローカルの Tantivy 索引の結果を統合し、HTTP API と MCP で検索結果やページ本文を提供します。ローカル索引には、選択したサイトと Wikipedia ダンプを取り込めます。

## 構成

| 項目 | 値 | 確認方法 |
| --- | --- | --- |
| パッケージ | `rustxng 0.40.1`、edition 2024、MSRV 1.89 | リリース対象の `Cargo.toml` |
| バイナリ | `rustxng`、`rustxng-index`、`rustxng-wikidump` | `Cargo.toml`、`src/bin/` |
| エンジン実装 | `src/engines/` の Rust ファイル 228 件 | `git ls-files 'src/engines/*.rs'` |
| エンジン設定 | `settings.toml` の 273 エントリ（有効 35、無効 238） | TOML の `engines` 配列、[提供元台帳](../PROVIDERS.md) |
| 起動時に登録したエンジン | standard 35、full 40、clean 0 | `--check-config`、追加の API キーなし |
| CI | ci、security、docker、release、nightly-bench | `.github/workflows/` |

### HTTP と MCP

| 用途 | エンドポイント |
| --- | --- |
| 検索・補完 | `/search`、`/autocompleter` |
| 稼働確認・監視 | `/healthz`、`/readyz`、`/stats`、`/stats/errors`、`/metrics` |
| 調査・ページ取得 | `/research`、`/map`、`/extract`、`/scrape`、`/crawl` |
| MCP | `/mcp`（Streamable HTTP、既定無効） |
| メディア | `/image_proxy`、`/favicon_proxy` |

MCP ツールは `search`、`read_page`、`scrape_page` の 3 件で、stdio と Streamable HTTP の両方に対応します。HTTP の詳細は [OpenAPI 定義](../openapi.yaml) と [コンテンツ取得 API](../CONTENT-API.md)、MCP の出力は [エージェント向け出力仕様](../AGENT-OUTPUT.md) を参照してください。

### 検索プロファイル

- `standard` は既定のプロファイルです。文書化された API、RSS、JSON を使う 35 件を有効にします。
- `full` は HTML を取得する検索元も有効にします。従量課金の Exa は API キーを設定すると追加で登録されます。
- `clean` は `use_default_settings = false` で、ローカル索引と Wikipedia ダンプ索引を検索します。

外部検索元の利用条件と台帳の確認方法は [PROVIDERS.md](../PROVIDERS.md) に記載しています。

## 検証（2026-11-25）

| 検証 | 結果 |
| --- | --- |
| `cargo test --locked --all-targets` と `cargo clippy --locked --all-targets -- -D warnings` | Issue #154・`/image_proxy`・`/mcp`・韓国語索引などの回帰テストを追加し、22 スイート 1,433 件成功・5 件 ignored・失敗 0 件、Clippy 警告 0 件 |
| `cargo check --locked --all-targets --no-default-features` | 成功 |
| `cargo fmt --all --check` | 成功 |
| `python3 -m unittest discover -s tools -p 'test_*.py'` | 86 件成功（`test_release_tools.py`、`test_openapi.py` 含む） |
| `cargo deny --locked check`、`cargo audit --json`、`tools/check_audit.py` | `cookie 0.18.3` と `url 2.5.9` への更新後、advisories / bans / licenses / sources すべて ok（脆弱性 0 件、`chrono` の期限付き保守終了勧告 1 件のみ） |
| リリースのバージョン | `Cargo.toml`、`Cargo.lock`、`docs/openapi.yaml`、`.release-please-manifest.json`、`CHANGELOG.md` が `0.40.1` で一致（`tools/release_tools.py validate/notes --tag v0.40.1` 成功） |
| Fuzz ハーネス | `resp_reply` で検出した非 ASCII 先頭バイト（`0xd7 0xa0 0x0a`）の文字境界スライス panic を修正後、6 種すべてで再現入力・スモーク実行ともに異常終了 0 件 |
| `--check-config` | standard 35、full 40、clean 0 |
| オフラインの導入スモークテスト | ポートを CLI または環境変数で指定する 2 ケースが成功。既定ポートは使用中のため確認できず |

Fuzz ハーネスの対象とビルド方法は [fuzz/README.md](../../fuzz/README.md) を参照してください。スモーク検証では、各バイナリに `-runs=1000 -max_len=4096 -rss_limit_mb=2048` を渡しました。カバレッジ誘導には nightly ビルドが必要です。

`--check-engines --profile standard` を 2 回実行し、35 件中 27 件と 29 件が成功しました。初回はブロック 3 件（artic、openverse、semantic scholar）、タイムアウト 2 件（europepmc、repology）、設定待ち 1 件（open_meteo）、結果が空の検索元 2 件（wikipedia any words、wikipedia entities）でした。2 回目はタイムアウトが 0 件でした。

## 参照

- マイルストーンと到達条件は [ROADMAP.md](ROADMAP.md)。
- ライブ測定は [多言語ベンチマーク](../BENCHMARK-MULTILINGUAL.md)、オフラインの回帰測定は [ランキング品質](../RANKING-QUALITY.md)。
- これまでの検証記録は [最終監査](final-audit/TEST-RESULTS.md)、公開の手順は [RELEASING.md](../RELEASING.md)。
