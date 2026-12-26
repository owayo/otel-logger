# OTLP proxy forwarding

`otel-logger` can persist received OTLP payloads to JSONL **and** forward them to one or more upstream OTLP collectors at the same time. Anthropic (Claude Code) and OpenAI (Codex) traffic are split by `service.name` and can target separate endpoints.

- **Requirement**: proxy forwarding requires a JSONL sink (`--log-file` or `--log-dir`) so every accepted payload remains durable even when forwarding fails. Automatic replay to the upstream is planned for Phase B.
- **Routing defaults**: `claude-code` → the Anthropic route, `codex_cli_rs` / `codex_exec` / `codex-app-server` / `codex_mcp_server` / `Codex Desktop` / `codex-exec-server` → the OpenAI route. Override with a non-empty `service-names` list in the config to add or replace; empty names are rejected at startup so resources without a `service.name` cannot be routed accidentally.
- **Precedence**: CLI transport and headers override a matching built-in route in the config while reusing its endpoint, following CLI > environment > config precedence without requiring the endpoint to be repeated.
- **HTTP endpoint validation**: `http-protobuf` routes require an absolute `http://` or `https://` URL. Query strings and fragments are rejected at startup because OTLP signal paths (`/v1/logs`, `/v1/traces`, and `/v1/metrics`) are appended to the configured endpoint.
- **Failure semantics**: JSONL is persisted first, then the payload is `try_send`'d to the per-route worker. Workers retry OTLP-retryable failures with exponential backoff (by default, up to 8 retries after the initial attempt; 200ms → 30s cap). The receive path is never blocked by the upstream, and shutdown cancels both an in-flight request and backoff immediately instead of waiting for the configured request timeout.
- **Shutdown drain**: interrupted sends and backoffs are carried into the 5-second drain window before queued batches instead of being discarded outright, so a restart does not silently strand everything the upstream had not yet acknowledged.
- **Auth**: header values may be written as `env:VAR_NAME` to resolve from an environment variable, so secrets never appear in `ps` output or config files. Missing or non-Unicode values fail at startup; diagnostics identify the variable and cause without echoing its value.

Each resource needs exactly one string `service.name` to qualify for forwarding. A missing, non-string or repeated key excludes that resource even if the values agree. The receiver still saves the original JSONL batch and forwards other matching resources in it.

Desktop usage appears in Claude Code totals automatically. To include Desktop traffic in the Anthropic route, set `service-names = ["claude-code", "claude-code-desktop"]` in its `[[proxy.routes]]` table.

## CLI example

```bash
export ANTHROPIC_PROXY_TOKEN=xxxx
export OPENAI_PROXY_TOKEN=yyyy

otel-logger \
  --log-file ./otel.jsonl \
  --proxy-anthropic-endpoint https://collector.example.com:4317 \
  --proxy-anthropic-header 'Authorization=env:ANTHROPIC_PROXY_TOKEN' \
  --proxy-openai-endpoint https://openai-collector.example.com \
  --proxy-openai-transport http-protobuf \
  --proxy-openai-header 'Authorization=env:OPENAI_PROXY_TOKEN'
```

## TOML example

```toml
log-file = "/var/log/otel-logger/otel-logger.jsonl"

[proxy]
queue-capacity = 1024
timeout-ms = 5000
retry-max = 8

[[proxy.routes]]
name = "anthropic"
transport = "grpc"
endpoint = "https://collector.example.com:4317"
[proxy.routes.headers]
Authorization = "env:ANTHROPIC_PROXY_TOKEN"

[[proxy.routes]]
name = "openai"
transport = "http-protobuf"
endpoint = "https://openai-collector.example.com"
[proxy.routes.headers]
Authorization = "env:OPENAI_PROXY_TOKEN"
```

Add more `[[proxy.routes]]` blocks for internal collectors, staging clones, etc. A `service.name` claimed by more than one route is rejected at startup to prevent duplicate delivery.

