# エージェント向け API: `/map`・`/extract`・`/scrape`・`/crawl`・`/mcp`

エージェントが「読む」だけでなく「探す」「構造化する」「まとめて取る」ための面。
いずれも既存の検証済みページ取得を共有する: 非公開アドレスへの接続を拒否し、robots.txt を守り、
サイズ上限を適用する。limiter の対象でもある。

## `/map` — サイトの URL を列挙する

```bash
curl --fail --get 'http://127.0.0.1:29483/map' \
  --data-urlencode 'url=https://doc.rust-lang.org/book/' \
  --data 'limit=1000'
```

発見の順序:

1. `robots.txt` の `Sitemap:` 宣言（HTTP 取得。無くても失敗しない）
2. sitemap index の入れ子（上限 32 ファイル）
3. どれも URL を返さなかった場合だけ、シードページの `<a href>`

URL は正規化（フラグメント・追跡パラメータを除去）し、シードの origin に限定し、重複を除く。

```json
{
  "seed": "https://doc.rust-lang.org/book/",
  "origin": "https://doc.rust-lang.org",
  "used_sitemap": true,
  "truncated": false,
  "urls": [
    {"url": "https://doc.rust-lang.org/book/ch01-00-getting-started.html", "depth": 1, "source": "robots_sitemap"}
  ],
  "errors": [],
  "elapsed_ms": 180
}
```

`source` は `robots_sitemap` / `sitemap_index` / `seed_links`。
sitemap が `<lastmod>` を宣言していればそのまま `lastmod` に入る（鮮度の目安）。
`errors` には読めなかった sitemap と短い理由が入る（1 件失敗しても残りは返す）。
`elapsed_ms` はマッピング全体の壁時計時間（上限 60 秒のデッドライン内）。

## `/extract` — ページを構造化する

```bash
curl --fail --get 'http://127.0.0.1:29483/extract' \
  --data-urlencode 'url=https://example.com/product' \
  --data 'limit=50'
```

抽出元は JSON-LD・定義リスト・表の**すべて**を集めて返す（取りこぼしを防ぐため）。
各レコードの `source` で形式を判別できる。どれも無ければ `document` レコードにフォールバックする。

```json
{
  "url": "https://example.com/product",
  "truncated": false,
  "records": [
    {
      "id": "#product",
      "source": "jsonld",
      "path": "script[0].@graph[0]",
      "fields": {"name": "Widget", "offers.price": "1200"}
    }
  ]
}
```

値はページにあるものだけで、推測はしない。各レコードは `source` と `path` を持ち、
どの要素から来たかを追える。`@graph` は 1 ノード 1 レコードに展開する。

## `/scrape` — ページを 1 回取得して必要な形で返す

```bash
curl --fail --get 'http://127.0.0.1:29483/scrape' \
  --data-urlencode 'url=https://example.com/docs' \
  --data 'formats=markdown,links,records' \
  --data 'include_fingerprint=1'
```

1 回の取得から、要求した形式だけを返す:

- `markdown`（既定）: 見出し・リンク・リスト・コードフェンス・引用・表の構造を
  保持した Markdown。リンクは最終配信 URL（またはページ宣言の `<base href>`）で
  絶対解決される
- `links`: 同一 origin のリンク一覧（正規化・重複除去済み）
- `records`: `/extract` と同じ構造化レコード
- `raw`: 取得した本文そのもの（`max_chars` で打ち切り）
- `include_fingerprint=1`: 本文の content fingerprint（16 桁 hex）を付ける

PDF ページは `markdown` に抽出テキストを返す（markup 由来の title・links・
records・raw は空）。抽出には `pdftotext`（Poppler）が必要。

`page_renderer_command` を設定している場合、text/html 系のページは配信後に
レンダリングされる（`/scrape`・`/crawl`・`/extract` の全取得経路で `read_page` と同じ
挙動）。レンダリング失敗時は `page_renderer_fallback` の設定に従う。

本文はブラウザ同様に Content-Type の `charset=` → 先頭 1KiB の `<meta charset>` の
順でデコードするので、Shift_JIS・EUC-JP などのレガシー文字コードのページも文字化け
しない。どちらも無い場合は UTF-8 として読む。

