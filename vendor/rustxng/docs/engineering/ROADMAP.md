# RustXNG Roadmap — v1.0.0

> Open Search Infrastructure for AI Agents

## 1. ビジョン

RustXNGを単なるSearXNGのRust移植にとどめず、独自の検索技術、ネイティブ索引、クローラー、コンテンツ抽出、根拠管理、AIエージェント向けインターフェースを統合した、独立したオープンソース検索インフラへ発展させる。

LLMや特定の外部検索サービスを必須とせず、低リソース環境でも動作し、性能・検索品質・安全性・信頼性を再現可能な検証によって証明する。

## 2. 基準点と進捗管理

基準日は 2026-11-25。監査の起点は `main` の `2f70206`。
公開済みの `v0.32.0` からこのコミットまでに、24 コミットで 121 ファイルが変わった（+28,287 行、−786 行）。
この差分の監査、テスト、Clippy、依存関係監査、6 種の fuzz ハーネスの実行、`v0.40.0` のリリース情報の照合を行った。
基準コミットで判明した問題と検証結果は [CURRENT_STATE.md](CURRENT_STATE.md) に記載する。

- `[x]` は実装済み、または確認を実施した項目。検証で判明した問題も記録する。
- `[ ]` は完了条件が残っている項目。v0.50.0 以降の注記は、各項目の出発点となる既存実装を示す。

## 3. マイルストーン一覧

| バージョン | テーマ | 主な成果 | 状態 |
| --- | --- | --- | --- |
| `v0.32.0` | Existing Release | メタ検索基盤 | リリース済み |
| `v0.40.0` | Foundation | 既存機能の完成・内部基盤の成熟化 | リリース済み |
| `v0.40.1` | Foundation Patch | 抽出・プライバシー・MCP保護・韓国語索引・文書整合 | リリース済み |
| `v0.50.0` | Search Intelligence | 独自ルーティング・ランキング・検索意図理解 | 実装済み（未リリース） |
| `v0.60.0` | Independent Search | クローラー・ネイティブ索引・ハイブリッド検索 | 計画 |
| `v0.70.0` | Agent Infrastructure | AI向けAPI・MCP・根拠管理 | 計画 |
| `v0.80.0` | Performance & Quality | 性能・検索品質の実証 | 計画 |
| `v0.90.0` | Production Ready | セキュリティ・耐障害性・運用・配布 | 計画 |
| `v0.95.0` | Stability | 仕様確定・互換性保証・機能凍結 | 計画 |
| `v1.0.0-rc` | Release Candidate | 最終監査・第三者検証 | 計画 |
| `v1.0.0` | Stable Release | 独立した検索インフラとして正式公開 | 計画 |

バージョン番号は日程ではなく到達条件を表す。必要に応じて中間リリースや修正リリースを追加する。

---

## 4. v0.40.0 — Foundation

**目標:** 既存機能の完成、内部基盤の成熟化、現在の未リリース変更の品質保証。

原則として大規模な新機能の追加は行わず、現在の実装を完成させる。

### 4.1 実装・整備済み

- [x] `/search`
- [x] `/scrape`（Markdown、リンク、構造化レコード、本文、fingerprint、最大16 URLのバッチ）
- [x] `/crawl`（robots.txt、nofollow、同一オリジン、include/exclude、時間上限）
- [x] `/map`（sitemap・シードリンク）
- [x] `/extract`（JSON-LD・定義リスト・表の構造化抽出）
- [x] Streamable HTTP MCP（既定無効、ホスト制限、構成時の Bearer 認証）
- [x] Tantivyローカル索引
- [x] 差分インデックス更新（`--since`）
- [x] 削除同期（`--prune-missing`）
- [x] 定期クロール計画と失敗バックオフ
- [x] 複数エンジン一致ランキング・検索語被覆
- [x] AMP・印刷URL正規化と近接重複排除
- [x] 検索結果の来歴管理・代表結果の全フィールド整合性
- [x] サーキットブレーカー
- [x] CAPTCHA系suspendの指数バックオフ
- [x] 十分な検索結果が揃った後の早期打ち切り（`search.early_stop_grace`）
- [x] APIレート制限の分離
- [x] `--check-engines`
- [x] 日本語・韓国語・英語60問の多言語ベンチマーク
- [x] ハングル検出による韓国語自動判定
- [x] 外部接続17経路のSSRF監査表
- [x] 6種類のFuzzハーネス
- [x] 可観測性の強化（`/stats`、`/metrics`、`--check-config`）
- [x] ローカル索引のセマンティックスコアの統合スコア反映

