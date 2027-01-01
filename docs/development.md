# Development

<!-- standard:dev:start -->
Requires [mise](https://mise.jdx.dev/). Tool versions are pinned in `mise.toml`.

```bash
make setup   # Install the toolchain (mise) and dependencies
make ci      # Run the same checks as CI (no changes)
```

| Command | Description |
|---|---|
| `make setup` | Install the toolchain (mise) and dependencies |
| `make build` | Build a debug binary |
| `make release` | Build a release binary |
| `make run` | Run the debug binary (arguments via ARGS="...") |
| `make test` | Run the tests |
| `make lint` | Run clippy with warnings as errors |
| `make fmt` | Format the code (rewrites files) |
| `make fmt-check` | Check the formatting (no changes) |
| `make check` | Run fmt-check and lint (no changes) |
| `make ci` | Run the same checks as CI (no changes) |
| `make install` | Install the release binary to INSTALL_PATH (default /usr/local/bin) |
| `make uninstall` | Remove the binary from INSTALL_PATH |
| `make clean` | Remove build artifacts |

Run `make` to list every target. Releases are published from GitHub Actions (**Actions → Release → Run workflow**).
<!-- standard:dev:end -->

## Replaying saved telemetry

Replay saved JSONL through the aggregator and print the resulting totals. The replay uses the order of the lines in the file, which is also the order the running server uses to aggregate successfully saved batches.

```bash
mise exec -- cargo run --release --locked --example replay_check -- otel-logger.jsonl
```

Decode failures are reported on stderr and produce a nonzero exit status. Totals from valid batches are still printed for diagnosis; a successful verification requires zero failures. Read errors also return a nonzero status.

## Real-log verification (2027-01-01)

The local captures for December 30, December 31 and January 1 contained 40,255, 11,804 and 14,193 batches respectively. We froze the January 1 capture at the last complete newline. A successful CI job contributed another 494 batches, bringing the total to 66,746. We replayed each file separately with zero decode failures. All eight totals per agent matched both an independent calculation and the sum of the buckets, allowing for floating-point rounding in costs.

In CI, tokens and cost for 30 Claude Code 2.1.358 API requests matched the metrics. For both Codex 0.180.0 models, all five token counts from 164 SSE completions matched the turn metrics. In all four files, the original and v2 histograms agreed on tokens and duration per service and model. Local sessions were still running, so their logs and metrics could cover different time ranges.

In a separate compatibility test, we removed the conversation ID and effort from two CI SSE completions for the same model and assigned one to the TUI and one to Exec. A TUI session without an ID then reported `high` effort. Before the fix, all 23,939 input tokens moved to `high`. After the fix, only the TUI's 11,969 moved and the 11,970 from Exec stayed under `unknown`. The live `GET /stats` response and a replay of the saved JSONL agreed.

## Real-log verification (2026-12-30)

We replayed 660 local batches captured up to a complete newline and 265 batches from a successful CI job in separate runs. All 925 batches decoded successfully. Each agent's eight totals matched both an independent calculation and the sum of its buckets. The local capture contained 83 Codex SSE completions. The corresponding turn metrics fell outside the capture.

In CI, token counts and cost for 20 Claude Code 2.1.358 API requests matched the metrics. For both Codex 0.180.0 models, all five token counts from 64 SSE completions matched the turn metrics. All 64 records carried the logical name in the `event.name` attribute and a source location in the top-level event name.

For a separate compatibility test, we copied only the 112 CI log batches and moved the SSE event name alternately to the top-level field and the body. With turn metrics excluded, the old receiver reported no Codex usage. After the fix, all five token counts matched the original results in every bucket.

## Real-log verification (2026-12-26)

The December 24–26 local captures contained 16,711, 12,806 and 16,339 complete batches. The December 26 file was still growing, so the capture ended at a fixed newline. A successful CI job contributed another 754 batches, for 46,610 in total. To repeat the check, replay each capture separately, compare all eight totals per agent with an independent calculation, and sum the buckets. Compare costs with a floating-point tolerance.

The December 25 capture included 28 API requests from `claude-code-desktop` (19.56994.1 and 20.3155.1 were present in the capture). Their request IDs were distinct from the 3,134 CLI requests. Desktop token and cost metrics matched its API request logs. The CLI versions across the local captures were 2.1.357 and 2.1.358.

In CI, the 33 Claude Code 2.1.358 API requests matched the token and cost metrics. The 257 Codex 0.180.0 SSE completions matched the turn token metrics. Across all four captures, the original and v2 histograms agreed on duration and each token type per service and model. Their timestamps differed and either version could arrive first. Ongoing sessions can span capture boundaries, so comparisons between SSE logs and turn metrics require matching coverage.

## Real-log verification (2026-12-01)

Replayed all 6,810 and 9,911 batches from the November 29–30 local captures and 201 batches from a successful CI job. All decoded successfully. Independently calculated token, cost, request count, and duration totals matched the replay. Each agent's total also matched the sum of its buckets.

The CI capture contained Claude Code 2.1.332 and Codex 0.172.0. The 35 Claude API request logs matched the corresponding token and cost metrics. The 51 Codex SSE completions matched the turn token metrics across all token classes after excluding four tool-only completions. The local capture also confirmed that Apps Server 0.171.0-alpha.13.2 sends both SSE completions and turn metrics. Five SSE completions contributed token usage, which matched the turn token metrics.

## Real-log verification (2026-11-12)

Frozen local captures from November 11 and 12 contained 6,971 and 10,254 complete batches. Replaying every batch in arrival order produced zero decode failures. Independently calculated token, cost, request count, and duration totals matched the aggregator; each agent's total also equaled the sum of all its buckets. This verification did not include a new CI artifact.

The captures included Claude Code 2.1.322, Codex 0.167.0–0.167.2, and Desktop server builds 0.167.0-alpha.3.2 / alpha.4.1. Of 312 and 759 Codex SSE completions, 37 and 25 tool-only events were excluded according to the existing rule. Active logs and metrics cover different arrival ranges, so comparing their entire raw totals is not a regression criterion.

Usage extraction continues to use Claude's aggregate `cache_creation_tokens`; additional cache-duration and agent attributes do not add usage a second time. Regression cases cover the non-usage events `claude_code.compaction`, `claude_code.subagent_completed`, and `codex.sandbox_outcome`. No new aggregation branch was needed. Raw logs and replay files are kept outside the repository.

## Dependency audit

Scan `Cargo.lock` with the RustSec advisory database. [cargo-audit](https://crates.io/crates/cargo-audit) is pinned in `mise.toml` and installed by `make setup`.

```bash
mise exec -- cargo audit
```

## Docker

The make targets below build and run the container image; they call `docker` directly.

| Command | Description |
|---|---|
| `make docker` | Build the standalone Docker image |
| `make docker-run` | Run the standalone container with the JSONL directory mounted |
| `make up` / `make up-d` | Rebuild the image and start the compose stack (foreground / background) |
| `make logs` | Follow the otel-logger container log |
| `make stats` | Query `GET /stats` on the running otel-logger |
| `make down` | Stop and remove the compose stack |

[Architecture decisions](adr/README.md)
