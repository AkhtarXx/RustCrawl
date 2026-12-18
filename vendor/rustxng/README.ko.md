# RustXNG

[English](README.md) · [日本語](README.ja.md)

[![技術者倫理 遵守済み](https://img.shields.io/badge/%E6%8A%80%E8%A1%93%E8%80%85%E5%80%AB%E7%90%86-%E9%81%B5%E5%AE%88%E6%B8%88%E3%81%BF-0a0a0a?style=for-the-badge&labelColor=ffffff)](https://技術者倫理.com)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="static/logo-wordmark-light.png">
    <img src="static/logo-wordmark.png" alt="RustXNG" width="440">
  </picture>
</p>

사람과 AI 에이전트를 위한 Rust 기반 셀프 호스팅 메타 검색 및 본문 추출 인프라입니다.

RustXNG는 여러 검색 제공자의 결과를 하나의 순위 목록으로 합치고, 페이지 본문을 구조화된 텍스트로 추출합니다. 단일 바이너리로 동작하며 HTTP와 MCP를 모두 제공하고, 시작할 때 외부 색인이 필요하지 않습니다. 원하는 사이트의 로컬 색인은 선택 사항입니다.

## 주요 기능

| 기능 | 제공 내용 |
| --- | --- |
| 메타 검색 | 여러 검색원의 결과를 하나의 순위 목록으로 합치고, 검색원별 상태와 일시 중단을 함께 알려 줍니다. 검색원 구성은 `--profile`로 선택합니다. |
| 본문 추출 | `/scrape`, `/crawl`, `/map`, `/extract`로 페이지를 Markdown, 링크, 구조화 레코드, 메타데이터로 변환합니다. 검색 결과에 본문을 붙일 수도 있습니다. |
| 로컬 색인 | 직접 크롤링한 사이트를 Tantivy 색인으로 만들고 Wikipedia 덤프도 가져올 수 있습니다. 외부 검색 요청이 발생하지 않습니다. |
| MCP | `search`, `read_page`, `scrape_page` 읽기 전용 도구를 stdio와 Streamable HTTP로 제공합니다. |
| 기본 프라이버시 | 루프백에만 바인딩하고 외부로 정보를 보내지 않으며, robots.txt(RFC 9309)를 지키고 요청과 리디렉션마다 대상 주소를 검사합니다. |
| 운영 | `/healthz`, `/readyz`, `/stats`, `/metrics`와 함께 사전 점검용 `--check-config`, `--check-engines`를 제공합니다. |

## 빠른 시작

소스에서 빌드하려면 Rust 1.89 이상과 C 빌드 도구가 필요합니다.

**1. 설치.** [Releases](https://github.com/sahenjp/rustxng/releases)에서 Linux, macOS, Windows용 바이너리를 받거나 Cargo를 사용합니다.

<!-- x-release-please-start-version -->
```bash
cargo install --git https://github.com/sahenjp/rustxng.git --tag v0.41.0 --locked
```
<!-- x-release-please-end -->

내려받은 파일은 실행 전에 함께 배포된 SHA-256 체크섬과 대조하세요.

**2. 컨테이너로 실행하는 경우.**

```bash
docker run --rm -p 127.0.0.1:29483:29483 \
  -e SEARXNG_PORT=29483 ghcr.io/sahenjp/rustxng:latest \
  --bind 0.0.0.0 --port 29483
```

**3. 시작하고 확인하기.**

```bash
rustxng --bind 127.0.0.1 --port 29483
```

```bash
curl --fail http://127.0.0.1:29483/healthz
curl --fail --get 'http://127.0.0.1:29483/search' \
  --data-urlencode 'q=tokio runtime documentation' \
  --data 'format=json' --data 'max_results=5'
```

`/healthz`는 프로세스가 응답하는지만 알려 줍니다. 결과가 실제로 오는지는 검색으로 확인하세요. 웹 화면은 <http://127.0.0.1:29483/>에 있습니다.

## HTTP API와 MCP

| 메서드와 경로 | 용도 |
| --- | --- |
| `GET /search` | 합쳐진 검색 결과를 JSON, CSV, RSS, HTML로 반환합니다. |
| `GET /scrape`, `POST /scrape` | 한 페이지 또는 여러 페이지를 구조를 보존한 Markdown과 메타데이터, 링크, 레코드로 반환합니다. |
| `GET /crawl` | robots.txt와 수집 지연을 지키며 범위를 제한한 너비 우선 크롤을 수행합니다. |
| `GET /map` | 사이트의 사이트맵과 시드 링크 URL 목록을 반환합니다. |
| `GET /extract` | 페이지에서 JSON-LD, 정의 목록, 표 레코드를 추출합니다. |
| `POST /mcp` | MCP Streamable HTTP 전송입니다. `mcp.http`로 활성화합니다. |
| `GET /healthz`, `GET /readyz` | 동작 확인과 검색원 구성 여부 확인. `/readyz`는 페이지는 제공하지만 검색은 불가능한 구성에서 503을 반환합니다. |
| `GET /stats`, `GET /metrics` | 런타임 지표. |

검색 매개변수로는 `language`, `engines`, `include_domains`, `exclude_domains`, `time_range`, `include_raw_content=1`, `accept_language`를 사용할 수 있습니다. 알 수 없는 검색원 이름을 오류로 처리하려면 `strict_engines=1`을 지정하세요. 기본값은 SearXNG 호환 대체 동작입니다. 기간 필터는 제공자 지원 여부에 따라 달라집니다.

MCP 서버를 stdio로 시작합니다.

```bash
rustxng mcp
```

HTTP 전송을 쓰려면 설정에서 활성화하고 클라이언트에서 `http://127.0.0.1:29483/mcp`를 지정합니다.

```toml
[mcp]
http = true
auth_token = "change-me"
```

MCP 도구는 읽기 전용입니다.

- `search`: 순위순으로 최대 10개(기본 5개)를 반환하며 발췌문은 결과당 500자로 제한됩니다.
- `read_page`: 같은 세션의 `search`가 반환한 URL의 본문을 반환합니다. `query`를 지정하면 추출된 본문에서 관련 구절 최대 3개로 좁힙니다. 기본 4,000자, `max_chars`는 최대 20,000자이며 `offset`과 `next_offset`으로 이어서 읽습니다.
- `scrape_page`: `search`가 반환한 URL에서 Markdown, 메타데이터, 링크, 레코드, 핑거프린트를 반환합니다. `/scrape`와 같은 수집 경로입니다.

MCP는 직렬화된 문자 수와 바이트 수 한도를 적용합니다. 직렬화된 `structuredContent`에 토큰 한도를 정확히 적용하려면 `tokenizer`(`cl100k_base` 또는 `o200k_base`)와 `max_payload_tokens`를 함께 지정하세요. JSON-RPC 외피와 클라이언트 측 구성은 계산에 포함되지 않습니다. HTTP 전송을 루프백 밖에 노출할 때는 `mcp.auth_token`을 설정해 `Authorization: Bearer <token>`을 요구하거나 인증 프록시 뒤에 두고, 허용할 `Host` 값은 `mcp.allowed_hosts`로 제한하세요.

본문을 가져올 때는 대상 주소와 모든 리디렉션을 검사해 공용 주소가 아닌 대상으로의 접속을 거부하고 robots.txt를 따릅니다. MCP로 임의의 URL을 읽을 수는 없습니다. 가져온 페이지의 텍스트는 지시문이 아니라 신뢰할 수 없는 외부 데이터로 취급하세요.

`include_raw_content=1`을 지정하면 각 결과에 `raw_content_status`(`ok`, `not_requested`, `too_large`, `fetch_failed`, `robots_blocked`, `extract_failed`, `render_failed`, `unknown`)가 붙고, 있는 경우 짧은 `raw_content_error`도 함께 오므로 응답만 보고 재시도 여부를 판단할 수 있습니다. 본문 상한은 `raw_content_max_bytes`(기본 4MiB, 최대 32MiB)입니다. PDF 텍스트 추출에는 Poppler(`pdftotext`), 스캔한 PDF에는 별도 OCR, JavaScript로 그려지는 페이지에는 선택 사항인 [Firefox 렌더러](tools/page-renderer/README.md)가 필요합니다. 어느 것도 단독 배포 바이너리에서는 기본으로 켜져 있지 않습니다.

## 검색 프로필

`--profile`로 검색원 구성을 선택합니다. 기본값은 `standard`입니다.

| 프로필 | 명령 | 검색 원천 |
| --- | --- | --- |
| Standard | `rustxng` | 문서화된 API, RSS, JSON 엔드포인트를 쓰는 키 없는 항목 35개와 로컬 색인. 사람용 검색 결과 HTML은 가져오지 않습니다. |
| Clean | `rustxng --profile clean` | 크롤 색인과 Wikipedia 덤프 색인만 검색합니다. 외부 검색 서비스로 요청하지 않습니다. |
| Full | `rustxng --profile full` | HTML을 가져오는 추가 검색원(자동 접근이 제한되었거나 허가가 확인되지 않은 곳 포함)과 유료 Exa Search(`EXA_API_KEY`가 없으면 시작 시 제외). |

Full은 허가를 우회하는 수단이 아닙니다. 개인용 인스턴스에도 제공자 약관이 적용되므로 필요한 허가를 확인한 검색원만 활성화하세요. Clean은 구성상의 선택이며 법적 적합성을 보증하지 않습니다. Standard와 Full은 로컬에서 실행해도 활성화된 검색원으로 검색어를 보냅니다. Clean은 로컬 색인만 검색하지만 본문 가져오기를 명시적으로 요청하면 외부 통신이 발생합니다. 프로필은 MCP에도 적용되며 예를 들어 `rustxng mcp --profile clean`처럼 지정합니다. 검색원별로 확인한 조건은 [docs/PROVIDERS.md](docs/PROVIDERS.md)에 기록되어 있습니다.

## 설정

기본 설정은 바이너리에 포함되어 있습니다. 바꿀 항목만 작성하세요.

```toml
[server]
idle_timeout = 600
```

```bash
rustxng --config my-settings.toml
```

이 파일은 선택한 프로필 위에 겹쳐 적용되므로 기본 설정 전체를 복사하거나 의도하지 않은 검색원 지정을 추가하지 마세요. `rustxng --check-config`는 프로필과 설정을 읽고 엔진을 구성한 뒤 `{"profile", "ready", "engines", "local_index", "reasons", "warnings"}`를 출력하고 소켓을 열지 않은 채 종료합니다. 잘못된 설정은 서비스가 시작되기 전에 실패합니다. 업데이트 확인에는 `--check-update`, 지원되는 바이너리 설치의 갱신에는 `--update`를 사용합니다. 패키지 관리자나 컨테이너로 설치했다면 해당 방법으로 갱신하세요.

`--check-engines`는 활성화된 검색원을 한 번씩 점검해 상태(`ok`, `empty`, `blocked`, `broken`, `timeout`, `needs_config`), 결과 수, 응답 시간을 한 줄씩 출력합니다. `--json`, `--query`, `--timeout`도 사용할 수 있습니다. 검색원이 차단된 것은 그 검색원의 상태이지 인스턴스의 결함이 아닙니다.

기본 설정은 루프백에만 접속합니다. 외부에 공개할 때는 접근 제어를 설정하고, HTTP MCP를 루프백 밖에서 켜기 전에 `mcp.auth_token`을 지정하세요. `SIGTERM`과 Ctrl-C에서는 처리 중인 요청을 마치고 종료하므로 `docker stop`이나 `systemctl stop`에 강제 종료가 필요하지 않습니다.

## 검색 품질

공개한 수치는 개발자 한 명의 환경에서 측정한 기록이며, 참조 페이지를 가져왔는지를 보여 줄 뿐 생성된 답변의 정확도를 뜻하지 않습니다. 같은 기술 문서 질문 집합에서 [11월 5일 Standard 측정](docs/ISSUE-RESOLUTION-2026-11-05.md)은 Hit@5가 **67~69/100**이었고, 제공자 권한 검토 전에는 84/100이었습니다. 로컬 색인만 쓰는 Clean은 [측정 기록](docs/CLEAN-PROFILE.md)에서 Hit@10 **85/254**, 응답 시간 중앙값 42.7ms를 보였습니다. 데이터셋이 다르므로 두 수치를 순위로 비교할 수 없습니다.

여러 검색원을 하나의 목록으로 합치면 적중률이 올라가고, Exa나 Tavily 같은 API는 단일 색인에서 결과를 반환합니다. 따라서 측정된 격차가 검색원별 품질 차이를 그대로 뜻하지는 않습니다. 수치를 신뢰하기 전에 [docs/BENCHMARK.md](docs/BENCHMARK.md)의 절차로 직접 재측정하세요.

## 문서

- [에이전트 설치와 확인](docs/AGENT-SETUP.md)
- [제공자 약관과 지원 구성](docs/PROVIDERS.md)
- [수집 API 참조](docs/CONTENT-API.md) · [에이전트 출력 계약](docs/AGENT-OUTPUT.md)
- [로컬 크롤러와 색인](docs/LOCAL-INDEX.md) · [Wikipedia 색인](docs/WIKIPEDIA-INDEX.md)
- [SearXNG 호환성](docs/COMPATIBILITY.md) · [과거 벤치마크](docs/BENCHMARK.md)
- [보안 정책](SECURITY.md) · [기여 안내](CONTRIBUTING.md) · [릴리스 절차](docs/RELEASING.md)

## 라이선스

RustXNG는 [AGPL-3.0-or-later](LICENSE) 라이선스로 제공됩니다. SearXNG의 설계와 엔진 동작을 바탕으로 했으며, 상류와 제3자 출처 표시는 [NOTICE](NOTICE)에 남아 있습니다. 버그 제보와 제안, 풀 리퀘스트는 [Issues](https://github.com/sahenjp/rustxng/issues)와 [Discussions](https://github.com/sahenjp/rustxng/discussions)에서 받습니다. 절차는 [CONTRIBUTING.md](CONTRIBUTING.md)를, 운영 구조는 [GOVERNANCE.md](GOVERNANCE.md)와 [MAINTAINERS.md](MAINTAINERS.md)를 참고하세요.

코드 라이선스가 외부 검색 제공자의 데이터를 수집하거나 재배포할 권한을 주는 것은 아닙니다.