### 4.2 残タスク

- [x] `cargo test --locked --all-targets` を実行した。`2f70206` で残っていた重複テスト 2 件と JSON 変換テストの引数不足 4 件、MCP `scrape_page` の出力スキーマ欠落を修正し、全 22 スイート（1,422 passed / 5 ignored / 0 failed）と `--no-default-features` 検査、Python 86 テストがすべて通過した。
- [x] `cargo fmt --all --check` と `cargo clippy --locked --all-targets -- -D warnings` を実行し、警告・エラー 0 件を確認した。
- [x] 依存関係を監査した。`cookie`（`0.18.3`、RUSTSEC-2026-0594）と `url`（`2.5.9`、RUSTSEC-2026-0592）を更新し、`cargo deny --locked check`（advisories / bans / licenses / sources）と `tools/check_audit.py` が脆弱性 0 件で通過することを確認した。
- [x] 6 種の fuzz ハーネスを実行し、`resp_reply` で検出された非 ASCII 先頭バイト（`0xd7 0xa0 0x0a`）の文字境界 panic を `src/engines/valkey_server.rs` と `src/cache.rs` の両方で修正・回帰テスト化した。再現条件と結果は [CURRENT_STATE.md](CURRENT_STATE.md) を参照。
- [x] `v0.32.0..2f70206` の全差分を独立監査し、未参照の `title_dice` の削除、`/crawl` リダイレクト時の `Url::origin()` 呼び出し前の `is_fetchable` 検証、`search.early_stop_grace` の起動時検証、`rustxng-index --prune-missing` の取得失敗時スキップと `--dry-run` の読み取り専用化を修正した。
- [x] API・OpenAPI・MCP・文書・プロバイダー台帳を照合し、`/stats/errors` の OpenAPI 定義追加、`scrape_page` の MCP `outputSchema` 追加、`docs/providers.csv` の再生成を行い、整合テストがすべて通過することを確認した。
- [x] `/scrape` と `/crawl` の件数・同時実行数・期限、早期打ち切り時のキャンセル、索引の削除同期の失敗時動作を検証した。
- [x] `--check-engines` を standard で実行した（35 件中 29 件 ok、2 件 blocked、1 件 timeout、1 件 needs_config、2 件 empty）。詳細は [CURRENT_STATE.md](CURRENT_STATE.md) に記載する。
- [x] `CURRENT_STATE.md`、`CHANGELOG.md`、`Cargo.toml`、`Cargo.lock`、`docs/openapi.yaml`、`.release-please-manifest.json`、3 言語 README のインストール例を `0.40.0` に統一し、`tools/release_tools.py validate --tag v0.40.0` と `notes --tag v0.40.0` の成功を確認した。
- [x] 取り込み済みの不要ローカルブランチ（`pr-139`〜`pr-156`、`fix/merge-provenance`、`forktest2`、`t3/*`）と `prunable` worktree を確認・整理した。
- [x] 2026-11-25 に GitHub を確認した。`v0.33.0` のリリース下書きと該当 PR は表示されなかった。
- [ ] GitHub Actions で統合コミットの全ターゲットのテスト、Clippy、依存関係ポリシー、パッケージとマニフェストのバージョン一致、リリース成果物を検証する。
- [ ] GitHub に依存しない CI と配布を実行して確認する。ローカルでは `tools/release_tools.py` でリリースノート生成と成果物検証を行え、`rustxng-infra` には GitLab ミラーと restic バックアップの実装がある。

