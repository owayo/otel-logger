# Usage statistics

How `otel-logger` turns Claude Code and Codex telemetry into cumulative token, cost and duration totals, and the two ways to read them: `GET /stats` and `--summary`.

## Sources

`otel-logger` aggregates token / cost / duration usage from both agents and exposes the running totals two ways. Claude metrics provide the initial token/cost totals, while a matching API request log supersedes them and also provides request count/duration. Claude API request logs are treated as the preferred source for token/cost usage when both logs and metrics are present, because logs arrive per request and can include usage that has not yet been exported as metrics. Matching metrics are de-duplicated instead of being added twice.

Codex token usage is deduplicated across the two shapes Codex emits: current local and CI logs provide the most complete token counters on `codex.sse_event` / `response.completed`, and `codex.turn.token_usage` metrics remain the fallback when they are the first or only token source observed.

| Agent       | tokens & cost                                            | request_count                       | duration                           | metadata                                                         |
|-------------|----------------------------------------------------------|-------------------------------------|------------------------------------|------------------------------------------------------------------|
| claude-code | metrics `claude_code.token.usage` + `claude_code.cost.usage` | log `claude_code.api_request`         | log `claude_code.api_request.duration_ms` | —                                                                |
| codex       | first source per service and model: log `codex.sse_event` / `response.completed` or metric `codex.turn.token_usage` (Histogram, `total` ignored) | metric `codex.conversation.turn.count` | metric `codex.turn.e2e_duration_ms` | log/span event `codex.conversation_starts` for `provider`/`effort` |

## Claude Code

The CLI (`claude-code`) and Desktop (`claude-code-desktop`) each track model names and choose between logs and metrics independently. For example, if CLI metrics report 7 input tokens and Desktop reports 12 in both logs and metrics for the same model and effort, the combined count is 19. Both `GET /stats` and `--summary` report the result under `claude-code`.

Anthropic logs strip variant suffixes from `model` (e.g. `claude-opus-4-7`) while metrics carry the full name (`claude-opus-4-7[1m]`). The aggregator canonicalizes log-side bare names to the full name observed on a metric. If metrics explicitly report a bare model as well, it remains a distinct variant and is not folded into the suffixed model. API request logs take precedence over metrics for token and cost totals; previously counted metric usage is cancelled in each original bucket. Only `aggregationTemporality=DELTA` is honored; cumulative points are dropped with a warning.

## Codex

Codex 0.180.0 also sends `codex.turn.v2.token_usage` and `codex.turn.v2.e2e_duration_ms` as exponential histograms. They duplicate the original histograms in separate requests that can arrive in either order. The receiver saves both in JSONL and uses only the original histograms for turn metrics. A v2-only stream contributes no turn metrics to the totals.

Supported Codex processes are recognised via `service.name`: TUI (`codex_cli_rs`), Exec (`codex_exec`), Apps Server (`codex-app-server`, Codex 0.140.0+), MCP Server (`codex_mcp_server`), Desktop (`Codex Desktop`), and Exec Server (`codex-exec-server`). Desktop and recent Apps Server builds emit SSE completion logs and turn metrics. Exec Server was observed emitting operational traces without usage, which are forwarded by the proxy but do not change usage totals.

Codex emits both SSE completion logs and turn token metrics for the same usage. For each pair of `service.name` and model, `otel-logger` uses the first token source it observes (an SSE `response.completed` log or a `codex.turn.token_usage` metric). Different services using the same model select their sources independently. Instances sending the same service and model share that selection. The observed WebSocket `response.completed` events carried no token counters.

`tool_token_count` is not added because it overlaps the other token classes. `cache_write_token_count` in SSE logs and the metric token type `cache_write_input` both contribute to `cache_creation_tokens`. Real logs also include tool-only `response.completed` events where `input_token_count == tool_token_count` and output/cache-read/cache-write/reasoning are all zero; Codex excludes those from turn metrics and `handle_responses` span usage, so `otel-logger` does not count them as token usage. An otherwise tool-only-shaped completion with positive cache-write usage remains counted. This was verified against a real CI log (Codex 0.150.1, two conversations, 27 SSE completions): the SSE totals minus the tool-only events matched `codex.turn.token_usage` exactly for every token class (input 1,513,467 / output 17,618 / cached_input 1,316,096 / reasoning_output 9,550 / cache_write_input 0), so either arrival order produces the same cumulative numbers.

The 2026-09-06 local capture from Codex 0.153.4 also showed a second `gpt-5.6-sol/xhigh` conversation continuing to emit SSE completions after the first conversation's turn-metric snapshot. Once Logs is selected for that model, it remains selected: the snapshot is skipped as a duplicate, while the later conversation's SSE usage continues to be counted.

`session_task.turn` / `session_task.review` spans can also carry `codex.turn.token_usage.*`; those are mirrors of the same usage, so trace spans are not used as token sources.

For span events, the receiver recognises `codex.conversation_starts` in the event name or the `event.name` attribute. The exporter may put a source location in the event name.

For log records, session starts and SSE completions use the same lookup order. A nonempty string in the `event.name` attribute takes precedence. Otherwise, the receiver uses the top-level `LogRecord.event_name` if it starts with `codex.`, then falls back to the string body. Only one name applies per record. For example, if the attribute says `codex.websocket_event`, a body of `codex.sse_event` cannot select SSE as the token source. An SSE completion must also have `event.kind=response.completed` and carry usage.

