# 累計トークン統計

`otel-logger` が Claude Code と Codex のテレメトリから token・コスト・所要時間の累計をどう作るかと、その値を読む 2 つの方法 (`GET /stats` と `--summary`) をまとめます。

## 集計元

`otel-logger` は両エージェントのトークン / コスト / duration を集計し、2 つの方法で公開します。Claude は metrics で token/cost の初期値を集計し、対応する API request log が届いた場合はログ側へ置き換えたうえで request count/duration も補完します。Claude の API request ログと metrics の両方に token/cost が存在する場合は、request 単位で即時に届き metrics より新しい分まで含みうるログ側を優先し、対応する metrics は二重に加算しません。

Codex の token usage は Codex が出す 2 つの形を重複排除して集計します。現在のローカルログと CI artifact では `codex.sse_event` / `response.completed` log が最も完全な token counter を持つため、これが最初の token source ならそれを採用し、`codex.turn.token_usage` metrics は最初または唯一の token source として観測された場合の fallback として使います。

| エージェント | tokens & cost                                              | request_count                       | duration                              | メタデータ                                                       |
|--------------|------------------------------------------------------------|-------------------------------------|---------------------------------------|------------------------------------------------------------------|
| claude-code  | metrics `claude_code.token.usage` + `claude_code.cost.usage` | log `claude_code.api_request`         | log `claude_code.api_request.duration_ms` | —                                                                |
| codex        | サービスとモデルの組ごとに最初に届いた log `codex.sse_event` / `response.completed` または metric `codex.turn.token_usage` (Histogram、`total` は無視) | metric `codex.conversation.turn.count` | metric `codex.turn.e2e_duration_ms`     | log/span event `codex.conversation_starts` (`provider`/`effort` 補完) |

## Claude Code

CLI (`claude-code`) と Desktop (`claude-code-desktop`) は、モデル名の補完とログ・メトリクスの選択を別々に行います。たとえば同じモデル・effort に対し、CLI のメトリクスに入力 7 トークン、Desktop のログとメトリクスにそれぞれ入力 12 トークンが届いた場合、合計は 19 トークンです。`GET /stats` と `--summary` はどちらも `claude-code` に合算して表示します。

Anthropic のログは `model` のサフィックス (`[1m]` 等) を落とすため、メトリクス側で観測したフル名 (`claude-opus-4-7[1m]`) を canonical 表として保持し、後続のログ側 bare 名を同じ bucket にマージします。ただし metrics が bare 名も直接送った場合は、実在する別バリアントとして保持し、接尾辞付きの model へ畳み込みません。token・cost は API request ログを優先し、先に計上した metrics 分は元の bucket ごとに取り消します。`aggregationTemporality=DELTA` のみ受け入れ、Cumulative は警告ログ付きで破棄します。

## Codex

Codex 0.180.0 は、従来のヒストグラムと同じ使用量を指数ヒストグラムの `codex.turn.v2.token_usage` と `codex.turn.v2.e2e_duration_ms` でも送ります。両者は別のリクエストで届き、順序は一定しません。JSONL には両方を保存し、ターンのメトリクスは従来版だけを集計します。v2 だけが届いた場合、そのメトリクスは累計に入りません。

`service.name` で TUI (`codex_cli_rs`) / Exec (`codex_exec`) / Apps Server (`codex-app-server`、Codex 0.140.0+) / MCP Server (`codex_mcp_server`) / Desktop (`Codex Desktop`) / Exec Server (`codex-exec-server`) を Codex として認識します。Desktop と最近の Apps Server は SSE 完了ログと turn metrics を送ります。実ログで確認した Exec Server の運用トレースは proxy 転送の対象です。

Codex の同じ使用量は、SSE 完了ログと turn token metrics の両方で届きます。`otel-logger` は `service.name` とモデルの組ごとに、最初に届いた SSE `response.completed` ログか `codex.turn.token_usage` metric の片方を採用します。サービス名が異なれば、同じモデルでも個別に選びます。同じサービス名とモデルを使う複数のインスタンスは、ソースの選択を共有します。実ログで確認した WebSocket の `response.completed` にはトークン数が含まれていませんでした。