**完了条件:** 既存機能について重大な既知の不具合・未対処の重大な脆弱性がなく、最新HEADに対する再現可能な検証結果とリリース成果物が存在すること。

---

## 5. v0.50.0 — Search Intelligence

**目標:** RustXNG独自の検索技術を確立する。

### 5.1 Adaptive Search Routing

`src/engine/state.rs` が検索元ごとの失敗率・連続失敗・休止・サーキット状態・`latency_ewma`・相対品質 `relative_quality` を管理し、`src/aggregator.rs` が健全性順並べ替え、言語・意図優先、段階実行・境界付き並列実行、動的タイムアウト、フォールバック、統合重み調整を行う。

- [x] クエリに応じた検索エンジンの自動選択（`site_routes` による名指し専門検索元ルーティング、`is_applicable` 判定、`site_scoped_retry`、`rank_engines_by_health`）
- [x] 言語・カテゴリ・検索意図によるルーティング（`prefers_language_support` と `SearchIntent` による健全性同点時の優先順位付け、カテゴリ選択）
- [x] エンジン成功率の学習（`routing_score` におけるローリング失敗率 `failure_ratio`、連続失敗数、サーキット状態の反映）
- [x] レイテンシの動的評価（`latency_ewma` の EWMA 更新、タイムアウト時の 0 リセットによる再学習、`routing_score` での反映）
- [x] 検索品質に基づくエンジン重み付け（`weight_by_quality` / `observe_quality` による `relevance_score` 相対差 EWMA と `[0.9, 1.1]` 範囲内の統合重み調整）
- [x] 不要な検索リクエストの削減（`run_staged` 段階打ち切り、`run_parallel_bounded` の `early_stop_grace`、`is_applicable` 除外、`empty_result_limit` 休止）
- [x] 動的タイムアウト（`adaptive_engine_budget` による `latency_ewma * 2.0` の `[500ms, engine.timeout]` クランプと検索期限上限）
- [x] 障害発生時の自動フォールバック（`rank_engines` が劣化・休止・サーキット開放エンジンを除外せず後尾に残し、一次失敗・不足時に段階実行等でフォールバック）

### 5.2 Query Understanding

`src/query.rs` の `QueryUnderstanding::analyze` と `ranking_hints` が、外部検索語を書き換えずにローカルの意図分類・鮮度判定・語重み付け・有界概念展開・副質問分解を行う。

- [x] クエリ分類（`SearchIntent` 5 区分、`Freshness` 3 区分、文字種に基づく言語判定）
- [x] 検索意図の推定（語彙スコアによる `News` / `CodeTechnical` / `Factual` / `Navigational` / `Informational` 分類）
- [x] 多言語クエリ解析（日・英・韓のストップワード、CJK バイグラム、多言語の意図・鮮度・概念辞書・質問分解）
- [x] クエリ正規化（空白正規化、前後句読点トリム、引用符フレーズおよびコード・ドメイン内記号の保持）
- [x] クエリ展開（`ranking_hints` によるローカル採点限定の有界対訳概念展開：10 概念グループ・最大 4 概念・境界一致・演算子やコードクエリ時は停止）
- [x] 複雑な質問の分解（`subquestions` による 2〜4 節の疑問分解・共有主語除去と、`text_match` での最小被覆 `balance` 加点）
- [x] 検索語の重要度推定（`term_weight` による `0.0..=1.0` 重み付けと `important_terms(0.7)` による `focus` 抽出）
- [x] 時事性・鮮度要求の判定（西暦年・相対年・日英韓の新着語句による `Freshness::Recent` / `Year` 判定と採点重み倍化）
- [x] エンティティ抽出（大文字語・数値・ドメイン/URL・コード識別子・引用フレーズを `entities` に重複除去抽出）
- [x] LLM非依存のクエリ理解（外部モデルやネットワークを使わない語彙・規則ベースの解析）

