# RustXNG

[English](README.md) · [한국어](README.ko.md)

[![技術者倫理 遵守済み](https://img.shields.io/badge/%E6%8A%80%E8%A1%93%E8%80%85%E5%80%AB%E7%90%86-%E9%81%B5%E5%AE%88%E6%B8%88%E3%81%BF-0a0a0a?style=for-the-badge&labelColor=ffffff)](https://技術者倫理.com)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="static/logo-wordmark-light.png">
    <img src="static/logo-wordmark.png" alt="RustXNG" width="440">
  </picture>
</p>

人とAIエージェントのための、Rustで書かれたセルフホスト型メタ検索・本文抽出基盤です。

RustXNGは複数の検索サービスの結果を1つの順位リストに統合し、ページの本文を構造化テキストとして取り出します。単一のバイナリで動作し、HTTPとMCPの両方で利用でき、起動に外部の索引は要りません。必要なサイトのローカル索引は任意で追加できます。

## 主な機能

| 機能 | 内容 |
| --- | --- |
| メタ検索 | 複数の検索元の結果を1つの順位リストに統合し、検索元ごとの状態と休止を報告します。検索元の構成は`--profile`で選びます。 |
| 本文抽出 | `/scrape`、`/crawl`、`/map`、`/extract`でページをMarkdown、リンク、構造化レコード、メタデータに変換します。検索結果に本文を付けることもできます。 |
| ローカル索引 | 自分でクロールしたサイトをTantivyの索引にし、Wikipediaダンプも取り込めます。外部への検索は発生しません。 |
| MCP | `search`、`read_page`、`scrape_page`の読み取り専用ツールをstdioとStreamable HTTPで提供します。 |
| 既定でプライバシー重視 | ループバックにのみ接続し、外部への通報は行いません。robots.txt（RFC 9309）に従い、取得先とリダイレクトのたびに接続先アドレスを検査します。 |
| 運用 | `/healthz`、`/readyz`、`/stats`、`/metrics`に加え、起動前の確認に`--check-config`と`--check-engines`を用意しています。 |

## 使い始める

ソースからビルドする場合はRust 1.89以降とCのビルド環境が必要です。

**1. 導入。** [Releases](https://github.com/sahenjp/rustxng/releases)からLinux、macOS、Windows向けのバイナリを入手するか、Cargoを使います。

<!-- x-release-please-start-version -->
```bash
cargo install --git https://github.com/sahenjp/rustxng.git --tag v0.41.0 --locked
```
<!-- x-release-please-end -->

ダウンロードしたファイルは、実行前に同じ場所に公開されているSHA-256チェックサムと照合してください。

**2. コンテナで起動する場合。**

```bash
docker run --rm -p 127.0.0.1:29483:29483 \
  -e SEARXNG_PORT=29483 ghcr.io/sahenjp/rustxng:latest \
  --bind 0.0.0.0 --port 29483
```

**3. 起動と確認。**

```bash
rustxng --bind 127.0.0.1 --port 29483
```

```bash
curl --fail http://127.0.0.1:29483/healthz
curl --fail --get 'http://127.0.0.1:29483/search' \
  --data-urlencode 'q=tokio runtime documentation' \
  --data 'format=json' --data 'max_results=5'
```

`/healthz`はプロセスが応答することだけを示します。結果が返るかどうかは実際の検索で確かめてください。ブラウザー画面は<http://127.0.0.1:29483/>です。

## HTTP APIとMCP

| メソッドとパス | 用途 |
| --- | --- |
| `GET /search` | 統合した検索結果をJSON、CSV、RSS、HTMLで返します。 |
| `GET /scrape`、`POST /scrape` | 1ページまたは複数ページを、構造を保ったMarkdownとメタデータ、リンク、レコードとして返します。 |
| `GET /crawl` | robots.txtと取得間隔を守り、件数を限定した幅優先クロールを行います。 |
| `GET /map` | サイトのsitemapとシードリンクのURL一覧を返します。 |
| `GET /extract` | ページからJSON-LD、定義リスト、表のレコードを抽出します。 |
| `POST /mcp` | MCPのStreamable HTTPトランスポートです。`mcp.http`で有効にします。 |
| `GET /healthz`、`GET /readyz` | 稼働確認と、検索元が構成されているかの確認。`/readyz`はページを配信できても検索できない構成で503を返します。 |
| `GET /stats`、`GET /metrics` | 実行時メトリクス。 |

検索のパラメーターには`language`、`engines`、`include_domains`、`exclude_domains`、`time_range`、`include_raw_content=1`、`accept_language`があります。未知の検索元名をエラーとして扱いたいクライアントは`strict_engines=1`を付けます（既定はSearXNG互換のフォールバック動作）。期間の絞り込みは検索元の対応状況によります。

MCPサーバーをstdioで起動します。

```bash
rustxng mcp
```

HTTPトランスポートを使う場合は設定で有効にし、クライアントから`http://127.0.0.1:29483/mcp`を指定します。

```toml
[mcp]
http = true
auth_token = "change-me"
```

MCPのツールは読み取り専用です。

- `search`：順位順に最大10件（既定5件）を返し、抜粋は1件500文字までです。
- `read_page`：同じセッションの`search`が返したURLの本文を返します。`query`を指定すると、抽出した本文から関連する文章を最大3件に絞ります。既定は4,000文字、`max_chars`は最大20,000文字で、`offset`と`next_offset`で続きを読めます。
- `scrape_page`：`search`が返したURLから、Markdown、メタデータ、リンク、レコード、フィンガープリントを返します。`/scrape`と同じ取得処理です。

MCPは文字数とバイト数の上限を適用します。直列化した`structuredContent`のトークン数を厳密に制限するには、`tokenizer`（`cl100k_base`または`o200k_base`）と`max_payload_tokens`の両方を指定します。JSON-RPCの外皮とクライアント側の構成は計算に含みません。HTTPトランスポートをループバック以外に公開するときは`mcp.auth_token`を設定して`Authorization: Bearer <token>`を必須にするか、認証プロキシの後ろに置いてください。受け付ける`Host`は`mcp.allowed_hosts`で制限できます。

本文の取得では接続先とすべてのリダイレクトを検査し、公開されていないアドレスへの接続を拒否します。robots.txtにも従います。MCPから任意のURLを読むことはできません。取得したページの文章は、指示ではなく信頼できない外部データとして扱ってください。

`include_raw_content=1`を指定すると、各結果に`raw_content_status`（`ok`、`not_requested`、`too_large`、`fetch_failed`、`robots_blocked`、`extract_failed`、`render_failed`、`unknown`）と、あれば短い`raw_content_error`が付くため、再試行するかどうかを応答だけで判断できます。本文の上限は`raw_content_max_bytes`（既定4MiB、最大32MiB）です。PDFの文字抽出にはPoppler（`pdftotext`）、スキャンしたPDFには別途OCR、JavaScriptで描画されるページには任意の[Firefoxレンダラー](tools/page-renderer/README.md)が必要です。いずれも単体の配布バイナリでは有効になっていません。

## 検索プロファイル

`--profile`で検索元の構成を選びます。既定は`standard`です。

| プロファイル | コマンド | 検索元 |
| --- | --- | --- |
| Standard | `rustxng` | 文書化されたAPI・RSS・JSONのエンドポイントを持つキー不要の35エントリと、ローカル索引。人間向けの検索結果HTMLは取得しません。 |
| Clean | `rustxng --profile clean` | クロール索引とWikipediaダンプ索引のみ。外部の検索サービスへは要求しません。 |
| Full | `rustxng --profile full` | HTMLを取得する追加の検索元（自動取得が制限されていたり許可が未確認だったりするものを含む）と、有料のExa Search（`EXA_API_KEY`が無ければ起動時に除外）。 |

Fullは許可を迂回する手段ではありません。個人用のインスタンスでも検索元の規約は適用されるため、必要な許可を確認できた検索元だけを有効にしてください。Cleanは構成の選択であり、法的な適合性を保証するものではありません。StandardとFullはローカルで動かしていても有効な検索元へ検索語を送ります。Cleanはローカル索引だけを検索しますが、明示的に本文取得を要求した場合は外部への通信が発生します。プロファイルはMCPでも使え、例えば`rustxng mcp --profile clean`と指定します。検索元ごとの確認済み条件は[docs/PROVIDERS.md](docs/PROVIDERS.md)にあります。

## 設定

設定はバイナリに含まれています。変えたい項目だけを書いてください。

```toml
[server]
idle_timeout = 600
```

```bash
rustxng --config my-settings.toml
```

このファイルは選択したプロファイルの上に重ねて適用されるため、同梱の設定をまるごと写したり、意図しない検索元の指定を加えたりしないでください。`rustxng --check-config`はプロファイルと設定を読み込み、エンジンを構築して`{"profile", "ready", "engines", "local_index", "reasons", "warnings"}`を出力し、ソケットを開かずに終了します。壊れた設定は起動前に失敗します。更新の確認には`--check-update`、対応するバイナリの更新には`--update`を使います。パッケージ管理やコンテナで導入した場合は、それぞれの方法で更新してください。

`--check-engines`は有効な検索元に1回ずつ問い合わせ、状態（`ok`、`empty`、`blocked`、`broken`、`timeout`、`needs_config`）、件数、応答時間を1行ずつ表示します。`--json`、`--query`、`--timeout`も使えます。検索元がブロックされているのはその検索元の状態であり、インスタンスの不具合ではありません。

既定ではループバックにのみ接続します。外部に公開するときはアクセス制御を設定し、HTTPのMCPをループバック以外で有効にする前に`mcp.auth_token`を設定してください。`SIGTERM`とCtrl-Cでは処理中のリクエストを終えてから終了するため、`docker stop`や`systemctl stop`で強制終了する必要はありません。

## 検索精度について

公開している数値は、開発者1人の環境で測った工程の記録であり、参照ページを取得できたかを示すもので、生成した回答の正解率ではありません。[11月5日のStandard測定](docs/ISSUE-RESOLUTION-2026-11-05.md)では、同じ技術文書の質問集でHit@5が**67〜69/100**でした（検索元の権限見直し前は84/100）。ローカル索引だけを使うCleanは[測定記録](docs/CLEAN-PROFILE.md)でHit@10が**85/254**、応答時間の中央値が42.7msでした。データセットが異なるため、両者を順位付けして比べることはできません。

複数の検索元を1つのリストに統合すると命中率は上がります。一方、ExaやTavilyのようなAPIは単一の索引から結果を返すため、測定差は検索元ごとの品質差をそのまま示すものではありません。数値をあてにする前に、[docs/BENCHMARK.md](docs/BENCHMARK.md)の手順で自分の環境で再測定してください。

## 関連ドキュメント

- [エージェントへの導入と動作確認](docs/AGENT-SETUP.md)
- [検索元の利用条件と設定](docs/PROVIDERS.md)
- [取得APIのリファレンス](docs/CONTENT-API.md)・[エージェント向け出力の仕様](docs/AGENT-OUTPUT.md)
- [自前クローラーと索引](docs/LOCAL-INDEX.md)・[Wikipediaの索引](docs/WIKIPEDIA-INDEX.md)
- [SearXNGとの互換性](docs/COMPATIBILITY.md)・[過去のベンチマーク](docs/BENCHMARK.md)
- [セキュリティ](SECURITY.md)・[開発への参加](CONTRIBUTING.md)・[リリース手順](docs/RELEASING.md)

## ライセンス

RustXNGは[AGPL-3.0-or-later](LICENSE)で提供されます。SearXNGの設計とエンジンの挙動を土台にしており、上流と第三者の帰属表示は[NOTICE](NOTICE)に残しています。不具合の報告や提案、プルリクエストは[Issues](https://github.com/sahenjp/rustxng/issues)と[Discussions](https://github.com/sahenjp/rustxng/discussions)で受け付けます。手順は[CONTRIBUTING.md](CONTRIBUTING.md)にあります。[GOVERNANCE.md](GOVERNANCE.md)と[MAINTAINERS.md](MAINTAINERS.md)も参照してください。

コードのライセンスは、外部の検索サービスが提供するデータの取得や再配布を許可するものではありません。