`tool_token_count` は他の token 種別と重複するため加算しません。SSE ログの `cache_write_token_count` と metric の token type `cache_write_input` は、どちらも `cache_creation_tokens` に集計します。実ログでは `input_token_count == tool_token_count` かつ output/cache-read/cache-write/reasoning がすべて 0 の tool-only `response.completed` が turn metrics / `handle_responses` span usage から除外されているため、`otel-logger` でも token usage としては数えません。ただし、同じ形でも cache write が 1 以上なら実 usage として集計します。この扱いは実際の CI ログ (Codex 0.150.1、2 conversation / SSE 完了 27 件) で検証済みで、SSE 合計から tool-only 分を差し引いた値が `codex.turn.token_usage` metric と全 token 種別で完全一致しました (input 1,513,467 / output 17,618 / cached_input 1,316,096 / reasoning_output 9,550 / cache_write_input 0)。そのため、SSE 先着でも metric 先着でも累計は同じ値になります。

2026-09-06 の Codex 0.153.4 ローカル実ログでは、先行する `gpt-5.6-sol/xhigh` conversation の turn metric snapshot が届いた後にも、同じ model/effort の別 conversation から新しい SSE 完了ログが続く順序を確認しました。Logs を採用した model はその選択を維持し、metric snapshot の重複分だけを除外しながら、後続 conversation の SSE usage を加算し続けます。

`session_task.turn` / `session_task.review` span の `codex.turn.token_usage.*` も同じ usage の別表現なので、trace span から token は計上しません。

スパンイベントの `codex.conversation_starts` はイベント名と `event.name` 属性の両方で判定します。エクスポーターによってはイベント名にソースコードの位置が入ります。

ログでは、セッション開始と SSE 完了に同じ優先順位を使います。`event.name` 属性が空でない文字列なら、その値を採用します。なければ、トップレベルの `LogRecord.event_name` が `codex.` で始まるときはその値を、それ以外は文字列の本文を使います。1 件のログで採用する名前は 1 つです。たとえば属性が `codex.websocket_event` なら、本文が `codex.sse_event` でも SSE を集計元に選びません。SSE 完了の集計には `event.kind=response.completed` と使用量も必要です。

Codex 0.144.1+ の SSE completion に含まれる `model_reasoning_effort` を直接採用し、session 到着前でも実測した `gpt-5.6-terra` の high/xhigh を保持します。Codex token log が `conversation_starts` より先に届いた場合は、一時的な `effort=unknown` bucket を、後から届いた provider/model/effort bucket へ統合します。pending usage は provider/model/effort/conversation 単位で保留し、遅れて `codex.conversation_starts` が届いた時は、当該 conversation だけを確定 provider (Azure や OpenAI-compatible endpoint) へ移します。既知の SSE effort は保持し、SSE に effort が無い場合だけ session の値で補完します。

`conversation.id` が付与された SSE 完了ログは、対応する `codex.conversation_starts` メタデータにだけ紐付け、別 conversation の直近 session には決してフォールバックしません。メタデータがまだ届いていない場合は一旦 `effort=unknown` バケットに格納し、後から到着した時点で正しい effort バケットへ統合します。これにより、複数 conversation が混在したり、日をまたいだ継続セッションでも token usage が誤った effort バケットに移動しません。`handle_responses` span から effort を再取得する際も `conversation.id` を尊重し、別 conversation の session を壊しません。Codex 0.163.0 以降、この span は `conversation.id` を持ちません (親の `codex.sampling` span が持ちます)。どの conversation の span か分からないので、更新するのは service ごとの fallback (次の段落) だけです。conversation ごとの session や、メタデータを待っている usage には触れません。

`conversation.id` / effort を持たない Codex turn metrics は、同じ `service.name` で最後に観測した session だけを fallback に使います。TUI (`codex_cli_rs`) と Exec (`codex_exec`) が同時稼働しても、片方の provider / effort がもう片方の metrics に混入しません。

provider と effort は独立して補完します。provider が先に判明して effort が未判明なら、usage を正しい provider の unknown-effort バケットへ移し、後から effort を補完できるよう保留を続けます。provider 属性が欠けたイベントで確定済み provider を消すことはありません。

## カウンタの保護