### 5.3 Advanced Ranking

`src/results/rank.rs` と `src/results/mod.rs`、`src/aggregator.rs` が候補スコアリングと重複排除・統合を行う。ローカル索引の BM25 と意味スコアの合成は `localindex.rs` と `aggregator.rs` を参照。

- [x] BM25ベースの関連度評価（本番のローカル索引 `localindex.rs` で Tantivy BM25 を使用。外部 Web メタ検索結果全体のグローバル BM25 採点は未実装）
- [x] RRFなどのランキング統合方式の比較（`examples/fusion_lab.rs` と `bench/local-retrieval/fusion-lab/` で既存方式・RRF・正規化和・多様性を比較し、`results/rank.rs` の `agreement` に `normalized_rrf` を導入）
- [x] セマンティックスコアとの統合（`blend_index_hits` / `semantic_weights` および任意設定の `rerank_by_embedding` によるコサイン類似度統合）
- [x] 情報の鮮度評価（`freshness` による 30 日半減期減衰、`text_match` 乗算、`Freshness::Recent` 時の重み倍化）
- [x] 情報源の品質評価（`authority` による正規サイト優遇とミラー降格、エンジン重み、および `weight_by_quality` による相対品質重み調整）
- [x] コンテンツ品質評価（`quality::inspect` による偽装応答除外と `relevance` のパス深さ・スニペット採点を実装。ページ本文単位の一般品質評価は未実装）
- [x] 検索結果の多様性確保（ローカル索引の `cap_per_host` と `order_results` のカテゴリグルーピングを実装。一般 Web 結果全体のドメイン多様性再配列は未採用）
- [x] SEOスパム対策（`spam_penalty` によるタイトル・スニペット・ドメイン内の連続語詰め込み減点、ミラー降格、近接重複・転載統合）
- [x] 言語別ランキング最適化（`page_language_adjustment`・`wikipedia_language_penalty`・`prefers_language_support`・CJK バイグラム・多言語概念展開）
- [x] ランキング根拠の説明可能性（公開 Rust コールバック `close_with_explanations` と `ScoreBreakdown` を実装。HTTP JSON / MCP 出力への根拠付与は未実装で、公開コールバックはクエリ理解情報を使用しない）

### 5.4 目標検索パイプライン

```mermaid
flowchart TD
    Q[Search Query] --> U[Query Understanding]
    U --> R[Adaptive Search Routing]
    R --> E[External Search Engines]
    R --> L[Local Index]
    R --> S[Semantic Search]
    E --> H[Hybrid Ranking & Deduplication]
    L --> H
    S --> H
    H --> O[Search Results + Evidence]
```

これは目標構成であり、各アルゴリズムの採用は評価結果に基づいて決定する。RRFなど特定の方式の採用を目的にしない。

**完了条件:** `v0.40.0` と比較し、固定評価データセット上で検索品質または検索効率の改善を証明する。品質と性能の退行も同時に測定する。

---

## 6. v0.60.0 — Independent Search

**目標:** 外部検索エンジンへの依存を減らし、独立した検索機能を実用化する。

### 6.1 Native Crawler

v0.40.0 の `rustxng-index` は robots.txt と nofollow を扱い、サイトマップ探索とホストごとの取得間隔を設定できる。`localindex/schedule.rs` はサイトごとの実行状態と失敗時のバックオフを保存する。

- [ ] 永続的なクローラーフロンティア
- [ ] クロールキューの優先度管理
- [ ] ドメイン単位の同時接続制限
- [ ] robots.txt・nofollowの遵守
- [ ] Sitemapの自動探索
- [ ] クロール失敗時の再試行
- [ ] ページ更新頻度の推定
- [ ] 再クロール間隔の自動調整
- [ ] コンテンツ変更検知
- [ ] クロール中断・再開
- [ ] ストレージ使用量の制御

### 6.2 Native Search Index