メタデータは常に返す: `title`（`<title>` または `og:title`）、`description`
（`meta[name=description]` または `og:description`）、`canonical`（`rel=canonical`
を配信 URL で解決）、`language`（`<html lang>`）。サーバが `Last-Modified` を
送っていた場合は `last_modified` にその値が入る（鮮度判断用）。宣言された
`author`・`published`・`modified`（`article:*`・schema.org・Dublin Core の
各記法）と、ページが広告する RSS/Atom/JSON Feed の `feeds` 一覧も返す。
ページが `<meta name=robots>` や `X-Robots-Tag` でインデックス制限を求めて
いる場合は `robots` に `"noindex"` / `"nofollow"` 等が入る（引用・収録判断用）。
応答の `Link:` ヘッダ（RFC 8288）に `rel=next`/`rel=prev` があれば `next`/`prev`
に配信 URL で解決して返す — ドキュメント連載やページネーション API の
連続取得に使える。`redirects` は最終 URL に辿り着くまでのリダイレクト回数
（直接配信では省略、`url` と併せて出所監査に使える）。HTTP リダイレクトに
加えて `<meta http-equiv=refresh>` のソフトリダイレクトも 1 ホップだけ
追従する（移転スタブページから実コンテンツを取得）。追従先では
SSRF・robots チェックが再実行され、条件付き validator は最初の文書
だけに適用される。

`max_chars` は `read_page` と同じ範囲（既定 4000、上限 20000）。`markdown`/`raw` が
それで切られたとき `truncated: true`。`url` は最終配信 URL（リダイレクト後）で、
`links` もそれを基準に解決される。`fingerprint` は可読本文全体のハッシュなので
`max_chars` とは無関係に安定し、`/crawl` の同名フィールドと比較できる。
`digest` はパイプラインが消費した body（デコード済み markup / PDF raw bytes）の
`sha256:<64hex>` — fingerprint と違い、ヘッダや装飾を含め配信コンテンツ全体の
変更を検知できるので、監視・差分取得・重複排除に使える。
`alternates` は `link[rel=alternate][hreflang]` の言語バリアントを
`{"fr": "…", "x-default": "…"}` 形で返す（最大 16 件・配信 URL で解決）。
429/503 等で失敗したとき `Retry-After` ヘッダがあれば値を error に添える
（自前のリトライ計画に使える）。
`accept_language` で上流取得の言語優先順位を指定できる（`read_page` と同じ構文）。
`if_modified_since`/`if_none_match` で前回の `last_modified`/`etag` を送れば
条件付き再取得になる: サーバが `304` を返したとき `status: "not_modified"`
で応答し、markup 由来のフィールドは空で validator だけが返る。
validator は最初に要求した origin にしか送られない — リダイレクトで別の
ホストに移ったときは剥がされ、その先が `304` を返しても freshness の
証明にはならず upstream エラーになる。validators を送らなかったのに
`304` が返る場合も同じく upstream エラー。
未知の形式名・`url` の欠落や不正・`accept_language` の不正は 400、取得失敗は 502。

`POST /scrape` は JSON ボディで最大 16 URL を一括取得する:

```bash
curl --fail -X POST 'http://127.0.0.1:29483/scrape' \
  -H 'content-type: application/json' \
  -d '{"urls":["https://example.com/a","https://example.com/b"],"formats":["markdown"]}'
```

同時 4 件・全体 60 秒の期限付き。1 件の失敗はその URL の `status: "error"` に留まり、
バッチ全体は失敗しない。結果は要求順に並ぶ。同一 URL の重複エントリは 1 回の
取得を共有する。

## `/crawl` — サイト内を幅優先で取得する

```bash
curl --fail --get 'http://127.0.0.1:29483/crawl' \
  --data-urlencode 'url=https://doc.rust-lang.org/book/' \
  --data 'depth=2' --data 'limit=25' --data 'include_links=1'
```

`/map` が URL の列挙だけなのに対し、`/crawl` はページを実際に取得する。
シードから同一 origin のリンクを幅優先で辿り、各ページの構造化 `markdown`・
`title`・`fingerprint`・（`include_links=1` で）リンク一覧を返す。

- `limit`: ページ数の上限（既定 10、最大 50）
- `depth`: 辿るリンク段数（既定 1、最大 3、0 はシードのみ）
- `include_paths` / `exclude_paths`: 候補と実配信 URL の path+query に適用するカンマ区切り regex
  （各 8 件まで。exclude が優先。リダイレクトでフィルタ外の path に着いた場合はそのページが
  error になる。カンマを含む量指定子 `{m,n}` は書けない）
- `max_chars`: ページごとの文字数上限（既定 4000、最大 20000。切ったページは `truncated: true`）
- `accept_language`: 全ページ取得の言語優先順位（`read_page` と同じ構文）
- `include_sitemap`: サイトの sitemap が宣言する URL を depth=1 候補として追加取得
  （リンクで辿れない孤立ページを取りこぼさない）