- `NoRecordedValue` フラグ付きの metric point は欠測を表す。累計、token source の選択、Claude のモデル名の補完は欠測点を除いて行う。ほかのフラグだけが立った点は通常どおり集計する。受信した payload は JSONL にそのまま保存する
- provider/model/effort を固定 allowlist で制限せず動的に保持するため、`gpt-5.6-terra` や Fable のような新しい識別子も lossless に記録する。component 内に `/` や `%` が含まれても別バケットと衝突しない
- token / duration / cost の属性値や metric 値に NaN / Infinity / 範囲外の巨大な double が混入しても、parse 時点で弾いて累計を破壊しない (信頼できない telemetry source からの `i64::MAX` / `u64::MAX` 飽和値や `cost_usd=inf` の混入を防ぐ)
- 累計は表示するバケットをスナップショットごとに飽和加算して求める。合計が上限に達した後で Claude の先行メトリクスを API リクエストログで置き換えても、ほかのバケットの値は合計に残る
- JSONL が有効な場合、追記に成功したバッチを累計に加える。保存済みバッチの ACK が失われて再送されると、使用量が二重に計上されることがある

## `GET /stats` (常時有効)

> **Note**
> `/stats` は OTLP/HTTP と同じ listener で提供され、認証はありません。累計トークン数・USD コスト・provider/model/effort の内訳・proxy 転送の件数がそのまま取得できます。既定の bind は `0.0.0.0:4318` なので、これらの数値を秘匿したい場合は `127.0.0.1` に bind するか、ファイアウォールで信頼できないネットワークから遮断してください。

```bash
curl -s http://localhost:4318/stats | jq
```

```json
{
  "started_at": "2026-05-08T...",
  "last_updated": "2026-05-08T...",
  "agents": {
    "claude-code": {
      "total": {
        "request_count": 81,
        "input_tokens": 65509,
        "output_tokens": 85207,
        "cache_read_tokens": 8924351,
        "cache_creation_tokens": 724182,
        "reasoning_output_tokens": 0,
        "cost_usd": 10.871609,
        "duration_ms": 1262136
      },
      "buckets": {
        "anthropic/claude-opus-4-7[1m]/max": {
          "provider": "anthropic",
          "model": "claude-opus-4-7[1m]",
          "effort": "max",
          "request_count": 74,
          "input_tokens": 1253,
          "output_tokens": 82097,
          "cache_read_tokens": 8924351,
          "cache_creation_tokens": 671142,
          "reasoning_output_tokens": 0,
          "cost_usd": 10.715503,
          "duration_ms": 1224418
        }
      }
    },
    "codex": {
      "total": { "request_count": 8, "input_tokens": 2469774, "reasoning_output_tokens": 12744, ... },
      "buckets": {
        "OpenAI/gpt-5.5/xhigh":    { "provider": "OpenAI", "model": "gpt-5.5",     "effort": "xhigh", ... },
        "OpenAI/gpt-5.4-mini/low": { "provider": "OpenAI", "model": "gpt-5.4-mini", "effort": "low",   ... }
      }
    }
  }
}
```

bucket key は `provider/model/effort` 形式です。各 component 内の `/` と `%` は、それぞれ `%2F` / `%25` に percent-encode されるため、任意の telemetry label が別 bucket と衝突しません。Codex 側は ChatGPT / OpenAI が cost を出さないため `cost_usd` は常に `0` です。フラグ無しで常に取得できます。OTLP proxy 転送を有効にしていれば、route ごとの送信件数も `proxy` に入ります ([proxy.ja.md](proxy.ja.md))。

## `--summary` (人が読める出力、opt-in)

`--summary` (または `OTEL_LOGGER_SUMMARY=1` / 設定ファイルの `summary = true`) を有効にすると、使用量の累計が更新されるバッチを受信するたびに、人が読める出力のうち有効な出力先 (stdout と `--pretty-log` のファイル) へ `[stats:<agent>]` ブロックが追記されます。

```text
[stats:claude-code] requests=81 input=65509 output=85207 cache_read=8924351 cache_create=724182 reasoning=0 cost=$10.8716 duration=1262.400s since=2026-05-08T...
        breakdown provider=anthropic model=claude-opus-4-7[1m] effort=max: requests=74 input=1253 output=82097 cache_read=8924351 cache_create=671142 reasoning=0 cost=$10.7155 duration=1234.560s
        breakdown provider=anthropic model=claude-haiku-4-5-20251001 effort=unknown: requests=7 input=64256 output=3110 cache_read=0 cache_create=53040 reasoning=0 cost=$0.1561 duration=27.840s
```

どちらの出力先も無効な場合 (`--pretty-log` を付けずに `--no-stdout` を指定した場合) は、ブロックはどこにも書き出されません。`GET /stats` は引き続き累計を返します。

カウンタはプロセス生存中の累計です。otel-logger を再起動するとリセットされます。