v0.40.0 の `localindex.rs` では Tantivy の索引に CJK の文字バイグラムを使う。スキーマはバージョン 3 で、古い形式の場合は再作成を案内する。

- [ ] Tantivy索引の高度化
- [ ] 日本語・韓国語のトークナイザー最適化
- [ ] 全文検索品質の改善
- [ ] ベクトル検索との統合
- [ ] インデックス圧縮
- [ ] インデックスの整合性検証
- [ ] スキーママイグレーション
- [ ] オンライン索引更新
- [ ] バックアップ・復元
- [ ] 大規模ドキュメント集合での検証

### 6.3 Hybrid Search

v0.40.0 はローカル索引と外部検索の結果を統合する。`clean` プロファイルではクローラーや Wikipedia ダンプで作成した索引だけを検索する。

- [ ] ローカル索引と外部検索の透過的統合
- [ ] ローカル優先検索モード
- [ ] 完全ローカル検索モード
- [ ] 外部検索フォールバック
- [ ] 外部検索とローカル検索の重複統合
- [ ] 検索結果の出典追跡

**完了条件:** 外部検索エンジンなしで、対象ドキュメント集合の収集・索引・検索・更新・削除・復旧が成立する。技術文書や特定ドメインなどで検索品質と運用性を実証する。

Google規模の独自Webインデックスはv1.0の必須要件にしない。

---

## 7. v0.70.0 — Agent Infrastructure

**目標:** AIエージェントに最適化された検索・情報取得基盤を完成させる。

### 7.1 Content Intelligence

v0.40.0 の `content.rs` は HTML の本文と Markdown を生成し、表とコードを保持してナビゲーションなどを除く。`fetch/pdf.rs` は PDF から本文を抽出し、`mcp/budget.rs` は MCP 出力のトークン予算を扱う。

- [ ] HTML本文抽出の高度化
- [ ] Markdown変換品質の向上
- [ ] テーブル構造の保持
- [ ] コードブロックの保持
- [ ] PDF・各種文書の取得と解析
- [ ] ナビゲーション・広告・不要要素の除去
- [ ] コンテンツの意味的な分割
- [ ] トークン予算に応じた出力
- [ ] コンテンツキャッシュの最適化

### 7.2 Evidence Grounding

v0.40.0 の検索結果には統合前の出典（`merged_sources`）があり、MCP の `read_page` では本文中の関連箇所を取得できる。

- [ ] 段落単位の出典管理
- [ ] 引用箇所の特定
- [ ] 引用と原文の整合性検証
- [ ] 情報源の独立性評価
- [ ] 複数情報源の比較
- [ ] 情報の矛盾検出
- [ ] 公開日・取得日時・更新日時の管理
- [ ] 根拠付き検索結果の構造化出力

### 7.3 Research API

v0.40.0 の `deep_research.rs` は複数クエリの検索と元の質問へのフォールバックを扱う。`crawl_api.rs` はページ数と探索深度、期限を制限し、収集済みの結果を返す。

- [ ] 複数クエリの統合検索
- [ ] 段階的な情報探索
- [ ] Search・Scrape・Crawl・Map・Extractの統合
- [ ] 探索深度の制御
- [ ] 時間・トークン・リクエスト予算の制御
- [ ] 処理キャンセル
- [ ] 部分結果の返却
- [ ] ストリーミング対応

### 7.4 エコシステム

v0.40.0 は MCP の stdio と Streamable HTTP、および OpenAPI 定義を提供する。

- [ ] MCP相互運用性テスト
- [ ] Python SDK
- [ ] TypeScript SDK
- [ ] Rustクライアント
- [ ] OpenAPIからのクライアント生成
- [ ] AIエージェント向け統合例
- [ ] LLM非依存モードの維持

**完了条件:** 外部のAIエージェントから検索・本文取得・根拠参照が一貫したAPIで利用でき、出典の追跡、予算制限、部分失敗からの復旧が検証されていること。

---

## 8. v0.80.0 — Performance & Quality

**目標:** 性能と検索品質を客観的に証明する。