## Forward metrics from an opted-in profile

A shared receiver can require exact string resource attributes on each route. All conditions must match on the original resource. Missing, non-string, or duplicate required keys do not match, even when duplicate values are identical. These conditions apply to logs, traces, and metrics.

```toml
log-file = "./otel.jsonl"

[[proxy.routes]]
name = "work-metrics"
service-names = ["claude-code"]
signal-types = ["metrics"]
transport = "http-protobuf"
endpoint = "https://collector.example.com"
metric-attribute-removals = ["user.account_uuid", "user.account_id"]

[proxy.routes.resource-attributes]
"analytics.profile" = "work"

[proxy.routes.metric-attribute-overrides]
"user.email" = "you@example.com"
```

Set `analytics.profile=work` in the opted-in client's `OTEL_RESOURCE_ATTRIBUTES`. Resources from other profiles are not forwarded by this route. The existing rule that each `service.name` belongs to at most one route still applies, even when resource conditions differ.

| Route setting | Type | Behavior |
|---|---|---|
| `resource-attributes` | String-to-string table | Require all attributes on each resource; empty means no extra filter |
| `metric-attribute-overrides` | String-to-string table | Insert missing attributes or replace every copy of the key with one string value |
| `metric-attribute-removals` | Array of strings | Remove every copy of the listed keys from metric point attributes |

Rewrites apply after filtering, to the forwarding copy of all five OTLP metric kinds: gauge, sum, histogram, exponential histogram, and summary. Resource attributes, logs, spans, and exemplars are unchanged. Local JSONL, human-readable output, and usage totals keep the original payload.

Overrides and removals require at least one non-empty resource condition key other than `service.name`. A key cannot appear in both settings. Invalid combinations fail at startup. CLI endpoint or transport overrides for built-in routes retain these resource conditions and rewrites from the configuration file. Retry behavior and `/stats` counters are unchanged.

## Counters

Per-route counters are exposed at `GET /stats`:

```json
{
  "agents": { ... },
  "proxy": {
    "anthropic": { "sent": 42, "failed": 0, "dropped": 0, "queue_depth": 0 },
    "openai":    { "sent": 17, "failed": 1, "dropped": 0, "queue_depth": 0 }
  }
}
```

`queue_depth` is the route's actual bounded-channel occupancy at snapshot time. It is derived directly from Tokio channel capacity, so concurrent receive operations cannot make the counter wrap or report a stale manually maintained value.

`queue-capacity` limits the number of batches queued per route. While an upstream is slow or unavailable, queued memory depends on both the number and size of those batches.

## Phase B — crash-safe outbox (planned)

The current implementation (Phase A) keeps every payload in JSONL, but a crash mid-forward can leave in-flight batches un-forwarded. Phase B will track the JSONL byte offset per route and catch up on restart, so that no payload is lost even across restarts. `--proxy-checkpoint-dir` is reserved for that follow-up work.

## Retryable failures

HTTP retries only `429`, `502`, `503`, and `504`; redirects and other failures such as `400`, `401`, `413`, and `500` are permanent. gRPC retries `Cancelled`, `DeadlineExceeded`, `Aborted`, `OutOfRange`, `Unavailable`, and `DataLoss`; `ResourceExhausted` requires valid `google.rpc.RetryInfo`. Failures before any response arrives from upstream, such as a refused or dropped connection or a timeout, are retried on both transports. The gRPC client may report a connection dropped before the response as `Unknown` or `Internal`; that case is retried too, while `Unknown` or `Internal` returned by the upstream stays permanent. HTTP `Retry-After` (seconds or HTTP-date) and gRPC RetryInfo override the backoff when they request a longer wait. See the [OTLP failure specification](https://opentelemetry.io/docs/specs/otlp/#failures).

Interrupted batches are counted once according to their drain result: deadline cancellations are `dropped`, permanent failures are `failed`. Payloads remain in JSONL, but Phase A does not replay them automatically.