Codex 0.144.1+ `model_reasoning_effort` on SSE completions is used directly, preserving observed `gpt-5.6-terra` high/xhigh usage even before its session arrives. If Codex token logs arrive before `conversation_starts`, the temporary `effort=unknown` bucket is folded into the later provider/model/effort bucket when the session metadata arrives. Pending usage is tracked by provider/model/effort/conversation, so a delayed `codex.conversation_starts` moves only that conversation to the confirmed provider (Azure or another OpenAI-compatible endpoint), retaining a known SSE effort and using the session effort only when SSE omitted it.

When `conversation.id` is present on an SSE completion log, the aggregator uses only the matching `codex.conversation_starts` metadata — it never falls back to the last observed session of a different `conversation.id`. If the matching `conversation_starts` has not been seen yet, the entry lands in an `effort=unknown` bucket and is merged into the correct effort bucket once the metadata catches up. This keeps interleaved or long-running Codex conversations from moving token usage into the wrong effort bucket. `handle_responses` spans also respect `conversation.id` when re-deriving `effort`, so a span for one conversation never overwrites another conversation's session. Since Codex 0.163.0 these spans no longer carry `conversation.id` (the parent `codex.sampling` span does). Such a span cannot tell which conversation it belongs to, so it only updates the per-service fallback described below; it never changes a conversation's own session or the usage still waiting for its metadata.

Codex turn metrics do not carry `conversation.id` or reasoning effort. Their last-session fallback is therefore isolated by `service.name`, preventing a concurrent TUI (`codex_cli_rs`) and Exec (`codex_exec`) process from assigning one process's provider/effort metadata to the other's metrics.

Provider and effort are resolved independently. When the provider arrives first, usage moves to that provider while remaining pending for later effort metadata. Missing provider attributes never overwrite an already confirmed provider.

## Counter safety

- Metric points with the `NoRecordedValue` flag leave totals, token source selection, and Claude model names unchanged. JSONL retains the received payload. Other flag bits do not suppress recorded values.
- Provider/model/effort values are kept dynamically instead of using a model allowlist, so newly introduced identifiers such as `gpt-5.6-terra` and Fable are retained losslessly; `/` and `%` inside components remain collision-free
- Non-finite or out-of-range numeric attributes and metric values (`NaN`, `±Infinity`, huge `double`s) on tokens, durations and cost are rejected at parse time so untrusted telemetry sources cannot poison cumulative counters with saturated `i64::MAX` / `u64::MAX` or `cost_usd=inf`
- Each snapshot sums the displayed buckets with saturating arithmetic. If a Claude API log replaces earlier metrics after the total reached its limit, the other buckets still contribute their full values.
- With JSONL enabled, a batch enters the totals after its append succeeds. A retry after a lost ACK can count the saved batch again

## `GET /stats` (always on)

> **Note**
> `/stats` is served from the same listener as OTLP/HTTP and requires no authentication. It exposes cumulative token counts, USD cost, the provider/model/effort breakdown and proxy forwarding counters. Since the default bind is `0.0.0.0:4318`, keep the port off untrusted networks (bind to `127.0.0.1`, or restrict it at the firewall) if those numbers are sensitive.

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
        "OpenAI/gpt-5.5/xhigh":     { "provider": "OpenAI", "model": "gpt-5.5",     "effort": "xhigh", ... },
        "OpenAI/gpt-5.4-mini/low":  { "provider": "OpenAI", "model": "gpt-5.4-mini", "effort": "low",   ... }
      }
    }
  }
}
```

Bucket keys are formatted as `provider/model/effort`; `/` and `%` inside each component are percent-encoded as `%2F` and `%25` so arbitrary telemetry labels cannot collide. Codex's `cost_usd` is always `0` because the OpenAI/ChatGPT side does not emit cost. This endpoint is always available — no flag required. With OTLP proxy forwarding enabled, the response also carries per-route counters under `proxy` ([proxy.md](proxy.md)).

## `--summary` (human-readable output, opt-in)

When `--summary` (or `OTEL_LOGGER_SUMMARY=1` / `summary = true` in the config) is enabled, otel-logger appends a `[stats:<agent>]` block right after every batch that changes cumulative usage totals, to every enabled human-readable destination — stdout and/or the `--pretty-log` files:

```text
[stats:claude-code] requests=81 input=65509 output=85207 cache_read=8924351 cache_create=724182 reasoning=0 cost=$10.8716 duration=1262.400s since=2026-05-08T...
        breakdown provider=anthropic model=claude-opus-4-7[1m] effort=max: requests=74 input=1253 output=82097 cache_read=8924351 cache_create=671142 reasoning=0 cost=$10.7155 duration=1234.560s
        breakdown provider=anthropic model=claude-haiku-4-5-20251001 effort=unknown: requests=7 input=64256 output=3110 cache_read=0 cache_create=53040 reasoning=0 cost=$0.1561 duration=27.840s
```

With both destinations off (`--no-stdout` without `--pretty-log`), the blocks are not written anywhere; `GET /stats` keeps returning the totals.

Counters are process-lifetime cumulative; restarting otel-logger resets them.