### 8.1 パフォーマンス最適化

v0.40.0 には HTTP 接続の再利用、キャッシュ、十分な検索結果が揃った後の早期打ち切りがある。

- [ ] CPUプロファイリング
- [ ] メモリプロファイリング
- [ ] 不要なメモリコピー・cloneの削減
- [ ] 非同期処理の最適化
- [ ] HTTP接続プールの最適化
- [ ] キャッシュ戦略の改善
- [ ] ロック競合の削減
- [ ] 高並列リクエストへの対応
- [ ] バイナリサイズの最適化
- [ ] 低スペック環境での動作検証

### 8.2 ベンチマーク

`tools/bench_latency.py` は検索全体と検索元ごとの p50・p95 を計測する。`tools/eval_quality.py` は言語別に検索のヒット率などを集計し、`tools/eval_local_index.py` はローカル索引を評価する。固定データで再現できるランキング評価は [RANKING-QUALITY.md](../RANKING-QUALITY.md) を参照。

| 評価項目 | 測定指標 |
| --- | --- |
| 応答速度 | p50・p95・p99レイテンシ |
| 処理能力 | RPS・同時接続数 |
| メモリ | RSS・ピーク使用量 |
| CPU | リクエストあたりの消費量 |
| ランキング品質 | nDCG@10 |
| 上位結果の精度 | MRR・Precision@10 |
| 検索網羅性 | Recall@10 |
| 重複排除 | Precision・Recall |
| 本文抽出 | 本文保持率・ノイズ率 |
| AI利用効率 | トークン消費量 |
| 安定性 | エラー率・タイムアウト率 |
| 引用品質 | 出典正確性 |
| 多言語検索 | 日本語・英語・韓国語別の評価 |

### 8.3 競合比較

| 比較対象 | 比較範囲 |
| --- | --- |
| SearXNG | メタ検索・性能・検索品質 |
| Firecrawl | 本文抽出・クロール |
| Tavily | AI向け検索・情報抽出 |
| Exa | 検索品質・関連性 |
| Meilisearch | ローカル検索・索引 |
| Brave Search API | 検索結果の品質 |

- [ ] 同等機能・同等条件で比較する。
- [ ] 評価データ、実行環境、設定、測定スクリプト、測定日時を記録する。
- [ ] 外部APIの制限やネットワーク条件、索引コーパスの違いを明示する。
- [ ] ライブ検索と固定データによる再現可能な評価を分離する。
- [ ] 改善効果がない変更や性能退行を特定する。
- [ ] 結果の不利な項目も含めて公開する。

すべての競合を全項目で上回る必要はない。比較できないものを単純な優劣として扱わない。

**完了条件:** 主要な性能・検索品質・リソース消費を再現可能に測定し、RustXNG固有の価値を客観的な結果で説明できること。合否の数値基準はベースライン取得後に決め、最終測定前に固定する。

---

## 9. v0.90.0 — Production Ready

**目標:** 本番環境で信頼して使用できる状態にする。

### 9.1 セキュリティ

v0.40.0 の `network.rs` と `fetch/direct.rs` には SSRF 対策と公開アドレスに絞る `PublicResolver` がある。`mcp_http.rs` はホスト制限と設定に応じた Bearer 認証を、`limiter.rs` は API のレート制限を扱う。既存の経路は [SSRF-MATRIX.md](SSRF-MATRIX.md) を参照。

- [ ] SSRF全経路の再監査
- [ ] DNS Rebinding対策の検証
- [ ] リダイレクト処理の監査
- [ ] DoS耐性
- [ ] メモリ枯渇対策
- [ ] 入力パーサーのFuzzing
- [ ] 認証・アクセス制御
- [ ] APIレート制限
- [ ] 機密情報のログ出力防止
- [ ] プロンプトインジェクション対策（取得コンテンツを信頼できないデータとして扱う）
- [ ] SBOM生成
- [ ] リリース成果物の署名
- [ ] サプライチェーンセキュリティ