全体 90 秒の期限があり、達したときは集めた分を `truncated: true` で返す。
`meta[nofollow]`・`X-Robots-Tag: nofollow` のページはリンクを展開しない（ページ自体は返す）。
`<meta http-equiv=refresh>` のページは薄いリダイレクタとして扱い、追従先だけが
フロンティアに載る（origin・path フィルタは発見リンクと同じく admission で検査）。
`rel="nofollow|ugc|sponsored"` のリンクは辿らない。robots.txt の `Crawl-delay` を指定した
サイトには逐次・宣言間隔で取得する。`429`/`503` が `Retry-After` を返したときは
1 回だけ待って再取得する（上限あり。全取得経路で共通）。
各ページの `url` は最終配信 URL（リダイレクト後）。エントリの `url` で要求側と突き合せる
必要がある場合は、この点に注意すること。
シードの http→https のような origin を跨ぐリダイレクトは失敗扱いになる
（`/scrape` では追従する）。
サイトが 429 を返すと以降のリクエストは 1 件ずつに落ち、エラーに添えられた
`Retry-After` ヒント（パースできなければ 1 秒）だけ間隔を空ける。
`Crawl-delay` が宣言済みなら大きい方が優先される。
失敗したページは `status: "error"` として理由を持ち、クロール全体は止まらない。
シード自体が読めないときだけ 502。
`error` には機械可読な `error_kind` が付く（`robots`/`ssrf`/`timeout`/`upstream`/
`redirect`/`body`/`fetch`、バッチ内の不正 URL は `validation`）—
メッセージを解析せずに再試行可否を判断できる。
HTTP エンベロープも同じ形: 400 バリデーション失敗は `error_kind: "validation"`、
502 上流失敗はページエラーと同じ分類。MCP `scrape_page` のエラー文字列には
`[kind]` として載る。
`429`/`503` のエラーエントリには、数値で送られた `Retry-After` が
`retry_after_secs`（秒）として入る — エージェントは本文を解析せず
再試行をスケジュールできる（HTTP-date 形式は `error` 本文のみに残る）。
PDF は `markdown` に抽出テキストを返すリーフで、リンクは展開しない
（`/scrape` と同じく `pdftotext` が必要）。ページは `title` だけでなく
`author`・`published`・`modified` も返し、サーバが送った `last_modified` と
`etag` も入る（`/scrape` と同じ鮮度情報）。

```json
{
  "seed": "https://doc.rust-lang.org/book/",
  "pages": [
    {"url": "https://doc.rust-lang.org/book/ch01-00-getting-started.html", "depth": 1,
     "status": "ok", "title": "Getting Started", "markdown": "…",
     "fingerprint": "0123…", "links": ["…"]}
  ],
  "truncated": false,
  "elapsed_ms": 1234,
  "errors": []
}
```

## `/mcp` — HTTP で MCP を配信する

既定では無効。`settings.toml` で明示的に有効化する:

```toml
[mcp]
http = true
# リバースプロキシ配下なら公開ホスト名を列挙する（空なら loopback のみ）
allowed_hosts = ["search.example.org"]
# 公開デプロイでは共有シークレットを必須にする（空なら無認証 — loopback 向け）
auth_token = "long-random-secret"
```

有効にすると HTTP リスナーに `/mcp` が生え、stdio 版と同じツール（`search` /
`read_page` / `scrape_page`）を Streamable HTTP で提供する。
`scrape_page` は検索が返した URL を 1 回取得し、構造化 Markdown・メタデータ・
リンク・fingerprint を返す（HTTP `/scrape` の MCP 版）。
ツール応答の集計上限として `links` は 200 件・`records` は 50 件までで、
切り詰め時は `truncated` が立つ。

```bash
curl -s -X POST 'http://127.0.0.1:29483/mcp' \
  -H 'content-type: application/json' \
  -H 'accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}'
```

### なぜ既定で閉じているか

`/mcp` は `read_page` と同じ取得能力をリモートのエージェントに渡す。公開インスタンスでは
意図的に開くものなので、既定は無効にしてある。`allowed_hosts` は Host ヘッダの検査に使い、
loopback 以外を許すときは明示的に列挙する（DNS リバインディング対策）。
`auth_token` を設定すると `Authorization: Bearer <token>` を全リクエストに要求する
（401 で拒否）。公開するなら設定するか、認証プロキシを前に置くこと。

## 制限

| 項目 | 値 |
| --- | --- |
| `/map` の URL 数 | 5,000 |
| `/map` が辿る sitemap | 32 |
| sitemap 1 件のサイズ | 8 MiB |
| `/map` が読むシードのリンク | 2,000 |
| `/extract` のレコード数 | 200 |
| フィールド値の長さ | 2,000 文字 |
| `/scrape` の `max_chars` | 20,000（既定 4,000） |
| `/scrape` / `/crawl` のページごとのリンク数 | 2,000 |
| `POST /scrape` の URL 数 | 16（同時 4 件・60 秒期限） |
| `/crawl` のページ数 | 50（既定 10） |
| `/crawl` の深さ | 3（既定 1） |
| `/crawl` の path パターン | 各 8 件 |
| `/crawl` のフロンティア | 10,000 候補 |
| `/crawl` の全体期限 | 90 秒 |
| `/mcp` のリクエスト本文 | 4 MiB（transport 既定） |