### 9.2 信頼性

`main.rs` は Unix の SIGTERM を受けて新規受付を止め、`shutdown_grace` の範囲で実行中のリクエストの終了を待つ。

- [ ] 長時間連続稼働試験
- [ ] 高負荷耐久試験
- [ ] 障害注入テスト
- [ ] ネットワーク切断試験
- [ ] DNS障害試験
- [ ] 外部検索エンジン停止試験
- [ ] ディスク容量不足試験
- [ ] インデックス破損からの復旧
- [ ] Graceful Shutdown検証
- [ ] 設定変更時の安全性

### 9.3 デプロイ

リリースワークフローには Linux・Windows・macOS のバイナリ、コンテナイメージ、成果物とチェックサムを検証する手順がある。

- [ ] Linux x86_64
- [ ] Linux ARM64
- [ ] Windows
- [ ] macOS
- [ ] Docker・Podman
- [ ] Docker Compose
- [ ] systemd
- [ ] Kubernetes向け構成例
- [ ] リバースプロキシ構成例
- [ ] 自動ビルド・配布

各環境で実際に検証できた範囲をサポートマトリクスに明記する。

### 9.4 開発・配布・復旧基盤

- [ ] GitHubに依存しない開発体制
- [ ] GitLab・Forgejoとのミラーの健全性確認
- [ ] Git軽量同期（5分）、メタデータ差分同期（30分）、完全バックアップ（12時間）の運用検証
- [ ] バックアップからの実復元試験
- [ ] 独立したCI/CD
- [ ] 独立したリリース配布経路

`rustxng-infra` の GitLab ミラーと restic のバックアップ・復元を使い、GitHub が停止した場合の開発・復旧手順を検証する。v0.40.0 ではローカルのリリースツールも利用できる。

**完了条件:** 本番相当の環境で稼働・障害発生・復旧・アップグレード・配布を検証し、未対処の重大な既知の脆弱性がないこと。第三者が文書に従って導入できること。

---

## 10. v0.95.0 — Stability

**目標:** v1.0で保証する仕様を確定し、機能を凍結する。

v0.40.0 には [OpenAPI 定義](../openapi.yaml)、[MCP の出力仕様](../AGENT-OUTPUT.md)、[索引の運用手順](../LOCAL-INDEX.md)、[CONTRIBUTING.md](../../CONTRIBUTING.md)、[SECURITY.md](../../SECURITY.md) がある。これらを起点に互換性の保証範囲を決める。

- [ ] API仕様の凍結
- [ ] MCPツール仕様の凍結
- [ ] 設定ファイル仕様の凍結
- [ ] CLI仕様の凍結
- [ ] インデックス互換性ポリシー
- [ ] SemVer運用方針
- [ ] 非推奨機能の扱い
- [ ] 旧バージョンからの移行手段
- [ ] 開発者向けドキュメント
- [ ] 運用者向けドキュメント
- [ ] アーキテクチャ文書
- [ ] `CONTRIBUTING.md`
- [ ] `SECURITY.md`
- [ ] サポートポリシー
- [ ] ライセンス・依存関係ライセンス監査

**完了条件:** 公開仕様と互換性の保証範囲が文書化され、移行手順と互換性テストが成立していること。この段階以降は大規模な新機能追加を原則禁止する。

---

## 11. v1.0.0-rc — Release Candidate

**目標:** 最終検証と正式リリースの可否判定を行う。

- [ ] 全テストの再実行
- [ ] 複数の独立したAIによるコード監査
- [ ] 人間による重要箇所のレビュー
- [ ] 実機・VMでのマルチプラットフォーム検証
- [ ] セキュリティ最終監査
- [ ] パフォーマンス退行検証
- [ ] 検索品質退行検証
- [ ] 第三者による導入・実運用
- [ ] インストール・アップグレード・復元試験
- [ ] リリース成果物の再現性検証
- [ ] 既知の問題の公開

RC1、RC2、RC3と必要に応じて繰り返す。重大な問題が見つかった場合はリリースを延期し、修正後に該当する検証を再実行する。

**完了条件:** v1.0のリリース必須条件をすべて満たし、検証結果と残存リスクに基づく明示的なリリース判定が行われていること。

---

## 12. v1.0.0 — Stable Release

RustXNG 1.0 — Open Search Infrastructure for AI Agents

### 12.1 製品としての到達点

| 領域 | 役割 |
| --- | --- |
| Meta Search | 外部検索エンジンの統合 |
| Search Intelligence | 独自ルーティング・ランキング・検索意図理解 |
| Native Search | 独立した全文検索・ローカル索引 |
| Semantic Search | 意味ベースの検索 |
| Web Crawler | 独立した情報収集 |
| Content Intelligence | 本文抽出・構造化・トークン最適化 |
| Research Engine | 複数段階の情報探索 |
| Evidence Engine | 根拠・引用・来歴管理 |
| Agent Gateway | AIエージェント向けAPI・MCP |
| Production Infrastructure | 性能・安全性・耐障害性・安定した配布 |

### 12.2 リリース必須条件

- [ ] 重大な既知のバグがない。
- [ ] 未対処の重大な既知の脆弱性がない。
- [ ] 独自検索技術が実用水準に達している。
- [ ] LLMなしでも検索できる。
- [ ] 外部検索エンジンなしでもローカル検索できる。
- [ ] 公開API・MCP・CLI・設定仕様が安定している。
- [ ] 検索品質を実測で証明している。
- [ ] 性能を実測で証明している。
- [ ] 本番運用・障害復旧を検証している。
- [ ] 第三者による導入・利用・検証がある。
- [ ] GitHubが停止しても開発・配布・復旧が可能である。
- [ ] 継続的なOSS保守体制がある。

---

## 13. 開発全体を通じた原則

1. Rustネイティブを基本とする。
2. LLMへの強制依存を避ける。
3. 不必要な依存関係を増やさない。
4. 機能数より検索品質を優先する。
5. プライバシーを重視する。
6. 実装済みと検証済みを区別する。
7. AIによる監査だけで品質を保証したことにしない。
8. テスト件数を増やすこと自体を目的にしない。
9. 外部サービスや特定企業への依存を最小化する。
10. OSSとして持続可能な構造を維持する。
11. 実測で価値を証明できない機能は削除または延期する。
12. 期限やバージョン番号のために品質基準を下げない。

### 13.1 各マイルストーン共通の完了手順

- [ ] 最新コードとロードマップの差分を確認する。
- [ ] 実装・単体テスト・統合テスト・ドキュメントを整合させる。
- [ ] セキュリティと性能・検索品質の退行を検証する。
- [ ] 独立レビューの指摘を修正する。
- [ ] 検証対象コミット、コマンド、結果、未検証事項を記録する。
- [ ] 完了条件を満たしたことを確認してからリリースする。

### 13.2 スコープ管理

- Google規模の独自Webインデックスはv1.0の必須要件にしない。
- すべての競合に対する全項目での勝利を必須にしない。
- ベクトル検索、SDK、競合比較の範囲、対応プラットフォーム、v0.95.0の独立マイルストーンは改訂計画で追加された提案であり、実測・工数・ユーザー需要に応じて確定する。
- 製品の中核価値に寄与しない機能はv1.1以降へ延期する。延期項目・理由・影響を明記する。

## 14. 直近の実行順序

1. 監査修正を統合したコミットでテストと依存関係監査を再実行し、リリースのバージョン検証を行う。
2. GitHub Actions でリリース成果物を確認し、GitHub に依存しない CI・配布経路を検証する。
3. v0.40.0 の完了条件を満たした時点で公開する。
4. v0.50.0 以降は各マイルストーンの到達条件を順次満たす。

---

**最終目標:** SearXNGの代替にとどまらず、独自の検索技術と実証された品質を持つ、独立したオープンソース検索インフラとしてRustXNGを確立する。
