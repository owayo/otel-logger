use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::RwLock;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpValue;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value as NumberValue;
use opentelemetry_proto::tonic::metrics::v1::{
    AggregationTemporality, DataPointFlags, HistogramDataPoint, Metric, NumberDataPoint,
    metric::Data as MetricData,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const AGENT_CLAUDE: &str = "claude-code";
const AGENT_CODEX: &str = "codex";
const SERVICE_CLAUDE: &str = "claude-code";
const SERVICE_CLAUDE_DESKTOP: &str = "claude-code-desktop";
const SERVICE_CODEX_TUI: &str = "codex_cli_rs";
const SERVICE_CODEX_EXEC: &str = "codex_exec";
/// Codex 0.140.0 以降の Apps Server (`codex_apps` 経由の `codex_app_server` 実行
/// バイナリ) が送る OTLP の `service.name`。TUI / Exec と同じ
/// `codex.conversation_starts` / `codex.sse_event` を発行するため、Codex 系の
/// 集計対象に含める。
const SERVICE_CODEX_APP_SERVER: &str = "codex-app-server";
/// Codex MCP Server が送る OTLP の `service.name`。0.146.1 / 0.147.0 の実ログでは
/// process / SQLite 初期化 metrics が観測されているため、他の Codex バイナリと同じ
/// 集計対象として扱う。
const SERVICE_CODEX_MCP_SERVER: &str = "codex_mcp_server";
/// Desktop は `service.name` を製品名へ変えて同じ Codex usage schema を送る。
const SERVICE_CODEX_DESKTOP: &str = "Codex Desktop";
/// リモート実行用 server。実ログでは運用 span のみだが proxy の対象にも含める。
const SERVICE_CODEX_EXEC_SERVER: &str = "codex-exec-server";
const PROVIDER_ANTHROPIC: &str = "anthropic";
const PROVIDER_OPENAI: &str = "OpenAI";
const UNKNOWN: &str = "unknown";

/// OTLP の `service.name` が Codex 系のプロセスかを判定する。
/// 新しい Codex バイナリが増えた場合はここに追加する。
fn is_codex_service(service: &str) -> bool {
    matches!(
        service,
        SERVICE_CODEX_TUI
            | SERVICE_CODEX_EXEC
            | SERVICE_CODEX_APP_SERVER
            | SERVICE_CODEX_MCP_SERVER
            | SERVICE_CODEX_DESKTOP
            | SERVICE_CODEX_EXEC_SERVER
    )
}

/// バケットごとの累計値。エージェントが持たない語彙のフィールドは 0 のままにする
/// (例: Codex の `cost_usd`、Claude の `reasoning_output_tokens`)。
#[derive(Debug, Default, Clone, Serialize)]
pub struct ModelStats {
    pub request_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
}

impl ModelStats {
    fn add(&mut self, sample: &ModelStats) {
        self.request_count = self.request_count.saturating_add(sample.request_count);
        self.input_tokens = self.input_tokens.saturating_add(sample.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(sample.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(sample.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(sample.cache_creation_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(sample.reasoning_output_tokens);
        self.cost_usd = finite_saturating_add_f64(self.cost_usd, sample.cost_usd);
        self.duration_ms = self.duration_ms.saturating_add(sample.duration_ms);
    }

    fn subtract(&mut self, sample: &ModelStats) {
        self.request_count = self.request_count.saturating_sub(sample.request_count);
        self.input_tokens = self.input_tokens.saturating_sub(sample.input_tokens);
        self.output_tokens = self.output_tokens.saturating_sub(sample.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_sub(sample.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_sub(sample.cache_creation_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_sub(sample.reasoning_output_tokens);
        self.cost_usd = (self.cost_usd - sample.cost_usd).max(0.0);
        self.duration_ms = self.duration_ms.saturating_sub(sample.duration_ms);
    }

    fn has_usage(&self) -> bool {
        self.input_tokens != 0
            || self.output_tokens != 0
            || self.cache_read_tokens != 0
            || self.cache_creation_tokens != 0
            || self.reasoning_output_tokens != 0
            || self.cost_usd != 0.0
    }

    /// `request_count` / `duration_ms` も含めた「何か値が入っているか」の判定。
    /// バケット削除条件で使う (`has_usage` は token/cost 系のみ判定するため不十分)。
    fn has_any_value(&self) -> bool {
        self.has_usage() || self.request_count != 0 || self.duration_ms != 0
    }
}

/// 内部集計で `BTreeMap` のキーに使う provider × model × effort の組。
/// 公開せず、シリアライズ用の値型 `BucketStats` 側にも同じ情報を持たせる。
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Bucket {
    provider: String,
    model: String,
    effort: String,
}

impl Bucket {
    fn from_parts(
        provider: impl Into<String>,
        model: impl Into<String>,
        effort: impl Into<String>,
    ) -> Self {
        let provider = non_empty(provider.into());
        let model = non_empty(model.into());
        let effort = non_empty(effort.into());
        Self {
            provider,
            model,
            effort,
        }
    }

    /// シリアライズ出力で使う安定したキー: `provider/model/effort`。
    fn key(&self) -> String {
        format!(
            "{}/{}/{}",
            escape_bucket_component(&self.provider),
            escape_bucket_component(&self.model),
            escape_bucket_component(&self.effort)
        )
    }
}

fn escape_bucket_component(component: &str) -> String {
    // provider/model/effort は外部 telemetry 由来なので `/` を含みうる。
    // 区切り文字と衝突しないよう、`%` も含めて最小限の percent-encode を行う。
    let mut escaped = String::with_capacity(component.len());
    for c in component.chars() {
        match c {
            '%' => escaped.push_str("%25"),
            '/' => escaped.push_str("%2F"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn non_empty(s: String) -> String {
    if s.is_empty() { UNKNOWN.to_string() } else { s }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct AgentStats {
    pub total: ModelStats,
    /// provider/model/effort ごとのバケット。Map のキーは `Bucket::key()`。
    pub buckets: BTreeMap<String, BucketStats>,
}

type UsageBuckets = BTreeMap<String, BucketStats>;

impl AgentStats {
    fn from_buckets(buckets: UsageBuckets) -> Self {
        // 飽和した合計から先行分を引いても、他のモデルの値は復元できない。
        // 取り消しと振り替えを反映した内訳から、表示時にだけ合計を求める。
        let mut total = ModelStats::default();
        for bucket in buckets.values() {
            total.add(&bucket.stats);
        }
        Self { total, buckets }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BucketStats {
    pub provider: String,
    pub model: String,
    pub effort: String,
    #[serde(flatten)]
    pub stats: ModelStats,
}

impl BucketStats {
    fn from_bucket(bucket: &Bucket) -> Self {
        Self {
            provider: bucket.provider.clone(),
            model: bucket.model.clone(),
            effort: bucket.effort.clone(),
            stats: ModelStats::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageSnapshot {
    pub started_at: String,
    pub last_updated: Option<String>,
    pub agents: BTreeMap<String, AgentStats>,
}

#[derive(Debug)]
pub struct Aggregator {
    inner: RwLock<AggregatorInner>,
}

/// CLI と Desktop は同じモデルを使っても別々にログとメトリクスを送る。
/// 片方のログで他方の使用量を取り消したり、モデル名を変更したりしないようにする。
#[derive(Debug, Default)]
struct ClaudeState {
    buckets: UsageBuckets,

    /// Claude モデル名の正規化。Anthropic のログでは `model` から
    /// `claude-opus-4-7` のようにバリアント接尾辞が落ちる一方、対応する
    /// metrics/spans には `claude-opus-4-7[1m]` のような完全名が入る。
    /// metric で観測した完全名を覚えておき、後続のログ側バケットを昇格して
    /// 1M 版と通常版が別集計にならないようにする。
    claude_canonical_models: HashMap<String, String>,

    /// metrics 側で実際に観測した model 名。metrics が接尾辞なしの名前を直接送って
    /// きた場合、その名前は「ログで接尾辞が落ちた表記」ではなく実在する別バリアント
    /// (1M 無効版など) なので、完全名バケットへ昇格・畳み込みしてはいけない。
    /// 単価が異なるため、混ぜるとコスト按分がそのまま誤る。
    claude_metric_models: HashSet<String>,

    /// Claude は API request ログと metrics の両方に token/cost を持つ。
    /// ログは request_id 単位で即時に届き、metrics より新しい分まで含むため、
    /// ログが見えた model/effort ではログを token source として採用する。
    claude_usage_sources: HashMap<ClaudeUsageKey, ClaudeUsageSource>,

    /// metrics を先に計上した後で同じ model/effort の API request ログが届いた場合に、
    /// 二重計上を避けるため取り消す metrics 側の累計 usage。
    /// source key は model 名を bare 化するため 1 key が複数バケット (`claude-opus-5` と
    /// `claude-opus-5[1m]`) に対応しうる。別のバケットに先行分を残さないよう、
    /// 記録したバケットごとに保持して同じ場所から取り消す。
    claude_metric_usage: HashMap<ClaudeUsageKey, BTreeMap<Bucket, ModelStats>>,
}

#[derive(Debug)]
struct AggregatorInner {
    started_at: OffsetDateTime,
    last_updated: Option<OffsetDateTime>,
    claude_cli: ClaudeState,
    claude_desktop: ClaudeState,
    /// 確定分だけを保持し、未確定分は snapshot で合算する。
    codex: UsageBuckets,
    /// 会話 ID がなく effort も不明な分。別サービスの同一モデルと混ぜない。
    codex_legacy: BTreeMap<(String, Bucket), ModelStats>,

    /// `service.name` ごとに最後に観測した Codex セッション情報。
    /// Codex metrics には `conversation.id` / `reasoning_effort` が載らないため、同じ
    /// service の直近セッション値にフォールバックし、別プロセスの effort 混入を防ぐ。
    codex_last_sessions: HashMap<String, CodexSession>,

    /// `conversation.id` ごとの Codex セッション情報。
    /// SSE 完了ログには `conversation.id` が載るため、同時進行のセッションが混ざっても
    /// 最後に見た別セッションの effort へ誤って寄せないようにする。
    codex_sessions: HashMap<String, CodexSession>,

    /// Codex は SSE 完了ログと turn metrics の両方で token usage を出す。
    /// metrics 側に conversation id が無いため、service.name と model の組ごとに
    /// 最初に観測したソースを採用する。同じモデルを使う別サービスの集計には影響させない。
    codex_token_sources: HashMap<(String, String), CodexTokenSource>,

    /// 会話 ID のある SSE で provider または effort が未確定の分。
    codex_pending_sse: PendingSse,
}

/// セッションの補完は会話単位、スナップショットの取得はバケット単位で引く。
/// どちらの操作でも未確定の会話を全件走査しない。
#[derive(Debug, Default)]
struct PendingSse {
    by_conversation: HashMap<String, BTreeMap<Bucket, ModelStats>>,
    totals: BTreeMap<Bucket, PendingTokens>,
}

impl PendingSse {
    fn record(&mut self, id: String, bucket: Bucket, stats: &ModelStats) {
        let entry = self
            .by_conversation
            .entry(id)
            .or_default()
            .entry(bucket.clone())
            .or_default();
        // 会話内で既に飽和している分を小計に重ねて足さない。
        let before = entry.clone();
        entry.add(stats);
        self.totals
            .entry(bucket)
            .or_default()
            .replace(&before, entry);
    }

    fn take(&mut self, id: &str) -> Option<BTreeMap<Bucket, ModelStats>> {
        let entries = self.by_conversation.remove(id)?;
        for (bucket, stats) in &entries {
            if let Some(total) = self.totals.get_mut(bucket) {
                total.replace(stats, &ModelStats::default());
                if *total == PendingTokens::default() {
                    self.totals.remove(bucket);
                }
            }
        }
        Some(entries)
    }
}

/// SSE が持つ 5 種のトークンだけを保持する。1 バケットにつき各会話が最大 u64::MAX、
/// 会話数は usize の範囲なので、u128 の小計なら 64 ビット環境でも振り替え前の値を保てる。
#[derive(Debug, Default, PartialEq, Eq)]
struct PendingTokens {
    input: u128,
    output: u128,
    cache_read: u128,
    cache_creation: u128,
    reasoning: u128,
}

impl PendingTokens {
    fn replace(&mut self, old: &ModelStats, new: &ModelStats) {
        let update = |total: &mut u128, before: u64, after: u64| {
            *total = *total - u128::from(before) + u128::from(after);
        };
        update(&mut self.input, old.input_tokens, new.input_tokens);
        update(&mut self.output, old.output_tokens, new.output_tokens);
        update(
            &mut self.cache_read,
            old.cache_read_tokens,
            new.cache_read_tokens,
        );
        update(
            &mut self.cache_creation,
            old.cache_creation_tokens,
            new.cache_creation_tokens,
        );
        update(
            &mut self.reasoning,
            old.reasoning_output_tokens,
            new.reasoning_output_tokens,
        );
    }

    fn stats(&self) -> ModelStats {
        let cap = |value| u64::try_from(value).unwrap_or(u64::MAX);
        ModelStats {
            input_tokens: cap(self.input),
            output_tokens: cap(self.output),
            cache_read_tokens: cap(self.cache_read),
            cache_creation_tokens: cap(self.cache_creation),
            reasoning_output_tokens: cap(self.reasoning),
            ..Default::default()
        }
    }
}

impl AggregatorInner {
    fn claude_mut(&mut self, service: &str) -> Option<&mut ClaudeState> {
        match service {
            SERVICE_CLAUDE => Some(&mut self.claude_cli),
            SERVICE_CLAUDE_DESKTOP => Some(&mut self.claude_desktop),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct CodexSession {
    conversation_id: String,
    provider: String,
    model: String,
    effort: String,
    /// provider が `codex.conversation_starts` 由来で確定しているか。
    /// `handle_responses` span から合成した session は provider を持たず既定値
    /// (OpenAI) を置くだけなので false。暫定 provider を確定扱いにすると、
    /// 後から非既定 provider の session が届いても SSE usage を移せなくなる。
    provider_confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexTokenSource {
    Logs,
    Metrics,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClaudeUsageKey {
    model: String,
    effort: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeUsageSource {
    Logs,
    Metrics,
}

impl Aggregator {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(AggregatorInner {
                started_at: OffsetDateTime::now_utc(),
                last_updated: None,
                claude_cli: ClaudeState::default(),
                claude_desktop: ClaudeState::default(),
                codex: UsageBuckets::new(),
                codex_legacy: BTreeMap::new(),
                codex_last_sessions: HashMap::new(),
                codex_sessions: HashMap::new(),
                codex_token_sources: HashMap::new(),
                codex_pending_sse: PendingSse::default(),
            }),
        }
    }

    /// log events を取り込む。Claude はログから `request_count` と `duration_ms` を補い、
    /// Codex は `effort` 補完用のセッション情報と、実ログで metrics より多く観測できる
    /// SSE 完了ログの token usage を取り込む。
    pub fn ingest_logs(&self, req: &ExportLogsServiceRequest) -> usize {
        let mut count = 0;
        // poison は「以前どこかで panic した」記録でしかない。ここで panic を
        // 再生産すると、以後すべての batch が handler ごと落ちて受信不能になる。
        // 集計が多少不正確になるより、受け続けて JSONL を保存する方を優先する。
        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        for resource_logs in &req.resource_logs {
            let service = service_name(resource_logs.resource.as_ref());
            for scope_logs in &resource_logs.scope_logs {
                for log in &scope_logs.log_records {
                    if let Some(claude) = g.claude_mut(service)
                        && let Some((bucket, request_stats, usage_stats)) =
                            extract_claude_api_request_meta(claude, log)
                    {
                        record_into(&mut claude.buckets, &bucket, &request_stats);
                        record_claude_log_usage(claude, &bucket, &usage_stats);
                        g.last_updated = Some(OffsetDateTime::now_utc());
                        count += 1;
                        continue;
                    }
                    if !is_codex_service(service) {
                        continue;
                    }
                    let name = codex_log_event_name(log);
                    // 遅着したセッションで内訳が変わった時もサマリーを出す。
                    if name == Some("codex.conversation_starts")
                        && let Some(session) = extract_session_from_attrs(&log.attributes)
                        && update_codex_session(&mut g, service, session)
                    {
                        count += 1;
                    }
                    if name == Some("codex.sse_event")
                        && let Some(parsed) =
                            extract_codex_sse_response_completed(&g, service, &log.attributes)
                    {
                        let CodexSseExtraction {
                            bucket,
                            stats,
                            pending_conversation_id,
                        } = parsed;
                        let source_key = codex_token_source_key(service, &bucket.model);
                        if g.codex_token_sources.get(&source_key)
                            != Some(&CodexTokenSource::Metrics)
                        {
                            g.last_updated = Some(OffsetDateTime::now_utc());
                            if let Some(cid) = pending_conversation_id {
                                g.codex_pending_sse.record(cid, bucket, &stats);
                            } else {
                                record_codex_usage(&mut g, service, bucket, &stats);
                            }
                            g.codex_token_sources
                                .insert(source_key, CodexTokenSource::Logs);
                            count += 1;
                        }
                    }
                }
            }
        }
        count
    }

    /// trace spans を取り込む。Codex のセッション情報は `session_init` 上の
    /// `codex.conversation_starts` span event としても届くため、ここから
    /// `reasoning_effort` を回収する。token/cost の計上は別経路に寄せる。
    ///
    /// 戻り値は、セッション情報の更新で累計の内訳が変わった (暫定バケットの usage を確定
    /// バケットへ移した) 件数。Codex は `handle_responses` span を 1 日に数万件送り、
    /// effort を記録し直すだけの span では累計は変わらない。それまで数えると、`--summary` が
    /// trace batch ごとに同じ累計を出し続ける。
    pub fn ingest_traces(&self, req: &ExportTraceServiceRequest) -> usize {
        // Codex 以外の span しか無い batch では排他 lock を取らない。Claude Code は
        // 2.1.278 以降 `claude_code.llm_request` / `claude_code.tool` などの span を
        // 大量に送るが、token usage は `claude_code.api_request` ログ側で計上するため
        // ここでは集計対象外になる。それらで毎 batch write lock を取ると、`/stats` の
        // snapshot と並行 batch の ingest がその間ずっと待たされる。
        if !req
            .resource_spans
            .iter()
            .any(|rs| is_codex_service(service_name(rs.resource.as_ref())))
        {
            return 0;
        }
        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let mut session_updates = 0;
        for resource_spans in &req.resource_spans {
            let service = service_name(resource_spans.resource.as_ref());
            if !is_codex_service(service) {
                continue;
            }
            for scope_spans in &resource_spans.scope_spans {
                for span in &scope_spans.spans {
                    for ev in &span.events {
                        if otel_event_matches(&ev.name, &ev.attributes, "codex.conversation_starts")
                            && let Some(session) = extract_session_from_attrs(&ev.attributes)
                            && update_codex_session(&mut g, service, session)
                        {
                            session_updates += 1;
                        }
                    }
                    // `codex.conversation_starts` が落ちても、同じジョブの後続実行では
                    // `handle_responses` span に effort が残るため、そこから補完する。
                    if span.name == "handle_responses"
                        && update_codex_effort_from_request_attrs(&mut g, service, &span.attributes)
                    {
                        session_updates += 1;
                    }
                }
            }
        }
        // spans 自体は usage stats のサンプルではない。セッション情報の更新で累計の内訳が
        // 変わった時だけ >0 を返し、呼び出し側が必要に応じてサマリーを出せるようにする。
        session_updates
    }

    /// metric data を取り込む。Claude の token/cost と Codex の duration/request count
    /// はここで集計する。temporality は DELTA のみ扱い、CUMULATIVE は再起動をまたいだ
    /// 状態保持が必要になるため警告して破棄する。
    pub fn ingest_metrics(&self, req: &ExportMetricsServiceRequest) -> usize {
        let mut count = 0;
        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        for resource_metrics in &req.resource_metrics {
            let service_str = service_name(resource_metrics.resource.as_ref());
            for scope_metrics in &resource_metrics.scope_metrics {
                for metric in &scope_metrics.metrics {
                    if let Some(claude) = g.claude_mut(service_str) {
                        count += match metric.name.as_str() {
                            "claude_code.token.usage" => ingest_claude_token(claude, metric),
                            "claude_code.cost.usage" => ingest_claude_cost(claude, metric),
                            _ => 0,
                        };
                    } else if is_codex_service(service_str) {
                        count += match metric.name.as_str() {
                            "codex.turn.token_usage" => {
                                ingest_codex_token(&mut g, service_str, metric)
                            }
                            "codex.conversation.turn.count" => {
                                ingest_codex_turn_count(&mut g, service_str, metric)
                            }
                            "codex.turn.e2e_duration_ms" => {
                                ingest_codex_duration(&mut g, service_str, metric)
                            }
                            _ => 0,
                        };
                    }
                }
            }
        }
        if count > 0 {
            g.last_updated = Some(OffsetDateTime::now_utc());
        }
        count
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        // 公開するエージェント名とバケットのキーは従来どおり。集計中の状態は混ぜない。
        let mut claude = g.claude_cli.buckets.clone();
        for (key, bucket) in &g.claude_desktop.buckets {
            claude
                .entry(key.clone())
                .and_modify(|entry| entry.stats.add(&bucket.stats))
                .or_insert_with(|| bucket.clone());
        }
        // 未確定分も表示するが、飽和した表示値を後の振り替えには使わない。
        let mut codex = g.codex.clone();
        for ((_, bucket), stats) in &g.codex_legacy {
            record_into(&mut codex, bucket, stats);
        }
        for (bucket, total) in &g.codex_pending_sse.totals {
            record_into(&mut codex, bucket, &total.stats());
        }
        let (started_at, last_updated) = (g.started_at, g.last_updated);
        drop(g);

        let mut agents = BTreeMap::new();
        for (name, buckets) in [(AGENT_CLAUDE, claude), (AGENT_CODEX, codex)] {
            if !buckets.is_empty() {
                agents.insert(name.to_string(), AgentStats::from_buckets(buckets));
            }
        }
        UsageSnapshot {
            started_at: format_rfc3339(started_at),
            last_updated: last_updated.map(format_rfc3339),
            agents,
        }
    }
}

impl Default for Aggregator {
    fn default() -> Self {
        Self::new()
    }
}

fn record_into(buckets: &mut UsageBuckets, bucket: &Bucket, stats: &ModelStats) {
    let entry = buckets
        .entry(bucket.key())
        .or_insert_with(|| BucketStats::from_bucket(bucket));
    entry.stats.add(stats);
}

fn subtract_from(buckets: &mut UsageBuckets, bucket: &Bucket, stats: &ModelStats) {
    let key = bucket.key();
    if let Some(bucket_stats) = buckets.get_mut(&key) {
        bucket_stats.stats.subtract(stats);
        // 値のないバケットは /stats とサマリーに残さない。
        if !bucket_stats.stats.has_any_value() {
            buckets.remove(&key);
        }
    }
}

fn record_claude_log_usage(g: &mut ClaudeState, bucket: &Bucket, stats: &ModelStats) {
    if !stats.has_usage() {
        return;
    }
    let source_key = claude_usage_source_key(&bucket.model, &bucket.effort);
    if g.claude_usage_sources.get(&source_key) == Some(&ClaudeUsageSource::Metrics)
        && let Some(per_bucket) = g.claude_metric_usage.remove(&source_key)
    {
        for (metric_bucket, metric_stats) in per_bucket {
            subtract_from(&mut g.buckets, &metric_bucket, &metric_stats);
        }
    }
    record_into(&mut g.buckets, bucket, stats);
    g.claude_usage_sources
        .insert(source_key, ClaudeUsageSource::Logs);
}

fn record_claude_metric_usage(g: &mut ClaudeState, bucket: &Bucket, stats: &ModelStats) -> bool {
    if !stats.has_usage() {
        return false;
    }
    let source_key = claude_usage_source_key(&bucket.model, &bucket.effort);
    if g.claude_usage_sources.get(&source_key) == Some(&ClaudeUsageSource::Logs) {
        return false;
    }
    record_into(&mut g.buckets, bucket, stats);
    g.claude_usage_sources
        .insert(source_key.clone(), ClaudeUsageSource::Metrics);
    g.claude_metric_usage
        .entry(source_key)
        .or_default()
        .entry(bucket.clone())
        .or_default()
        .add(stats);
    true
}

/// `claude_code.api_request` は `request_count` (1) と `duration_ms` を持つが、
/// `model` 属性から `[1m]` のようなバリアント接尾辞が落ちる。過去に観測した完全名へ
/// 戻して、metrics と同じバケットに入るようにする。
fn extract_claude_api_request_meta(
    g: &ClaudeState,
    log: &LogRecord,
) -> Option<(Bucket, ModelStats, ModelStats)> {
    let body = log.body.as_ref()?.value.as_ref()?;
    let body_str = match body {
        OtlpValue::StringValue(s) => s.as_str(),
        _ => return None,
    };
    if body_str != "claude_code.api_request" {
        return None;
    }
    let attrs = &log.attributes;
    let raw_model = string_attr(attrs, "model").unwrap_or_default();
    let model = canonical_claude_model(g, raw_model);
    let effort = string_attr(attrs, "effort")
        .map(str::to_string)
        .unwrap_or_default();
    let request_stats = ModelStats {
        request_count: 1,
        duration_ms: int_attr(attrs, "duration_ms").unwrap_or(0).max(0) as u64,
        ..Default::default()
    };
    let usage_stats = ModelStats {
        input_tokens: u64_attr(attrs, "input_tokens"),
        output_tokens: u64_attr(attrs, "output_tokens"),
        cache_read_tokens: u64_attr(attrs, "cache_read_tokens"),
        cache_creation_tokens: u64_attr(attrs, "cache_creation_tokens"),
        cost_usd: f64_attr(attrs, "cost_usd").unwrap_or(0.0).max(0.0),
        ..Default::default()
    };
    Some((
        Bucket::from_parts(PROVIDER_ANTHROPIC, model, effort),
        request_stats,
        usage_stats,
    ))
}

/// 1 件のログから論理名を 1 つだけ選ぶ。トップレベルにはソース位置が入ることも
/// あるため、Codex のイベント名がなければ旧形式の文字列本文まで確認する。
fn codex_log_event_name(log: &LogRecord) -> Option<&str> {
    if let Some(name) = string_attr(&log.attributes, "event.name").filter(|s| !s.is_empty()) {
        return Some(name);
    }
    if log.event_name.starts_with("codex.") {
        return Some(&log.event_name);
    }
    match log.body.as_ref()?.value.as_ref()? {
        OtlpValue::StringValue(name) => Some(name),
        _ => None,
    }
}

/// tracing の event 名は exporter によって論理名そのもの、または Rust のソース位置になる。
/// 後者では論理名が `event.name` 属性へ入るため、両方の表現を同じ event として扱う。
fn otel_event_matches(name: &str, attrs: &[KeyValue], expected: &str) -> bool {
    name == expected || string_attr(attrs, "event.name") == Some(expected)
}

fn extract_session_from_attrs(attrs: &[KeyValue]) -> Option<CodexSession> {
    let conversation_id = string_attr(attrs, "conversation.id")
        .map(str::to_string)
        .unwrap_or_default();
    let provider_attr = string_attr(attrs, "provider_name").filter(|value| !value.is_empty());
    let provider = provider_attr.unwrap_or(PROVIDER_OPENAI).to_string();
    let model = string_attr(attrs, "model")
        .map(str::to_string)
        .unwrap_or_default();
    let effort = string_attr(attrs, "reasoning_effort")
        .map(str::to_string)
        .unwrap_or_default();
    if conversation_id.is_empty() && model.is_empty() && effort.is_empty() {
        return None;
    }
    Some(CodexSession {
        conversation_id,
        provider,
        model,
        effort,
        provider_confirmed: provider_attr.is_some(),
    })
}

struct CodexSseExtraction {
    bucket: Bucket,
    stats: ModelStats,
    /// `conversation.id` 付きで届き、provider / effort が未確定の場合に `Some(id)` を
    /// 返す。後続の `update_codex_session` で当該 conversation の usage だけを切り出し、
    /// 確定した provider / effort バケットへ移すために使う。
    pending_conversation_id: Option<String>,
}

fn extract_codex_sse_response_completed(
    g: &AggregatorInner,
    service: &str,
    attrs: &[KeyValue],
) -> Option<CodexSseExtraction> {
    if string_attr(attrs, "event.kind") != Some("response.completed") {
        return None;
    }

    let input_tokens = u64_attr(attrs, "input_token_count");
    let output_tokens = u64_attr(attrs, "output_token_count");
    let cache_read_tokens = u64_attr(attrs, "cached_token_count");
    let cache_write_tokens = u64_attr(attrs, "cache_write_token_count");
    let reasoning_output_tokens = u64_attr(attrs, "reasoning_token_count");
    let tool_tokens = u64_attr(attrs, "tool_token_count");
    // 実ログでは tool context だけの完了イベントが先に届く。turn metrics と
    // `handle_responses` span usage には含まれないため、usage としては数えない。
    if input_tokens != 0
        && input_tokens == tool_tokens
        && output_tokens == 0
        && cache_read_tokens == 0
        && cache_write_tokens == 0
        && reasoning_output_tokens == 0
    {
        return None;
    }
    if input_tokens == 0
        && output_tokens == 0
        && cache_read_tokens == 0
        && cache_write_tokens == 0
        && reasoning_output_tokens == 0
    {
        return None;
    }

    // `conversation.id` がある SSE は、その conversation の session にだけ紐付ける。
    // 未受信の場合に `codex_last_session` へフォールバックすると、並行/継続 conversation の
    // effort を誤って付与する恐れがある。id が無い古い telemetry のみ last session を使う。
    let conversation_id = string_attr(attrs, "conversation.id").map(str::to_string);
    let has_conversation_id = conversation_id.as_deref().is_some_and(|id| !id.is_empty());
    let session = if has_conversation_id {
        codex_session_for_attrs(g, attrs)
    } else {
        codex_last_session(g, service)
    };
    let model = string_attr(attrs, "model")
        .filter(|model| !model.is_empty())
        .or_else(|| string_attr(attrs, "slug").filter(|slug| !slug.is_empty()))
        .map(str::to_string)
        .or_else(|| session.map(|s| s.model.clone()))
        .unwrap_or_default();
    let stats = ModelStats {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens: cache_write_tokens,
        reasoning_output_tokens,
        ..Default::default()
    };
    // Codex 0.144.1 以降の response.completed は、session と同じ effort を
    // `model_reasoning_effort` に直接載せる。実ログで両者が一致することを確認済みなので、
    // response 単位の値を優先し、session 未着でも high / xhigh を保持する。
    let effort = string_attr(attrs, "model_reasoning_effort")
        .filter(|effort| !effort.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| codex_effort_from_session(session));
    let bucket = Bucket::from_parts(codex_provider_from_session(session), model, effort);
    // session 未着時は provider が暫定値になるため、effort を直接取得できた場合も pending
    // に積む。ID のない旧形式では同じサービスの unknown 分だけを後から移す。
    // `handle_responses` span から合成しただけの session も provider が暫定値なので、
    // provider と effort の両方が確定するまで pending を維持する。
    let pending_conversation_id = if has_conversation_id
        && (session.is_none_or(|s| !s.provider_confirmed) || bucket.effort == UNKNOWN)
    {
        conversation_id
    } else {
        None
    };
    Some(CodexSseExtraction {
        bucket,
        stats,
        pending_conversation_id,
    })
}

/// Claude metric の data point の model 名を、バケットと同じ正規化 (空なら unknown) で返し、
/// metrics が送ってきた名前として登録する。
///
/// 登録とバケットで名前がずれると、`unknown[1m]` の metric が model 属性の無い metric の
/// `unknown` バケットを畳み込む一方、取り消し用の記録は `unknown` のまま残る。その後ログで
/// token source が切り替わると、中身の無いバケットから引いて `total` だけが減り、
/// `total == Σbuckets` が崩れる。
fn claude_metric_model(g: &mut ClaudeState, point: &NumberDataPoint) -> Option<String> {
    // 欠測点では値だけでなく、既存バケットを移すモデル名の登録も行わない。
    if has_no_recorded_value(point.flags) {
        return None;
    }
    let model = non_empty(
        string_attr(&point.attributes, "model")
            .unwrap_or_default()
            .to_string(),
    );
    register_canonical_claude_model(g, &model);
    Some(model)
}

fn ingest_claude_token(g: &mut ClaudeState, metric: &Metric) -> usize {
    let Some(MetricData::Sum(sum)) = metric.data.as_ref() else {
        return 0;
    };
    if !is_delta_temporality(sum.aggregation_temporality, &metric.name) {
        return 0;
    }
    let mut hits = 0;
    for dp in &sum.data_points {
        let Some(model) = claude_metric_model(g, dp) else {
            continue;
        };
        let effort = string_attr(&dp.attributes, "effort")
            .map(str::to_string)
            .unwrap_or_default();
        let typ = string_attr(&dp.attributes, "type").unwrap_or("");
        let value = number_value_as_u64(dp);
        let mut stats = ModelStats::default();
        match typ {
            "input" => stats.input_tokens = value,
            "output" => stats.output_tokens = value,
            "cacheRead" => stats.cache_read_tokens = value,
            "cacheCreation" => stats.cache_creation_tokens = value,
            _ => continue,
        }
        let bucket = Bucket::from_parts(PROVIDER_ANTHROPIC, model, effort);
        if record_claude_metric_usage(g, &bucket, &stats) {
            hits += 1;
        }
    }
    hits
}

fn ingest_claude_cost(g: &mut ClaudeState, metric: &Metric) -> usize {
    let Some(MetricData::Sum(sum)) = metric.data.as_ref() else {
        return 0;
    };
    if !is_delta_temporality(sum.aggregation_temporality, &metric.name) {
        return 0;
    }
    let mut hits = 0;
    for dp in &sum.data_points {
        let Some(model) = claude_metric_model(g, dp) else {
            continue;
        };
        let effort = string_attr(&dp.attributes, "effort")
            .map(str::to_string)
            .unwrap_or_default();
        let stats = ModelStats {
            cost_usd: number_value_as_f64(dp),
            ..Default::default()
        };
        let bucket = Bucket::from_parts(PROVIDER_ANTHROPIC, model, effort);
        if record_claude_metric_usage(g, &bucket, &stats) {
            hits += 1;
        }
    }
    hits
}

fn ingest_codex_token(g: &mut AggregatorInner, service: &str, metric: &Metric) -> usize {
    let Some(MetricData::Histogram(hist)) = metric.data.as_ref() else {
        return 0;
    };
    if !is_delta_temporality(hist.aggregation_temporality, &metric.name) {
        return 0;
    }
    let mut hits = 0;
    for dp in &hist.data_points {
        let model = string_attr(&dp.attributes, "model")
            .map(str::to_string)
            .unwrap_or_default();
        let source_key = codex_token_source_key(service, &model);
        if g.codex_token_sources.get(&source_key) == Some(&CodexTokenSource::Logs) {
            continue;
        }
        let token_type = string_attr(&dp.attributes, "token_type").unwrap_or("");
        let provider = codex_provider(g, service);
        let effort = codex_effort(g, service);
        let value = histogram_sum_as_u64(dp);
        let mut stats = ModelStats::default();
        match token_type {
            "input" => stats.input_tokens = value,
            "output" => stats.output_tokens = value,
            "cached_input" => stats.cache_read_tokens = value,
            "cache_write_input" => stats.cache_creation_tokens = value,
            "reasoning_output" => stats.reasoning_output_tokens = value,
            // `total` は他の token 種別と重複するため無視する。
            _ => continue,
        }
        if value == 0 {
            // usage を持たない data point (実ログの `cache_write_input=0` や、
            // `sum` を省略した histogram) で token source を Metrics に固定すると、
            // 以降その model の SSE 完了ログを恒久的に取り込めなくなる。
            // Claude 側の `has_usage()` ガードと挙動を揃える。
            continue;
        }
        let bucket = Bucket::from_parts(provider, model, effort);
        record_codex_usage(g, service, bucket, &stats);
        g.codex_token_sources
            .insert(source_key, CodexTokenSource::Metrics);
        hits += 1;
    }
    hits
}

fn ingest_codex_turn_count(g: &mut AggregatorInner, service: &str, metric: &Metric) -> usize {
    let Some(MetricData::Sum(sum)) = metric.data.as_ref() else {
        return 0;
    };
    if !is_delta_temporality(sum.aggregation_temporality, &metric.name) {
        return 0;
    }
    let mut hits = 0;
    for dp in &sum.data_points {
        let model = string_attr(&dp.attributes, "model")
            .map(str::to_string)
            .unwrap_or_default();
        let provider = codex_provider(g, service);
        let effort = codex_effort(g, service);
        let request_count = number_value_as_u64(dp);
        if request_count == 0 {
            // 0 件の data point で空バケットを作ると `/stats` と summary に
            // 値を持たない provider/model/effort が並ぶ。
            continue;
        }
        let stats = ModelStats {
            request_count,
            ..Default::default()
        };
        let bucket = Bucket::from_parts(provider, model, effort);
        record_codex_usage(g, service, bucket, &stats);
        hits += 1;
    }
    hits
}

fn ingest_codex_duration(g: &mut AggregatorInner, service: &str, metric: &Metric) -> usize {
    let Some(MetricData::Histogram(hist)) = metric.data.as_ref() else {
        return 0;
    };
    if !is_delta_temporality(hist.aggregation_temporality, &metric.name) {
        return 0;
    }
    let mut hits = 0;
    for dp in &hist.data_points {
        let model = string_attr(&dp.attributes, "model")
            .map(str::to_string)
            .unwrap_or_default();
        let provider = codex_provider(g, service);
        let effort = codex_effort(g, service);
        let duration_ms = histogram_sum_as_u64(dp);
        if duration_ms == 0 {
            // 同上。`sum` 省略の histogram で空バケットを作らない。
            continue;
        }
        let stats = ModelStats {
            duration_ms,
            ..Default::default()
        };
        let bucket = Bucket::from_parts(provider, model, effort);
        record_codex_usage(g, service, bucket, &stats);
        hits += 1;
    }
    hits
}

fn codex_last_session<'a>(g: &'a AggregatorInner, service: &str) -> Option<&'a CodexSession> {
    g.codex_last_sessions.get(service)
}

fn codex_provider(g: &AggregatorInner, service: &str) -> String {
    codex_provider_from_session(codex_last_session(g, service))
}

fn codex_effort(g: &AggregatorInner, service: &str) -> String {
    codex_effort_from_session(codex_last_session(g, service))
}

fn codex_provider_from_session(session: Option<&CodexSession>) -> String {
    session
        .map(|s| s.provider.clone())
        .unwrap_or_else(|| PROVIDER_OPENAI.to_string())
}

fn codex_effort_from_session(session: Option<&CodexSession>) -> String {
    session.map(|s| s.effort.clone()).unwrap_or_default()
}

fn codex_session_for_attrs<'a>(
    g: &'a AggregatorInner,
    attrs: &[KeyValue],
) -> Option<&'a CodexSession> {
    let conversation_id = string_attr(attrs, "conversation.id")?;
    if conversation_id.is_empty() {
        return None;
    }
    g.codex_sessions.get(conversation_id)
}

fn codex_token_source_key(service: &str, model: &str) -> (String, String) {
    (service.to_string(), non_empty(model.to_string()))
}

fn claude_usage_source_key(model: &str, effort: &str) -> ClaudeUsageKey {
    let bare_model = model.split_once('[').map(|(bare, _)| bare).unwrap_or(model);
    ClaudeUsageKey {
        model: non_empty(bare_model.to_string()),
        effort: non_empty(effort.to_string()),
    }
}

/// セッション情報を更新し、累計の内訳が変わった (pending を確定バケットへ移した) かを返す。
fn update_codex_session(g: &mut AggregatorInner, service: &str, session: CodexSession) -> bool {
    update_codex_session_with_last(g, service, session, true)
}

/// `update_last=false` のときは当該 service の last session を更新しない。
/// `conversation.id` 付きの effort 補完が別 conversation の last session を上書きするのを防ぐ
/// ためのフック。conversation.id を持たない後続 metric の effort バケットが、無関係な
/// conversation の span に引きずられないようにする (AGENTS.md の方針)。
///
/// 戻り値は、累計の内訳が変わったか。session の記録を書き換えただけでは snapshot も
/// summary も変わらないので数えない。
fn update_codex_session_with_last(
    g: &mut AggregatorInner,
    service: &str,
    mut session: CodexSession,
    update_last: bool,
) -> bool {
    // `extract_session_from_attrs` は欠けた属性を空文字で埋めるため、`conversation.id`
    // だけを持つ `conversation_starts` (resume や属性欠落時に実在する) が成立する。
    // それをそのまま insert すると、`handle_responses` span から回収済みの
    // model / effort や確定済み provider を空文字で消してしまい、以降の usage が
    // `unknown` バケットへ落ちる。非空の新しい値は従来どおり勝たせる。
    if !session.conversation_id.is_empty()
        && let Some(prev) = g.codex_sessions.get(&session.conversation_id)
    {
        if session.model.is_empty() {
            session.model = prev.model.clone();
        }
        if session.effort.is_empty() {
            session.effort = prev.effort.clone();
        }
        if !session.provider_confirmed && prev.provider_confirmed {
            session.provider = prev.provider.clone();
            session.provider_confirmed = true;
        }
    }
    let moved = if session.conversation_id.is_empty() {
        resolve_codex_legacy(g, service, &session)
    } else {
        let moved = merge_codex_pending_sse(g, &session);
        g.codex_sessions
            .insert(session.conversation_id.clone(), session.clone());
        moved
    };
    if update_last {
        g.codex_last_sessions.insert(service.to_string(), session);
    }
    moved
}

/// 会話 ID のないメトリクスと旧形式の SSE は、同じサービスのセッションだけで補完する。
fn record_codex_usage(g: &mut AggregatorInner, service: &str, bucket: Bucket, stats: &ModelStats) {
    if bucket.effort == UNKNOWN {
        g.codex_legacy
            .entry((service.to_string(), bucket))
            .or_default()
            .add(stats);
    } else {
        record_into(&mut g.codex, &bucket, stats);
    }
}

fn resolve_codex_legacy(g: &mut AggregatorInner, service: &str, session: &CodexSession) -> bool {
    // モデルが不明な場合、無関係な unknown バケットを動かさない。
    if session.model.is_empty() || session.effort.is_empty() || session.effort == UNKNOWN {
        return false;
    }
    let from = Bucket::from_parts(&session.provider, &session.model, UNKNOWN);
    let Some(stats) = g.codex_legacy.remove(&(service.to_string(), from)) else {
        return false;
    };
    let to = Bucket::from_parts(&session.provider, &session.model, &session.effort);
    record_into(&mut g.codex, &to, &stats);
    true
}

/// 対象の会話だけを取り出し、内訳が変わったときに限りサマリーを更新する。
/// セッションのモデル名は欠けることがあるので、SSE のモデル名をそのまま使う。
fn merge_codex_pending_sse(g: &mut AggregatorInner, session: &CodexSession) -> bool {
    let Some(entries) = g.codex_pending_sse.take(&session.conversation_id) else {
        return false;
    };
    let mut moved = false;
    for (from, stats) in entries {
        // SSE 自身が持つ effort を優先する。provider の確定は effort と独立に扱う。
        let effort = if from.effort == UNKNOWN {
            &session.effort
        } else {
            &from.effort
        };
        let to = Bucket::from_parts(&session.provider, &from.model, effort);
        moved |= from != to;
        if session.provider_confirmed && to.effort != UNKNOWN {
            record_into(&mut g.codex, &to, &stats);
        } else {
            // 付け替え先が同じバケットになる場合も、未処理の分を消さずに合算する。
            g.codex_pending_sse
                .record(session.conversation_id.clone(), to, &stats);
        }
    }
    moved
}

/// `codex.conversation_starts` が欠けた時の effort 補完元。
/// `codex.request.*` は OTel semantic convention ではなく Codex CLI 内部の
/// telemetry なので、対象は `handle_responses` spans に限定し、`effort` だけを更新する
/// (provider/model は `conversation_starts` または metric data point 側に任せる)。
///
/// span 側に `conversation.id` がある場合は、その conversation の既知 session の effort
/// だけを更新する。同じ service の last session を黙って上書きすると、並行する別
/// conversation の effort バケットへ値を寄せてしまう。`conversation.id` が無い span は
/// `update_codex_last_effort` で service 単位の fallback だけを更新する。
///
/// 戻り値は、累計の内訳が変わった (pending を確定バケットへ移した) か。effort を記録し直す
/// だけでは snapshot も summary も変わらないので数えない。
fn update_codex_effort_from_request_attrs(
    g: &mut AggregatorInner,
    service: &str,
    attrs: &[KeyValue],
) -> bool {
    let Some(effort) = string_attr(attrs, "codex.request.reasoning_effort") else {
        return false;
    };
    if effort.is_empty() {
        return false;
    }
    let Some(cid) = string_attr(attrs, "conversation.id").filter(|id| !id.is_empty()) else {
        return update_codex_last_effort(g, service, effort);
    };
    let session = match g.codex_sessions.get(cid).cloned() {
        Some(mut session) => {
            session.effort = effort.to_string();
            session
        }
        None => CodexSession {
            conversation_id: cid.to_string(),
            provider: PROVIDER_OPENAI.to_string(),
            model: string_attr(attrs, "model")
                .map(str::to_string)
                .unwrap_or_default(),
            effort: effort.to_string(),
            // span は provider を運ばないため、ここでの provider は暫定値。
            provider_confirmed: false,
        },
    };
    // conversation.id がある span は、その conversation の session の effort だけを更新する。
    // 同じ service の別 conversation の last session を上書きすると、conversation.id を持たない
    // 後続 metric の effort バケットが無関係な conversation に引きずられる。同じ service の
    // last session と同一 conversation のときだけ last も更新する。
    // ただし当該 service の初回 seed は上書きにあたらず、ここで設定しないと後続 metric が
    // effort=unknown に落ちるため、last session を seed する。
    let update_last = codex_last_session(g, service)
        .is_none_or(|last| last.conversation_id == session.conversation_id);
    update_codex_session_with_last(g, service, session, update_last)
}

/// `conversation.id` を持たない `handle_responses` span の effort を、同じ service の
/// fallback (last session) にだけ反映する。戻り値は累計の内訳が変わったか (旧形式の
/// unknown バケットを移した時だけ true。effort を記録し直すだけでは累計は変わらない)。
///
/// Codex 0.163.0 の `handle_responses` span は `conversation.id` を持たない (親の
/// `codex.sampling` span が持つ)。どの conversation の span か分からないので、
/// conversation ごとの session と pending には書き戻さない。同じ service で effort の違う
/// conversation が並行していると、別 conversation の記録を書き換えてしまうため。
/// SSE 完了ログは自身の `model_reasoning_effort` を優先するので、そちらを token source に
/// した model の振り分けには影響しない。
fn update_codex_last_effort(g: &mut AggregatorInner, service: &str, effort: &str) -> bool {
    let mut last = codex_last_session(g, service)
        .cloned()
        .unwrap_or_else(|| CodexSession {
            conversation_id: String::new(),
            provider: PROVIDER_OPENAI.to_string(),
            model: String::new(),
            effort: String::new(),
            provider_confirmed: false,
        });
    if last.effort == effort {
        return false;
    }
    last.effort = effort.to_string();
    // ID 付きセッションは、どの会話の span か分からない限り補完しない。
    let moved = last.conversation_id.is_empty() && resolve_codex_legacy(g, service, &last);
    g.codex_last_sessions.insert(service.to_string(), last);
    moved
}

/// Anthropic logs では `claude-opus-4-7`、metrics/spans では
/// `claude-opus-4-7[1m]` のように報告される。`[` より前を bare name として扱い、
/// 完全名を覚えて後続ログを metrics と同じバケットへ寄せる。
fn register_canonical_claude_model(g: &mut ClaudeState, full: &str) {
    if !full.is_empty() {
        // この関数は metrics 経路からしか呼ばれない。metrics が送ってきた名前を
        // 覚えておき、同名がログにも出たときに別バリアントへ昇格させないようにする。
        g.claude_metric_models.insert(full.to_string());
    }
    let bare = match full.find('[') {
        Some(i) => &full[..i],
        None => full,
    };
    if bare.is_empty() || bare == full {
        // 正規化すべき接尾辞がないため、追加で覚えるものはない。
        if !full.is_empty() {
            g.claude_canonical_models
                .entry(full.to_string())
                .or_insert_with(|| full.to_string());
        }
        return;
    }
    let bare = bare.to_string();
    if g.claude_metric_models.contains(&bare) {
        // metrics が接尾辞なしの名前も直接送っている = 1M 無効版などが実在する。
        // 単価が違うので完全名バケットへ畳み込まない。
        return;
    }
    let already = g.claude_canonical_models.get(&bare).cloned();
    if already.as_deref() == Some(full) {
        return;
    }
    g.claude_canonical_models
        .insert(bare.clone(), full.to_string());
    // bare name のバケットが先に作られていた場合は、snapshot に重複表示されないよう
    // 完全名のバケットへ統合する。
    merge_bare_into_full(&mut g.buckets, &bare, full);
}

fn merge_bare_into_full(buckets: &mut UsageBuckets, bare: &str, full: &str) {
    // Claude のバケットは provider が常に anthropic で、key は各 component を escape して
    // `/` で連結している。`anthropic/<bare>/` で始まる key が、ちょうど bare 名のバケット。
    // 全バケットをなめると、異なる model 名を大量に含む batch で O(n²) になる
    // (レビューでの実測: 1 request の 16,000 model で 2 秒、その間 write lock を持つ)。
    let prefix = format!(
        "{}/{}/",
        escape_bucket_component(PROVIDER_ANTHROPIC),
        escape_bucket_component(bare)
    );
    let bare_keys: Vec<String> = buckets
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .map(|(key, _)| key.clone())
        .collect();
    for bare_key in bare_keys {
        let Some(bare_stats) = buckets.remove(&bare_key) else {
            continue;
        };
        // bucket key は外部入力の `/` と `%` を percent-encode しているため、文字列を
        // 分解・置換せず、保持している構造化 metadata から完全名の key を再生成する。
        let full_bucket = Bucket::from_parts(
            bare_stats.provider.clone(),
            full.to_string(),
            bare_stats.effort.clone(),
        );
        record_into(buckets, &full_bucket, &bare_stats.stats);
    }
}

fn canonical_claude_model(g: &ClaudeState, raw: &str) -> String {
    if g.claude_metric_models.contains(raw) {
        // metrics が同じ名前を直接送っているなら、接尾辞が落ちた表記ではなく
        // 実在する別バリアント。昇格させると単価の違う usage が混ざる。
        return raw.to_string();
    }
    g.claude_canonical_models
        .get(raw)
        .cloned()
        .unwrap_or_else(|| raw.to_string())
}

fn is_delta_temporality(temporality: i32, metric_name: &str) -> bool {
    let Ok(t) = AggregationTemporality::try_from(temporality) else {
        tracing::debug!(metric = metric_name, temporality, "unknown temporality");
        return false;
    };
    match t {
        AggregationTemporality::Delta => true,
        AggregationTemporality::Cumulative => {
            tracing::warn!(
                metric = metric_name,
                "cumulative aggregation temporality is not supported; dropping data point"
            );
            false
        }
        AggregationTemporality::Unspecified => false,
    }
}

fn has_no_recorded_value(flags: u32) -> bool {
    flags & DataPointFlags::NoRecordedValueMask as u32 != 0
}

fn number_value_as_u64(dp: &NumberDataPoint) -> u64 {
    if has_no_recorded_value(dp.flags) {
        return 0;
    }
    match dp.value {
        Some(NumberValue::AsInt(i)) => i.max(0) as u64,
        Some(NumberValue::AsDouble(d)) => finite_u64_from_f64(d),
        _ => 0,
    }
}

fn number_value_as_f64(dp: &NumberDataPoint) -> f64 {
    if has_no_recorded_value(dp.flags) {
        return 0.0;
    }
    match dp.value {
        Some(NumberValue::AsDouble(d)) if d.is_finite() => d.max(0.0),
        Some(NumberValue::AsInt(i)) => i.max(0) as f64,
        _ => 0.0,
    }
}

fn histogram_sum_as_u64(dp: &HistogramDataPoint) -> u64 {
    if has_no_recorded_value(dp.flags) {
        return 0;
    }
    match dp.sum {
        Some(s) => finite_u64_from_f64(s),
        _ => 0,
    }
}

fn finite_u64_from_f64(value: f64) -> u64 {
    // OTLP は外部から受けるため、巨大な finite double を `as u64` で飽和させると
    // `u64::MAX` が累計に混入する。安全に収まる非負値だけを採用する。
    if value.is_finite() && value >= 0.0 && value < u64::MAX as f64 {
        value as u64
    } else {
        0
    }
}

fn finite_saturating_add_f64(lhs: f64, rhs: f64) -> f64 {
    let lhs = if lhs.is_finite() && lhs > 0.0 {
        lhs
    } else {
        0.0
    };
    let rhs = if rhs.is_finite() && rhs > 0.0 {
        rhs
    } else {
        0.0
    };
    let sum = lhs + rhs;
    if sum.is_finite() { sum } else { f64::MAX }
}

fn service_name(resource: Option<&Resource>) -> &str {
    let Some(r) = resource else {
        return "";
    };
    r.attributes
        .iter()
        .find(|kv| kv.key == "service.name")
        .and_then(|kv| kv.value.as_ref())
        .and_then(|v| v.value.as_ref())
        .and_then(|v| match v {
            OtlpValue::StringValue(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or("")
}

fn string_attr<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a str> {
    let v = attrs
        .iter()
        .find(|kv| kv.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()?;
    match v {
        OtlpValue::StringValue(s) => Some(s.as_str()),
        _ => None,
    }
}

fn int_attr(attrs: &[KeyValue], key: &str) -> Option<i64> {
    let v = attrs
        .iter()
        .find(|kv| kv.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()?;
    match v {
        OtlpValue::IntValue(i) => Some(*i),
        // 信頼できない telemetry source からの NaN/Infinity / range 外の double が
        // `i64::MAX` 等にサチって累計を破壊しないよう、有限かつ i64 範囲内の値のみ受け入れる。
        // `i64::MAX`(2^63-1) は f64 で正確に表現できず `i64::MAX as f64` は 2^63 に丸め上がる。
        // そのため上限は strict `<` にして、ちょうど 2^63 の double が `as i64` で
        // `i64::MAX` にサチる経路を塞ぐ (姉妹関数 `finite_u64_from_f64` と同じ判定)。
        OtlpValue::DoubleValue(d)
            if d.is_finite() && *d >= i64::MIN as f64 && *d < i64::MAX as f64 =>
        {
            Some(*d as i64)
        }
        OtlpValue::StringValue(s) => s.parse().ok(),
        _ => None,
    }
}

fn f64_attr(attrs: &[KeyValue], key: &str) -> Option<f64> {
    let v = attrs
        .iter()
        .find(|kv| kv.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()?;
    match v {
        // 累計集計 (`ModelStats::cost_usd` など) に Infinity / NaN が紛れると以後の値が
        // すべて壊れるため、有限な double のみ受け入れる。
        OtlpValue::DoubleValue(d) if d.is_finite() => Some(*d),
        OtlpValue::IntValue(i) => Some(*i as f64),
        OtlpValue::StringValue(s) => s.parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn u64_attr(attrs: &[KeyValue], key: &str) -> u64 {
    int_attr(attrs, key).unwrap_or(0).max(0) as u64
}

fn format_rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339)
        .unwrap_or_else(|_| t.unix_timestamp().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value as NumberValue;
    use opentelemetry_proto::tonic::metrics::v1::{
        Histogram, HistogramDataPoint, Metric, NumberDataPoint, Sum, metric::Data as MetricData,
    };

    #[test]
    fn model_stats_add_saturates_untrusted_totals() {
        let mut stats = ModelStats {
            request_count: u64::MAX,
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cache_read_tokens: u64::MAX,
            cache_creation_tokens: u64::MAX,
            reasoning_output_tokens: u64::MAX,
            cost_usd: f64::MAX,
            duration_ms: u64::MAX,
        };

        stats.add(&ModelStats {
            request_count: 1,
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 1,
            cache_creation_tokens: 1,
            reasoning_output_tokens: 1,
            cost_usd: f64::MAX,
            duration_ms: 1,
        });

        assert_eq!(stats.request_count, u64::MAX);
        assert_eq!(stats.input_tokens, u64::MAX);
        assert_eq!(stats.output_tokens, u64::MAX);
        assert_eq!(stats.cache_read_tokens, u64::MAX);
        assert_eq!(stats.cache_creation_tokens, u64::MAX);
        assert_eq!(stats.reasoning_output_tokens, u64::MAX);
        assert_eq!(stats.duration_ms, u64::MAX);
        assert!(stats.cost_usd.is_finite(), "cost_usd は Infinity にしない");
        assert_eq!(stats.cost_usd, f64::MAX);
    }

    #[test]
    fn bucket_key_escapes_separator_components() {
        let bucket = Bucket::from_parts("Open/AI", "gpt%5/mini", "x/high");
        assert_eq!(bucket.key(), "Open%2FAI/gpt%255%2Fmini/x%2Fhigh");

        let model_with_slash = Bucket::from_parts("OpenAI", "a/b", "c");
        let provider_with_slash = Bucket::from_parts("OpenAI/a", "b", "c");
        assert_ne!(model_with_slash.key(), provider_with_slash.key());
    }

    #[test]
    fn claude_usage_source_key_keeps_model_and_effort_separate() {
        let model_with_slash = claude_usage_source_key("vendor/model", "max");
        let effort_with_slash = claude_usage_source_key("vendor", "model/max");

        assert_ne!(model_with_slash, effort_with_slash);
    }

    fn kv(key: &str, value: AnyValue) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(value),
            key_strindex: 0,
        }
    }
    fn kv_str(key: &str, value: &str) -> KeyValue {
        kv(
            key,
            AnyValue {
                value: Some(OtlpValue::StringValue(value.to_string())),
            },
        )
    }
    fn kv_int(key: &str, value: i64) -> KeyValue {
        kv(
            key,
            AnyValue {
                value: Some(OtlpValue::IntValue(value)),
            },
        )
    }
    fn kv_double(key: &str, value: f64) -> KeyValue {
        kv(
            key,
            AnyValue {
                value: Some(OtlpValue::DoubleValue(value)),
            },
        )
    }
    fn make_int_dp(attrs: Vec<KeyValue>, value: i64) -> NumberDataPoint {
        NumberDataPoint {
            attributes: attrs,
            start_time_unix_nano: 0,
            time_unix_nano: 0,
            exemplars: vec![],
            flags: 0,
            value: Some(NumberValue::AsInt(value)),
        }
    }
    fn make_double_dp(attrs: Vec<KeyValue>, value: f64) -> NumberDataPoint {
        NumberDataPoint {
            attributes: attrs,
            start_time_unix_nano: 0,
            time_unix_nano: 0,
            exemplars: vec![],
            flags: 0,
            value: Some(NumberValue::AsDouble(value)),
        }
    }
    fn make_hist_dp(attrs: Vec<KeyValue>, sum: f64) -> HistogramDataPoint {
        HistogramDataPoint {
            attributes: attrs,
            start_time_unix_nano: 0,
            time_unix_nano: 0,
            count: 1,
            sum: Some(sum),
            bucket_counts: vec![],
            explicit_bounds: vec![],
            exemplars: vec![],
            flags: 0,
            min: None,
            max: None,
        }
    }
    fn delta_sum(points: Vec<NumberDataPoint>) -> MetricData {
        MetricData::Sum(Sum {
            data_points: points,
            aggregation_temporality: AggregationTemporality::Delta as i32,
            is_monotonic: true,
        })
    }
    fn delta_hist(points: Vec<HistogramDataPoint>) -> MetricData {
        MetricData::Histogram(Histogram {
            data_points: points,
            aggregation_temporality: AggregationTemporality::Delta as i32,
        })
    }

    fn claude_token_metric(model: &str, effort: &str, typ: &str, value: i64) -> Metric {
        Metric {
            name: "claude_code.token.usage".into(),
            description: String::new(),
            unit: "tokens".into(),
            metadata: vec![],
            data: Some(delta_sum(vec![make_int_dp(
                vec![
                    kv_str("model", model),
                    kv_str("effort", effort),
                    kv_str("type", typ),
                ],
                value,
            )])),
        }
    }

    fn claude_cost_metric(model: &str, effort: &str, value: f64) -> Metric {
        Metric {
            name: "claude_code.cost.usage".into(),
            description: String::new(),
            unit: "USD".into(),
            metadata: vec![],
            data: Some(delta_sum(vec![make_double_dp(
                vec![kv_str("model", model), kv_str("effort", effort)],
                value,
            )])),
        }
    }

    fn codex_token_metric(model: &str, token_type: &str, sum: f64) -> Metric {
        Metric {
            name: "codex.turn.token_usage".into(),
            description: String::new(),
            unit: String::new(),
            metadata: vec![],
            data: Some(delta_hist(vec![make_hist_dp(
                vec![kv_str("model", model), kv_str("token_type", token_type)],
                sum,
            )])),
        }
    }

    fn codex_turn_count(model: &str, value: i64) -> Metric {
        Metric {
            name: "codex.conversation.turn.count".into(),
            description: String::new(),
            unit: String::new(),
            metadata: vec![],
            data: Some(delta_sum(vec![make_int_dp(
                vec![kv_str("model", model)],
                value,
            )])),
        }
    }

    fn codex_duration_metric(model: &str, sum: f64) -> Metric {
        Metric {
            name: "codex.turn.e2e_duration_ms".into(),
            description: String::new(),
            unit: String::new(),
            metadata: vec![],
            data: Some(delta_hist(vec![make_hist_dp(
                vec![kv_str("model", model)],
                sum,
            )])),
        }
    }

    fn make_metric_req(service: &str, metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
        use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
        use opentelemetry_proto::tonic::metrics::v1::{ResourceMetrics, ScopeMetrics};
        use opentelemetry_proto::tonic::resource::v1::Resource;

        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![kv_str("service.name", service)],
                    dropped_attributes_count: 0,
                    entity_refs: vec![],
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope::default()),
                    metrics,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
    }

    fn make_trace_req(
        service: &str,
        spans: Vec<opentelemetry_proto::tonic::trace::v1::Span>,
    ) -> ExportTraceServiceRequest {
        use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
        use opentelemetry_proto::tonic::resource::v1::Resource;
        use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans};

        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![kv_str("service.name", service)],
                    dropped_attributes_count: 0,
                    entity_refs: vec![],
                }),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope::default()),
                    spans,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
    }

    fn handle_responses_span(effort: &str) -> opentelemetry_proto::tonic::trace::v1::Span {
        handle_responses_span_with_attrs(vec![kv_str("codex.request.reasoning_effort", effort)])
    }

    /// span に追加 attribute を載せて handle_responses を組み立てるテスト用ヘルパー。
    /// 並行 conversation の effort 振り分け regression test で使う。
    fn handle_responses_span_with_attrs(
        attrs: Vec<KeyValue>,
    ) -> opentelemetry_proto::tonic::trace::v1::Span {
        opentelemetry_proto::tonic::trace::v1::Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            trace_state: String::new(),
            parent_span_id: vec![],
            flags: 0,
            name: "handle_responses".into(),
            kind: 0,
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            attributes: attrs,
            dropped_attributes_count: 0,
            events: vec![],
            dropped_events_count: 0,
            links: vec![],
            dropped_links_count: 0,
            status: None,
        }
    }

    fn conversation_starts_span(
        attrs: Vec<KeyValue>,
    ) -> opentelemetry_proto::tonic::trace::v1::Span {
        opentelemetry_proto::tonic::trace::v1::Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            trace_state: String::new(),
            parent_span_id: vec![],
            flags: 0,
            name: "session_init".into(),
            kind: 0,
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            attributes: vec![],
            dropped_attributes_count: 0,
            events: vec![opentelemetry_proto::tonic::trace::v1::span::Event {
                time_unix_nano: 0,
                // Codex 0.146.0 の実ログでは event の論理名は属性側にあり、
                // name には tracing が生成した Rust のソース位置が入る。
                name: "event otel/src/events/session_telemetry.rs:485".into(),
                attributes: attrs,
                dropped_attributes_count: 0,
            }],
            dropped_events_count: 0,
            links: vec![],
            dropped_links_count: 0,
            status: None,
        }
    }

    fn make_log_req(service: &str, body: &str, attrs: Vec<KeyValue>) -> ExportLogsServiceRequest {
        use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
        use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use opentelemetry_proto::tonic::resource::v1::Resource;

        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![kv_str("service.name", service)],
                    dropped_attributes_count: 0,
                    entity_refs: vec![],
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope::default()),
                    log_records: vec![LogRecord {
                        time_unix_nano: 0,
                        observed_time_unix_nano: 0,
                        severity_number: 0,
                        severity_text: String::new(),
                        body: Some(AnyValue {
                            value: Some(OtlpValue::StringValue(body.to_string())),
                        }),
                        attributes: attrs,
                        dropped_attributes_count: 0,
                        flags: 0,
                        trace_id: vec![],
                        span_id: vec![],
                        event_name: String::new(),
                    }],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
    }

    #[test]
    fn claude_desktop_usage_is_independent_from_cli_metrics() {
        let desktop = "claude-code-desktop";
        let model = "claude-opus-5-6";
        let log = make_log_req(
            desktop,
            "claude_code.api_request",
            vec![
                kv_str("model", model),
                kv_str("effort", "xhigh"),
                kv_str("input_tokens", "12"),
                kv_str("duration_ms", "300"),
                kv_double("cost_usd", 0.25),
            ],
        );
        let metrics = |service, tokens| {
            make_metric_req(
                service,
                vec![
                    claude_token_metric(model, "xhigh", "input", tokens),
                    claude_cost_metric(model, "xhigh", 0.5),
                ],
            )
        };
        for log_first in [false, true] {
            let agg = Aggregator::new();
            if log_first {
                assert_eq!(agg.ingest_logs(&log), 1);
            }
            assert_eq!(agg.ingest_metrics(&metrics(SERVICE_CLAUDE, 7)), 2);
            let hits = agg.ingest_metrics(&metrics(desktop, 10));
            assert_eq!(hits, if log_first { 0 } else { 2 });
            if !log_first {
                assert_eq!(agg.ingest_logs(&log), 1);
            }
            // Desktop のメトリクスだけをログで置き換え、CLI の 7 トークンは残す。
            let snap = agg.snapshot();
            assert_eq!(snap.agents.len(), 1);
            let agent = &snap.agents[AGENT_CLAUDE];
            assert_eq!(agent.total.input_tokens, 19);
            assert_eq!(agent.total.cost_usd, 0.75);
            assert_eq!(agent.total.request_count, 1);
            assert_eq!(agent.total.duration_ms, 300);
            assert_eq!(agent.buckets.len(), 1);
            let bucket = &agent.buckets["anthropic/claude-opus-5-6/xhigh"];
            assert_eq!(bucket.stats.input_tokens, 19);
            assert_eq!(bucket.stats.cost_usd, 0.75);
        }
    }

    #[test]
    fn claude_desktop_model_suffix_does_not_rename_cli_usage() {
        let agg = Aggregator::new();
        for service in [SERVICE_CLAUDE, "claude-code-desktop"] {
            assert_eq!(
                agg.ingest_logs(&make_log_req(
                    service,
                    "claude_code.api_request",
                    vec![kv_str("model", "model"), kv_str("output_tokens", "3")],
                )),
                1
            );
        }
        agg.ingest_metrics(&make_metric_req(
            "claude-code-desktop",
            vec![claude_token_metric("model[1m]", "", "output", 3)],
        ));
        let snap = agg.snapshot();
        let agent = &snap.agents[AGENT_CLAUDE];
        assert_eq!(agent.total.output_tokens, 6);
        assert_eq!(agent.total.request_count, 2);
        for name in ["model", "model[1m]"] {
            let bucket = &agent.buckets[&format!("anthropic/{name}/unknown")];
            assert_eq!(bucket.stats.output_tokens, 3);
            assert_eq!(bucket.stats.request_count, 1);
        }
    }

    #[test]
    fn claude_metrics_aggregate_per_bucket() {
        let agg = Aggregator::new();
        let req = make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("claude-opus-4-7[1m]", "max", "input", 100),
                claude_token_metric("claude-opus-4-7[1m]", "max", "output", 50),
                claude_token_metric("claude-opus-4-7[1m]", "max", "cacheRead", 1000),
                claude_token_metric("claude-opus-4-7[1m]", "max", "cacheCreation", 200),
                claude_cost_metric("claude-opus-4-7[1m]", "max", 1.25),
            ],
        );
        agg.ingest_metrics(&req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent
            .buckets
            .get("anthropic/claude-opus-4-7[1m]/max")
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 50);
        assert_eq!(bucket.stats.cache_read_tokens, 1000);
        assert_eq!(bucket.stats.cache_creation_tokens, 200);
        assert!((bucket.stats.cost_usd - 1.25).abs() < 1e-9);
    }

    #[test]
    fn claude_log_request_count_merges_into_metric_bucket() {
        let agg = Aggregator::new();
        // metrics が先に届き、正規の完全名バケットを確立する。
        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("claude-opus-4-7[1m]", "max", "input", 10),
                claude_cost_metric("claude-opus-4-7[1m]", "max", 0.5),
            ],
        );
        agg.ingest_metrics(&metric_req);
        // ログは bare model 名で届くが、[1m] バケットへ統合されるべき。
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv(
                    "duration_ms",
                    AnyValue {
                        value: Some(OtlpValue::IntValue(2500)),
                    },
                ),
            ],
        );
        agg.ingest_logs(&log_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert!(
            !agent.buckets.contains_key("anthropic/claude-opus-4-7/max"),
            "bare bucket should not exist after canonicalization"
        );
        let bucket = agent
            .buckets
            .get("anthropic/claude-opus-4-7[1m]/max")
            .unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.duration_ms, 2500);
        assert_eq!(bucket.stats.input_tokens, 10);
        assert!((bucket.stats.cost_usd - 0.5).abs() < 1e-9);
    }

    #[test]
    fn claude_log_then_metric_folds_bare_bucket_into_full() {
        let agg = Aggregator::new();
        // ログが先に bare name で届く。
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv(
                    "duration_ms",
                    AnyValue {
                        value: Some(OtlpValue::IntValue(1000)),
                    },
                ),
            ],
        );
        agg.ingest_logs(&log_req);
        // その後 metrics で完全名が分かるため、bare バケットを統合する必要がある。
        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric(
                "claude-opus-4-7[1m]",
                "max",
                "input",
                7,
            )],
        );
        agg.ingest_metrics(&metric_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert!(!agent.buckets.contains_key("anthropic/claude-opus-4-7/max"));
        let bucket = agent
            .buckets
            .get("anthropic/claude-opus-4-7[1m]/max")
            .unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.duration_ms, 1000);
        assert_eq!(bucket.stats.input_tokens, 7);
    }

    /// bare name のログが usage 付きで先着し、後から完全名 (`[1m]` 付き) の metrics が
    /// 届いた場合でも、同じ usage を二重計上しない。
    /// `merge_bare_into_full` はバケットを統合するが、`claude_usage_sources` の key は
    /// model 名を含むため、統合後の完全名でも「ログを採用済み」と判定できる必要がある。
    #[test]
    fn claude_log_with_usage_then_metric_does_not_double_count_after_bare_merge() {
        let agg = Aggregator::new();
        // ログが bare name + usage 付きで先着する (実際の `claude_code.api_request` の形)。
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv_int("duration_ms", 1000),
                kv_int("input_tokens", 100),
                kv_int("output_tokens", 20),
            ],
        );
        agg.ingest_logs(&log_req);

        // 同じ usage が、少し遅れて完全名の metrics としても届く。
        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("claude-opus-4-7[1m]", "max", "input", 100),
                claude_token_metric("claude-opus-4-7[1m]", "max", "output", 20),
            ],
        );
        agg.ingest_metrics(&metric_req);

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent
            .buckets
            .get("anthropic/claude-opus-4-7[1m]/max")
            .unwrap();
        assert_eq!(
            bucket.stats.input_tokens, 100,
            "ログを採用済みの usage は metrics で二重計上しない"
        );
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(agent.total.input_tokens, 100);
        assert_eq!(agent.total.output_tokens, 20);
    }

    #[test]
    fn claude_log_then_metric_folds_separator_model_into_full() {
        let agg = Aggregator::new();
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "vendor/model"),
                kv_str("effort", "max"),
                kv_int("duration_ms", 1000),
            ],
        );
        agg.ingest_logs(&log_req);

        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric("vendor/model[1m]", "max", "input", 7)],
        );
        agg.ingest_metrics(&metric_req);

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bare = Bucket::from_parts(PROVIDER_ANTHROPIC, "vendor/model", "max");
        let full = Bucket::from_parts(PROVIDER_ANTHROPIC, "vendor/model[1m]", "max");

        assert!(!agent.buckets.contains_key(&bare.key()));
        let bucket = agent.buckets.get(&full.key()).unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.duration_ms, 1000);
        assert_eq!(bucket.stats.input_tokens, 7);
    }

    #[test]
    fn claude_api_request_log_counts_usage_without_metrics() {
        let agg = Aggregator::new();
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 3),
                kv_int("output_tokens", 20),
                kv_int("cache_read_tokens", 100),
                kv_int("cache_creation_tokens", 7),
                kv_double("cost_usd", 0.0123),
                kv_int("duration_ms", 1200),
            ],
        );
        agg.ingest_logs(&log_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent.buckets.get("anthropic/claude-opus-4-7/max").unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 3);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 100);
        assert_eq!(bucket.stats.cache_creation_tokens, 7);
        assert_eq!(bucket.stats.duration_ms, 1200);
        assert!((bucket.stats.cost_usd - 0.0123).abs() < 1e-9);
    }

    #[test]
    fn claude_api_request_log_counts_string_numeric_attrs_from_real_payload() {
        let agg = Aggregator::new();
        // CI の実ログでは token/duration が stringValue、cost だけが doubleValue で届く。
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-8"),
                kv_str("effort", "max"),
                kv_str("input_tokens", "3862"),
                kv_str("output_tokens", "600"),
                kv_str("cache_read_tokens", "16213"),
                kv_str("cache_creation_tokens", "22701"),
                kv_double("cost_usd", 0.18429775),
                kv_str("duration_ms", "9545"),
            ],
        );
        agg.ingest_logs(&log_req);

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent.buckets.get("anthropic/claude-opus-4-8/max").unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 3862);
        assert_eq!(bucket.stats.output_tokens, 600);
        assert_eq!(bucket.stats.cache_read_tokens, 16213);
        assert_eq!(bucket.stats.cache_creation_tokens, 22701);
        assert_eq!(bucket.stats.duration_ms, 9545);
        assert!((bucket.stats.cost_usd - 0.18429775).abs() < 1e-9);
    }

    #[test]
    fn claude_log_usage_prevents_later_metric_double_count() {
        let agg = Aggregator::new();
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 10),
                kv_int("output_tokens", 5),
                kv_double("cost_usd", 0.5),
                kv_int("duration_ms", 900),
            ],
        );
        agg.ingest_logs(&log_req);
        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("claude-opus-4-7", "max", "input", 999),
                claude_cost_metric("claude-opus-4-7", "max", 9.0),
            ],
        );
        agg.ingest_metrics(&metric_req);
        let snap = agg.snapshot();
        let bucket = snap
            .agents
            .get(AGENT_CLAUDE)
            .unwrap()
            .buckets
            .get("anthropic/claude-opus-4-7/max")
            .unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 10);
        assert_eq!(bucket.stats.output_tokens, 5);
        assert_eq!(bucket.stats.duration_ms, 900);
        assert!((bucket.stats.cost_usd - 0.5).abs() < 1e-9);
    }

    #[test]
    fn claude_log_usage_replaces_earlier_metric_source() {
        let agg = Aggregator::new();
        let metric_req = make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("claude-opus-4-7[1m]", "max", "input", 999),
                claude_cost_metric("claude-opus-4-7[1m]", "max", 9.0),
            ],
        );
        agg.ingest_metrics(&metric_req);
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 10),
                kv_int("output_tokens", 5),
                kv_double("cost_usd", 0.5),
                kv_int("duration_ms", 900),
            ],
        );
        agg.ingest_logs(&log_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert!(!agent.buckets.contains_key("anthropic/claude-opus-4-7/max"));
        let bucket = agent
            .buckets
            .get("anthropic/claude-opus-4-7[1m]/max")
            .unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 10);
        assert_eq!(bucket.stats.output_tokens, 5);
        assert_eq!(bucket.stats.duration_ms, 900);
        assert!((bucket.stats.cost_usd - 0.5).abs() < 1e-9);
        assert_eq!(agent.total.input_tokens, 10);
        assert!((agent.total.cost_usd - 0.5).abs() < 1e-9);
    }

    #[test]
    fn claude_log_replacement_preserves_other_buckets_after_saturation() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![
                claude_token_metric("model-a", "high", "input", i64::MAX),
                claude_token_metric("model-a", "high", "input", i64::MAX),
                claude_cost_metric("model-a", "high", f64::MAX),
                claude_token_metric("model-b", "high", "input", 42),
                claude_cost_metric("model-b", "high", 0.25),
            ],
        ));
        let before = agg.snapshot();
        assert_eq!(before.agents[AGENT_CLAUDE].total.input_tokens, u64::MAX);
        assert_eq!(before.agents[AGENT_CLAUDE].total.cost_usd, f64::MAX);

        // 合計だけが飽和し、モデル B の金額も丸めで見えなくなった後に A を置き換える。
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "model-a"),
                kv_str("effort", "high"),
                kv_int("input_tokens", 5),
                kv_double("cost_usd", 0.5),
            ],
        ));
        let after = agg.snapshot();
        let agent = &after.agents[AGENT_CLAUDE];
        assert_eq!(
            agent.buckets["anthropic/model-b/high"].stats.input_tokens,
            42
        );
        assert_eq!(agent.total.input_tokens, 47);
        assert_eq!(agent.total.cost_usd, 0.75);
        assert_eq!(agent.total.request_count, 1);
    }

    #[test]
    fn codex_token_metric_skips_total_and_maps_others() {
        let agg = Aggregator::new();
        let req = make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.5", "input", 100.0),
                codex_token_metric("gpt-5.5", "output", 20.0),
                codex_token_metric("gpt-5.5", "cached_input", 50.0),
                codex_token_metric("gpt-5.5", "cache_write_input", 7.0),
                codex_token_metric("gpt-5.5", "reasoning_output", 30.0),
                codex_token_metric("gpt-5.5", "total", 9999.0), // 重複するため無視される
            ],
        );
        agg.ingest_metrics(&req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket_key = format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}");
        let bucket = agent.buckets.get(&bucket_key).unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.cache_creation_tokens, 7);
        assert_eq!(bucket.stats.reasoning_output_tokens, 30);
    }

    /// 実ログでは同じ turn の metric と SSE が交互に届き、model によっては metric が
    /// 先着する。先に確定した metric source を維持し、後着 SSE を二重計上しないこと。
    #[test]
    fn codex_metric_source_prevents_later_sse_double_count() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.4-mini"),
                kv_str("reasoning_effort", "low"),
            ],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.4-mini", "input", 100.0),
                codex_token_metric("gpt-5.4-mini", "output", 20.0),
                codex_token_metric("gpt-5.4-mini", "cached_input", 50.0),
                codex_token_metric("gpt-5.4-mini", "reasoning_output", 30.0),
            ],
        ));

        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.4-mini"),
                kv_str("input_token_count", "100"),
                kv_str("output_token_count", "20"),
                kv_int("cached_token_count", 50),
                kv_int("cache_write_token_count", 0),
                kv_int("reasoning_token_count", 30),
                kv_str("tool_token_count", "120"),
            ],
        ));

        assert_eq!(count, 0, "metric 確定後の同一 SSE は集計しない");
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.4-mini/low"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.reasoning_output_tokens, 30);
    }

    #[test]
    fn codex_sse_accepts_top_level_name_and_body_without_double_counting() {
        for (name, body) in [
            ("codex.sse_event", ""),
            ("", "codex.sse_event"),
            ("event src/events.rs:42", "codex.sse_event"),
            ("codex.sse_event", "codex.sse_event"),
        ] {
            let agg = Aggregator::new();
            let mut req = make_log_req(
                SERVICE_CODEX_EXEC,
                body,
                vec![
                    kv_str("event.kind", "response.completed"),
                    kv_str("model", "model-a"),
                    kv_int("input_token_count", 42),
                ],
            );
            req.resource_logs[0].scope_logs[0].log_records[0].event_name = name.into();
            assert_eq!(agg.ingest_logs(&req), 1, "{name:?} {body:?}");
            assert_eq!(
                agg.ingest_metrics(&make_metric_req(
                    SERVICE_CODEX_EXEC,
                    vec![codex_token_metric("model-a", "input", 42.0)],
                )),
                0
            );
            assert_eq!(agg.snapshot().agents[AGENT_CODEX].total.input_tokens, 42);
        }
    }

    #[test]
    fn codex_log_uses_only_the_highest_priority_event_name() {
        let agg = Aggregator::new();
        let mut req = make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("event.name", "codex.websocket_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "model-a"),
                kv_str("reasoning_effort", "high"),
                kv_int("input_token_count", 42),
            ],
        );
        req.resource_logs[0].scope_logs[0].log_records[0].event_name = "codex.sse_event".into();
        assert_eq!(agg.ingest_logs(&req), 0);
        // 低優先の本文からセッションを作ってしまうと、後続のメトリクスが high に入る。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("model-a", "input", 7.0)],
        ));
        let snap = agg.snapshot();
        let agent = &snap.agents[AGENT_CODEX];
        assert_eq!(
            agent.buckets["OpenAI/model-a/unknown"].stats.input_tokens,
            7
        );
        assert_eq!(agent.total.input_tokens, 7);
    }

    #[test]
    fn codex_sse_response_completed_log_counts_token_usage() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
                kv_str("output_token_count", "20"),
                kv_int("cached_token_count", 50),
                kv_int("cache_write_token_count", 7),
                kv_int("reasoning_token_count", 30),
                kv_str("tool_token_count", "120"),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.cache_creation_tokens, 7);
        assert_eq!(bucket.stats.reasoning_output_tokens, 30);
        assert_eq!(bucket.stats.request_count, 0);
    }

    /// Codex 0.140.0 の実ログでは WebSocket 側にも `response.completed` が出るが、
    /// token usage は `codex.sse_event` / `codex.turn.token_usage` 側にだけ載る。
    /// usage を持たない completion で token source を Logs に切り替えると、後続 metrics を
    /// 捨ててしまうため、集計対象にしない。
    #[test]
    fn codex_websocket_response_completed_without_usage_does_not_replace_metrics() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "input", 100.0)],
        ));

        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.websocket_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("success", "true"),
                kv_str("duration_ms", "243"),
            ],
        ));

        assert_eq!(count, 0);
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "cached_input", 50.0)],
        ));
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
    }

    #[test]
    fn codex_conversation_start_event_name_only_registers_session() {
        let agg = Aggregator::new();
        // CI の実ログでは body が空で、`event.name` 属性だけが
        // `codex.conversation_starts` を表す形が届く。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.conversation_starts"),
                kv_str("conversation.id", "conv-real-shape"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-real-shape"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "85"),
                kv_str("output_token_count", "5"),
                kv_int("cached_token_count", 64),
                kv_int("reasoning_token_count", 3),
                kv_str("tool_token_count", "90"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .expect("event.name だけの conversation_starts から effort が補完される");
        assert_eq!(bucket.stats.input_tokens, 85);
        assert_eq!(bucket.stats.output_tokens, 5);
        assert_eq!(bucket.stats.cache_read_tokens, 64);
        assert_eq!(bucket.stats.reasoning_output_tokens, 3);
    }

    #[test]
    fn codex_conversation_start_top_level_event_name_registers_session() {
        let agg = Aggregator::new();
        let mut request = make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("conversation.id", "conv-top-level-event-name"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        );
        request.resource_logs[0].scope_logs[0].log_records[0].event_name =
            "codex.conversation_starts".into();
        agg.ingest_logs(&request);

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-top-level-event-name"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "85"),
            ],
        ));

        let snap = agg.snapshot();
        let bucket = snap.agents[AGENT_CODEX]
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .expect("top-level event_name から effort が補完される");
        assert_eq!(bucket.stats.input_tokens, 85);
    }

    #[test]
    fn codex_sse_uses_matching_conversation_effort_when_sessions_interleave() {
        let agg = Aggregator::new();
        // 実ログでは複数 conversation の SSE が混在するため、最後に見た session ではなく
        // `conversation.id` が一致する session の effort を使う必要がある。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-xhigh"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-medium"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));

        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-xhigh"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
                kv_str("output_token_count", "20"),
                kv_int("cached_token_count", 50),
                kv_int("reasoning_token_count", 30),
                kv_str("tool_token_count", "120"),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/medium"))
        );
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.reasoning_output_tokens, 30);
    }

    #[test]
    fn codex_sse_tool_only_completion_is_ignored() {
        let agg = Aggregator::new();
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "13145"),
                kv_str("output_token_count", "0"),
                kv_int("cached_token_count", 0),
                kv_int("reasoning_token_count", 0),
                kv_str("tool_token_count", "13145"),
            ],
        ));

        assert_eq!(count, 0);
        assert!(!agg.snapshot().agents.contains_key(AGENT_CODEX));
    }

    /// 実 CI ログ (Codex 0.150.1) と同じ形で、tool-only の `response.completed` と
    /// 通常の完了イベントが同じ conversation に混在するケース。tool-only 分だけを
    /// 除外した合計が `codex.turn.token_usage` metric と一致するという不変条件を固定する
    /// (実ログでは SSE 合計 − tool-only = metric 合計がすべての token 種別で一致した)。
    #[test]
    fn codex_mixed_tool_only_and_real_sse_totals_exclude_tool_only() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-xhigh"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.6-terra"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));

        // turn の先頭に出る tool-only completion (input == tool、他はすべて 0)。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-xhigh"),
                kv_str("model", "gpt-5.6-terra"),
                kv_str("input_token_count", "11438"),
                kv_str("output_token_count", "0"),
                kv_str("cached_token_count", "0"),
                kv_str("reasoning_token_count", "0"),
                kv_str("cache_write_token_count", "0"),
                kv_str("tool_token_count", "11438"),
            ],
        ));
        // 実 usage を伴う completion 2 件。
        for (input, cached, output, reasoning, tool) in [
            ("30880", "0", "325", "152", "31205"),
            ("36393", "30464", "89", "8", "36482"),
        ] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "",
                vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", "conv-xhigh"),
                    kv_str("model", "gpt-5.6-terra"),
                    kv_str("model_reasoning_effort", "xhigh"),
                    kv_str("input_token_count", input),
                    kv_str("output_token_count", output),
                    kv_str("cached_token_count", cached),
                    kv_str("reasoning_token_count", reasoning),
                    kv_str("cache_write_token_count", "0"),
                    kv_str("tool_token_count", tool),
                ],
            ));
        }

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.6-terra/xhigh"))
            .unwrap();
        // tool-only の 11438 は含めない。
        assert_eq!(bucket.stats.input_tokens, 30880 + 36393);
        assert_eq!(bucket.stats.output_tokens, 325 + 89);
        assert_eq!(bucket.stats.cache_read_tokens, 30464);
        assert_eq!(bucket.stats.reasoning_output_tokens, 152 + 8);

        // 同じ turn の token usage が metric としても後着するが、model 単位で
        // 既に Logs を採用しているため二重計上しない。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.6-terra", "input", 67273.0),
                codex_token_metric("gpt-5.6-terra", "output", 414.0),
            ],
        ));
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 30880 + 36393);
        assert_eq!(agent.total.output_tokens, 325 + 89);
    }

    /// Claude Code が新しく送るようになったイベント (`skill_activated` / `at_mention` /
    /// `retention_sweep` / `feedback_survey`) は usage を持たない。`api_request` と
    /// 取り違えて累計へ混入させない。
    #[test]
    fn claude_non_api_request_log_events_do_not_affect_usage() {
        let agg = Aggregator::new();
        for body in [
            "claude_code.skill_activated",
            "claude_code.at_mention",
            "claude_code.retention_sweep",
            "claude_code.feedback_survey",
            "claude_code.tool_result",
            "claude_code.managed_settings_resolved",
            "claude_code.hook_execution_start",
            "claude_code.hook_registered",
            "claude_code.hook_execution_complete",
            "claude_code.assistant_response",
            "claude_code.tool_decision",
            "claude_code.compaction",
            "claude_code.subagent_completed",
        ] {
            let count = agg.ingest_logs(&make_log_req(
                SERVICE_CLAUDE,
                body,
                vec![
                    kv_str("model", "claude-opus-5"),
                    kv_str("effort", "max"),
                    kv_int("input_tokens", 999),
                    kv_int("duration_ms", 999),
                ],
            ));
            assert_eq!(count, 0, "{body} は usage サンプルとして数えない");
        }
        assert!(
            agg.snapshot().agents.is_empty(),
            "usage を持たないイベントだけではバケットを作らない"
        );
    }

    #[test]
    fn codex_sse_tool_only_shape_with_cache_write_is_counted() {
        let agg = Aggregator::new();
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "13145"),
                kv_str("output_token_count", "0"),
                kv_str("cached_token_count", "0"),
                kv_str("cache_write_token_count", "23"),
                kv_str("reasoning_token_count", "0"),
                kv_str("tool_token_count", "13145"),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 13145);
        assert_eq!(bucket.stats.cache_creation_tokens, 23);
    }

    #[test]
    fn codex_sse_with_unknown_conversation_id_does_not_borrow_other_session_effort() {
        let agg = Aggregator::new();
        // 既知の session (medium) を一つ登録しておく。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-medium"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));

        // session が未受信の別 conversation.id を持つ SSE が届いたとき、
        // medium バケットへは入らず unknown バケットへ落ちる必要がある。
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-missing"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/medium")),
            "別 conversation の medium バケットへ誤って計上されてはならない"
        );
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
    }

    #[test]
    fn codex_late_conversation_start_moves_unknown_conversation_sse_tokens() {
        let agg = Aggregator::new();
        // 先に SSE 完了ログを受け、その時点では session が未受信なので unknown へ入る。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-late"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        // 後から conversation_starts が届けば、unknown -> high へマージされる。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-late"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
        );
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
    }

    #[test]
    fn codex_late_conversation_start_moves_sse_tokens_to_effort_bucket() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-trace-event"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![conversation_starts_span(vec![
                kv_str("event.name", "codex.conversation_starts"),
                kv_str("conversation.id", "conv-trace-event"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ])],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
        );
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
    }

    #[test]
    fn codex_conversation_start_event_accepts_legacy_name_and_attribute_name() {
        assert!(otel_event_matches(
            "codex.conversation_starts",
            &[],
            "codex.conversation_starts"
        ));
        assert!(otel_event_matches(
            "event otel/src/events/session_telemetry.rs:485",
            &[kv_str("event.name", "codex.conversation_starts")],
            "codex.conversation_starts"
        ));
    }

    #[test]
    fn codex_sse_token_log_prevents_later_metric_double_count() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "input", 999.0)],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 100);
    }

    /// 2026-09-06 の Codex 0.153.4 実ログでは、同じ model/effort の先行 conversation の
    /// SSE と turn metric が揃った後にも、別 conversation の SSE が続いて届いた。
    /// model の token source は Logs のまま維持し、metric の重複分だけを除外しつつ、
    /// 後続 conversation の新しい usage は欠落させない。
    #[test]
    fn codex_later_same_model_sse_is_counted_after_metric_snapshot() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-completed"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.6-sol"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-completed"),
                kv_str("model", "gpt-5.6-sol"),
                kv_str("model_reasoning_effort", "xhigh"),
                kv_str("input_token_count", "100"),
                kv_str("output_token_count", "20"),
                kv_int("cached_token_count", 50),
                kv_int("cache_write_token_count", 0),
                kv_int("reasoning_token_count", 3),
                kv_str("tool_token_count", "120"),
            ],
        ));

        // 先行 conversation と同じ usage の metric snapshot は二重計上しない。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.6-sol", "input", 100.0),
                codex_token_metric("gpt-5.6-sol", "output", 20.0),
                codex_token_metric("gpt-5.6-sol", "cached_input", 50.0),
                codex_token_metric("gpt-5.6-sol", "reasoning_output", 3.0),
            ],
        ));

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-active"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.6-sol"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-active"),
                kv_str("model", "gpt-5.6-sol"),
                kv_str("model_reasoning_effort", "xhigh"),
                kv_str("input_token_count", "40"),
                kv_str("output_token_count", "5"),
                kv_int("cached_token_count", 10),
                kv_int("cache_write_token_count", 0),
                kv_int("reasoning_token_count", 1),
                kv_str("tool_token_count", "45"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.6-sol/xhigh"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 140);
        assert_eq!(bucket.stats.output_tokens, 25);
        assert_eq!(bucket.stats.cache_read_tokens, 60);
        assert_eq!(bucket.stats.reasoning_output_tokens, 4);
    }

    #[test]
    fn codex_token_source_is_tracked_per_model() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.5", "input", 999.0),
                codex_token_metric("gpt-5.4-mini", "input", 40.0),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let gpt55 = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        let gpt54 = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.4-mini/{UNKNOWN}"))
            .unwrap();
        assert_eq!(gpt55.stats.input_tokens, 100);
        assert_eq!(gpt54.stats.input_tokens, 40);
    }

    #[test]
    fn codex_token_sources_are_independent_for_app_server_and_tui() {
        let agg = Aggregator::new();
        let model = "test-model";
        let logs = |service, input| {
            make_log_req(
                service,
                "",
                vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("model", model),
                    kv_str("input_token_count", input),
                ],
            )
        };
        let metrics = |service, input| {
            make_metric_req(service, vec![codex_token_metric(model, "input", input)])
        };

        assert_eq!(
            agg.ingest_metrics(&metrics(SERVICE_CODEX_APP_SERVER, 40.0)),
            1
        );
        assert_eq!(agg.ingest_logs(&logs(SERVICE_CODEX_TUI, "100")), 1);

        // 同じ service の重複分は、それぞれが選んだソースに従って無視する。
        assert_eq!(agg.ingest_logs(&logs(SERVICE_CODEX_APP_SERVER, "40")), 0);
        assert_eq!(agg.ingest_metrics(&metrics(SERVICE_CODEX_TUI, 100.0)), 0);
        assert_eq!(agg.snapshot().agents[AGENT_CODEX].total.input_tokens, 140);
    }

    /// Codex 0.180.0 は同じ使用量を別のリクエストで二度送る。どちらが先でも
    /// 従来のヒストグラムだけを数え、v2 でトークンの集計元を確定しない。
    #[test]
    fn codex_v2_histograms_do_not_duplicate_turn_metrics_in_either_order() {
        use opentelemetry_proto::tonic::metrics::v1::{
            ExponentialHistogram, ExponentialHistogramDataPoint,
        };
        let model = "test-model";
        let v2 = |name: &str, attributes, sum| Metric {
            name: name.into(),
            data: Some(MetricData::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![ExponentialHistogramDataPoint {
                    attributes,
                    count: 1,
                    sum: Some(sum),
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Delta as i32,
            })),
            ..Default::default()
        };
        let duplicate = make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                v2(
                    "codex.turn.v2.token_usage",
                    vec![kv_str("model", model), kv_str("token_type", "input")],
                    42.0,
                ),
                v2(
                    "codex.turn.v2.e2e_duration_ms",
                    vec![kv_str("model", model)],
                    500.0,
                ),
            ],
        );
        let original = make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric(model, "input", 42.0),
                codex_duration_metric(model, 500.0),
            ],
        );
        for batches in [[&original, &duplicate], [&duplicate, &original]] {
            let agg = Aggregator::new();
            for batch in batches {
                agg.ingest_metrics(batch);
            }
            let snap = agg.snapshot();
            let total = &snap.agents[AGENT_CODEX].total;
            assert_eq!(total.input_tokens, 42);
            assert_eq!(total.duration_ms, 500);
        }
    }

    #[test]
    fn codex_request_count_and_duration_from_metrics() {
        let agg = Aggregator::new();
        let req = make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_turn_count("gpt-5.4-mini", 1),
                codex_turn_count("gpt-5.4-mini", 1),
                codex_duration_metric("gpt-5.4-mini", 5000.0),
            ],
        );
        agg.ingest_metrics(&req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket_key = format!("{PROVIDER_OPENAI}/gpt-5.4-mini/{UNKNOWN}");
        let bucket = agent.buckets.get(&bucket_key).unwrap();
        assert_eq!(bucket.stats.request_count, 2);
        assert_eq!(bucket.stats.duration_ms, 5000);
    }

    /// 実ログ回帰: TUI と Exec が同時稼働すると、conversation id を持たない turn metrics が
    /// 別 service の直近 session を参照して effort バケットを誤ることがある。同じ service の
    /// last session だけを参照し、`gpt-5.6-sol/xhigh` を Exec 側の low へ混入させない。
    #[test]
    fn codex_metrics_use_last_session_from_same_service() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-tui"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.6-sol"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-exec"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.4-mini"),
                kv_str("reasoning_effort", "low"),
            ],
        ));

        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_TUI,
            vec![
                codex_turn_count("gpt-5.6-sol", 1),
                codex_duration_metric("gpt-5.6-sol", 2500.0),
                codex_token_metric("gpt-5.6-sol", "input", 42.0),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).expect("Codex 集計が存在する");
        let xhigh = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.6-sol/xhigh"))
            .expect("TUI の xhigh バケットへ集計される");
        assert_eq!(xhigh.stats.request_count, 1);
        assert_eq!(xhigh.stats.duration_ms, 2500);
        assert_eq!(xhigh.stats.input_tokens, 42);
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.6-sol/low"))
        );
    }

    #[test]
    fn codex_handle_responses_span_updates_effort_for_later_metrics() {
        let agg = Aggregator::new();
        // 1回目: conversation_starts が high で届く。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        // 2回目: conversation_starts は届かず、handle_responses span だけが xhigh を運んでくる。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span("xhigh")],
        ));
        // その後に届くメトリクスは xhigh バケットに計上されるべき。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "input", 42.0)],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("xhigh bucket should be populated via span fallback");
        assert_eq!(bucket.stats.input_tokens, 42);
    }

    #[test]
    fn codex_handle_responses_span_without_conversation_starts_seeds_session() {
        let agg = Aggregator::new();
        // conversation_starts を一度も観測しないまま handle_responses span が先着しても、
        // effort が回収できることを確認する (provider は OpenAI 既定にフォールバック)。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span("xhigh")],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "input", 7.0)],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("xhigh bucket should be populated via span fallback");
        assert_eq!(bucket.stats.input_tokens, 7);
    }

    #[test]
    fn cumulative_temporality_is_dropped() {
        let agg = Aggregator::new();
        // Cumulative Sum を手動で組み立てる。
        let mut metric = claude_token_metric("claude-opus-4-7[1m]", "max", "input", 999);
        if let Some(MetricData::Sum(ref mut sum)) = metric.data {
            sum.aggregation_temporality = AggregationTemporality::Cumulative as i32;
        }
        let req = make_metric_req(SERVICE_CLAUDE, vec![metric]);
        agg.ingest_metrics(&req);
        let snap = agg.snapshot();
        assert!(snap.agents.is_empty());
    }

    /// 並行する複数 conversation のうち、片方だけ session が遅延到着しても、
    /// もう一方の conversation の pending tokens を巻き込まないことを確認する
    /// (`merge_codex_unknown_effort` の regression test)。
    #[test]
    fn codex_late_session_only_moves_matching_conversation_tokens() {
        let agg = Aggregator::new();
        // 2 つの conversation が同じ model で並行し、どちらも session 未着のまま
        // unknown effort バケットへ積まれている状況を作る。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-a"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-b"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "50"),
            ],
        ));
        // conv-a 用 session が遅れて high で届く。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        // conv-a の 100 tokens だけが high バケットへ移動する。
        let high = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .expect("conv-a 用 high バケットは作成されているはず");
        assert_eq!(high.stats.input_tokens, 100);
        // conv-b の 50 tokens は unknown に残ったまま。
        let unknown = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .expect("conv-b の pending は unknown バケットに残る");
        assert_eq!(unknown.stats.input_tokens, 50);
        // 全体合計は変わらないこと (二重計上・取りこぼしが無い)。
        assert_eq!(agent.total.input_tokens, 150);
    }

    /// `handle_responses` span の `conversation.id` を尊重して、対応する session 以外の
    /// effort を破壊しないことを確認する regression test。
    #[test]
    fn codex_handle_responses_span_respects_conversation_id() {
        let agg = Aggregator::new();
        // 2 つの conversation が並行する。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-b"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));
        // 最後の session は conv-b/medium。conv-a を狙った handle_responses span が xhigh を運ぶ。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("codex.request.reasoning_effort", "xhigh"),
            ])],
        ));
        // conv-b の SSE が届いたとき、effort=medium のままになっているべき
        // (conv-a の xhigh 上書きが conv-b へ波及してはならない)。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-b"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "30"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/medium"))
                .is_some_and(|b| b.stats.input_tokens == 30),
            "conv-b の token は medium バケットに残る (xhigh に巻き込まれない)"
        );
    }

    /// 回帰テスト: `conversation.id` を持たない `handle_responses` span は、どの conversation の
    /// span か分からないので、conversation ごとの session を書き換えない。
    ///
    /// Codex 0.163.0 の実ログ (2026-10-20) では `handle_responses` span の全件が
    /// `conversation.id` を持たず、親の `codex.sampling` span だけが持っていた。同じ service で
    /// effort の違う conversation が並行すると、片方の span が last session (もう片方の
    /// conversation) の記録を書き換え、その conversation の usage を別の effort へ寄せていた。
    #[test]
    fn codex_span_without_conversation_id_does_not_rewrite_other_conversation() {
        let agg = Aggregator::new();
        for (cid, effort) in [("conv-a", "high"), ("conv-b", "medium")] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_TUI,
                "codex.conversation_starts",
                vec![
                    kv_str("conversation.id", cid),
                    kv_str("provider_name", PROVIDER_OPENAI),
                    kv_str("model", "gpt-6.1-sol"),
                    kv_str("reasoning_effort", effort),
                ],
            ));
        }
        // last session は conv-b/medium。conv-a の span が conversation.id 無しで xhigh を運ぶ。
        // service 単位の fallback は更新するが (下の turn metric で確かめる)、累計の内訳は
        // 変わらないので summary の合図にはならない。
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                SERVICE_CODEX_TUI,
                vec![handle_responses_span("xhigh")],
            )),
            0
        );
        // model_reasoning_effort を持たない conv-b の SSE は、conv-b 自身の effort で振り分ける。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-b"),
                kv_str("model", "gpt-6.1-sol"),
                kv_str("input_token_count", "30"),
            ],
        ));
        // conversation.id を持たない turn metric は、service 単位の fallback を使う。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_TUI,
            vec![codex_turn_count("gpt-6.1-sol", 1)],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-6.1-sol/medium"))
                .map(|b| b.stats.input_tokens),
            Some(30),
            "conv-b の usage を別 conversation の effort へ寄せない: {:?}",
            agent.buckets
        );
        assert_eq!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-6.1-sol/xhigh"))
                .map(|b| b.stats.request_count),
            Some(1)
        );
        assert_eq!(agent.total.input_tokens, 30);
    }

    /// 回帰テスト: セッション情報の更新は、累計の内訳が変わった時だけ summary の合図として
    /// 数える。
    ///
    /// Codex は `handle_responses` span を 1 日に数万件送る (2026-10-20 の手元の実ログで
    /// codex_cli_rs 41,861 件)。effort を記録し直すだけの span まで数えると、`--summary` が
    /// trace batch ごとに同じ累計を出し続ける。逆に、遅れて届いた session で暫定バケットの
    /// usage を移した batch は、ログで届いても数える (内訳が変わったのに summary が出ない)。
    #[test]
    fn codex_session_updates_are_counted_only_when_buckets_move() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-6.1-sol"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        // 並行する conversation の span が、conversation.id 無しで effort を交互に運ぶ。
        for effort in ["high", "xhigh", "medium", "xhigh"] {
            assert_eq!(
                agg.ingest_traces(&make_trace_req(
                    SERVICE_CODEX_TUI,
                    vec![handle_responses_span(effort), handle_responses_span(effort)],
                )),
                0,
                "effort を記録し直すだけでは数えない ({effort})"
            );
        }
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                SERVICE_CODEX_TUI,
                vec![handle_responses_span_with_attrs(vec![
                    kv_str("conversation.id", "conv-a"),
                    kv_str("codex.request.reasoning_effort", "medium"),
                ])],
            )),
            0
        );

        let pending_sse = |cid: &str| {
            make_log_req(
                SERVICE_CODEX_TUI,
                "",
                vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", cid),
                    kv_str("model", "gpt-6.1-sol"),
                    kv_str("input_token_count", "40"),
                ],
            )
        };
        let starts = |cid: &str| {
            vec![
                kv_str("event.name", "codex.conversation_starts"),
                kv_str("conversation.id", cid),
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-6.1-sol"),
                kv_str("reasoning_effort", "low"),
            ]
        };
        // span event の session が、session 未着の SSE を確定バケットへ移す。
        agg.ingest_logs(&pending_sse("conv-b"));
        let span_starts = make_trace_req(
            SERVICE_CODEX_TUI,
            vec![conversation_starts_span(starts("conv-b"))],
        );
        assert_eq!(agg.ingest_traces(&span_starts), 1, "内訳が変わった");
        assert_eq!(
            agg.ingest_traces(&span_starts),
            0,
            "移す pending はもう無い"
        );
        // ログで届いた session でも、移した分を数える。
        assert_eq!(agg.ingest_logs(&pending_sse("conv-c")), 1);
        assert_eq!(
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_TUI,
                "codex.conversation_starts",
                starts("conv-c")
            )),
            1
        );
        let snap = agg.snapshot();
        assert_eq!(
            snap.agents[AGENT_CODEX]
                .buckets
                .get("azure/gpt-6.1-sol/low")
                .map(|b| b.stats.input_tokens),
            Some(80)
        );
    }

    /// 回帰テスト: 同じ conversation の pending を置き直しても、別のバケットの分を失わない。
    ///
    /// 1 件ずつ remove / insert していた頃は、置き直した先がまだ処理していない別のバケットと
    /// 同じだと、そのバケットの remove が置き直した分ごと消していた。HashMap の反復順で結果が
    /// 変わるので (レビューでの実測: 64 回中 29 回)、新しい集計器で繰り返して確かめる。
    #[test]
    fn codex_pending_rekey_keeps_usage_from_every_bucket() {
        for _ in 0..64 {
            let agg = Aggregator::new();
            let sse = |effort: Option<&str>, input: &str| {
                let mut attrs = vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", "conv-x"),
                    kv_str("model", "gpt-m"),
                    kv_str("input_token_count", input),
                ];
                if let Some(effort) = effort {
                    attrs.push(kv_str("model_reasoning_effort", effort));
                }
                make_log_req(SERVICE_CODEX_EXEC, "", attrs)
            };
            agg.ingest_logs(&sse(Some("high"), "100"));
            agg.ingest_logs(&sse(None, "10"));
            // provider を運ばない session 更新が effort を運ぶ (pending は暫定のまま置き直す)。
            agg.ingest_traces(&make_trace_req(
                SERVICE_CODEX_EXEC,
                vec![handle_responses_span_with_attrs(vec![
                    kv_str("conversation.id", "conv-x"),
                    kv_str("codex.request.reasoning_effort", "high"),
                ])],
            ));
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "codex.conversation_starts",
                vec![
                    kv_str("conversation.id", "conv-x"),
                    kv_str("provider_name", "azure"),
                    kv_str("model", "gpt-m"),
                ],
            ));

            let snap = agg.snapshot();
            let buckets = &snap.agents[AGENT_CODEX].buckets;
            assert_eq!(
                buckets
                    .get("azure/gpt-m/high")
                    .map(|b| b.stats.input_tokens),
                Some(110),
                "{buckets:?}"
            );
            assert_eq!(
                buckets.len(),
                1,
                "暫定 provider のバケットに残さない: {buckets:?}"
            );
        }
    }

    /// 回帰テスト: session の届かない conversation が大量にあっても、1 batch の処理は線形に
    /// 収まる。pending を全件なめていた頃は、1 request に 32,000 conversation で 7 秒
    /// (release) かかり、その間 write lock を持って全 batch の ACK を止めていた。
    #[test]
    fn many_pending_conversations_are_resolved_in_linear_time() {
        use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
        use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use opentelemetry_proto::tonic::resource::v1::Resource;

        const CONVERSATIONS: usize = 20_000;
        let record = |attrs: Vec<KeyValue>| LogRecord {
            attributes: attrs,
            ..Default::default()
        };
        let mut records = Vec::with_capacity(CONVERSATIONS * 2);
        for i in 0..CONVERSATIONS {
            records.push(record(vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", &format!("sse-{i}")),
                kv_str("model", "gpt-m"),
                kv_str("input_token_count", "1"),
            ]));
        }
        for i in 0..CONVERSATIONS {
            // SSE とは別の conversation の session (pending は解決されないまま残る)。
            records.push(record(vec![
                kv_str("event.name", "codex.conversation_starts"),
                kv_str("conversation.id", &format!("other-{i}")),
                kv_str("model", "gpt-m"),
            ]));
        }
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![kv_str("service.name", SERVICE_CODEX_EXEC)],
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope::default()),
                    log_records: records,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };

        let agg = Aggregator::new();
        let started = std::time::Instant::now();
        agg.ingest_logs(&req);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "pending の解決が conversation 数に対して線形でない: {elapsed:?}"
        );
        assert_eq!(
            agg.snapshot().agents[AGENT_CODEX].total.input_tokens,
            CONVERSATIONS as u64
        );
    }

    /// 回帰テスト: model 属性の無い Claude metric でも `total == Σbuckets` を保つ。
    ///
    /// 登録 (空のまま) とバケット (`unknown`) で名前がずれていた頃は、`unknown[1m]` の metric
    /// が model 無しの metric の `unknown` バケットを畳み込み、取り消し用の記録とずれていた。
    /// その後ログで token source が切り替わると、中身の無いバケットから引いて total だけが減った。
    #[test]
    fn claude_metrics_without_model_keep_totals_consistent() {
        let agg = Aggregator::new();
        let mut no_model = claude_token_metric("", "high", "input", 100);
        if let Some(MetricData::Sum(ref mut sum)) = no_model.data {
            for dp in &mut sum.data_points {
                dp.attributes.retain(|kv| kv.key != "model");
            }
        }
        agg.ingest_metrics(&make_metric_req(SERVICE_CLAUDE, vec![no_model]));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric("unknown[1m]", "high", "input", 50)],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![kv_str("effort", "high"), kv_int("input_tokens", 30)],
        ));

        let snap = agg.snapshot();
        let agent = &snap.agents[AGENT_CLAUDE];
        let sum: u64 = agent.buckets.values().map(|b| b.stats.input_tokens).sum();
        assert_eq!(agent.total.input_tokens, sum, "{:?}", agent.buckets);
    }

    #[test]
    fn codex_legacy_effort_moves_only_usage_from_the_same_service() {
        let agg = Aggregator::new();
        let start = |service, effort| {
            make_log_req(
                service,
                "codex.conversation_starts",
                vec![kv_str("model", "gpt-m"), kv_str("reasoning_effort", effort)],
            )
        };
        // 同じモデルでも TUI は SSE、Exec はメトリクスを採用する。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "codex.sse_event",
            vec![
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-m"),
                kv_int("input_token_count", 11),
            ],
        ));
        for (service, n) in [(SERVICE_CODEX_TUI, 1), (SERVICE_CODEX_EXEC, 2)] {
            agg.ingest_metrics(&make_metric_req(
                service,
                vec![
                    codex_token_metric("gpt-m", "input", 20.0),
                    codex_turn_count("gpt-m", n),
                    codex_duration_metric("gpt-m", n as f64 * 100.0),
                ],
            ));
        }
        let before = agg.snapshot();
        let unknown = &before.agents[AGENT_CODEX].buckets["OpenAI/gpt-m/unknown"].stats;
        assert_eq!(unknown.input_tokens, 31);
        assert_eq!(unknown.request_count, 3);
        assert_eq!(unknown.duration_ms, 300);

        assert_eq!(agg.ingest_logs(&start(SERVICE_CODEX_TUI, "high")), 1);
        assert_eq!(agg.ingest_logs(&start(SERVICE_CODEX_TUI, "high")), 0);
        let snap = agg.snapshot();
        let buckets = &snap.agents[AGENT_CODEX].buckets;
        let high = &buckets["OpenAI/gpt-m/high"].stats;
        assert_eq!(high.input_tokens, 11);
        assert_eq!(high.request_count, 1);
        assert_eq!(high.duration_ms, 100);
        assert_eq!(buckets["OpenAI/gpt-m/unknown"].stats.input_tokens, 20);

        // Exec はセッションの後に ID のない span で effort だけが判明する。
        assert_eq!(agg.ingest_logs(&start(SERVICE_CODEX_EXEC, "")), 0);
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                SERVICE_CODEX_EXEC,
                vec![handle_responses_span("low")],
            )),
            1
        );
        let snap = agg.snapshot();
        let agent = &snap.agents[AGENT_CODEX];
        assert_eq!(agent.buckets.len(), 2);
        let low = &agent.buckets["OpenAI/gpt-m/low"].stats;
        assert_eq!(low.input_tokens, 20);
        assert_eq!(low.request_count, 2);
        assert_eq!(low.duration_ms, 200);
        assert_eq!(agent.total.input_tokens, 31);
    }

    #[test]
    fn codex_pending_totals_track_all_token_types_until_the_last_conversation_resolves() {
        let agg = Aggregator::new();
        for id in ["a", "b", "a"] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "codex.sse_event",
                vec![
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", id),
                    kv_str("model", "gpt-m"),
                    kv_str("model_reasoning_effort", "high"),
                    kv_int("input_token_count", 10),
                    kv_int("output_token_count", 5),
                    kv_int("cached_token_count", 4),
                    kv_int("cache_write_token_count", 3),
                    kv_int("reasoning_token_count", 2),
                ],
            ));
        }
        let check = |n: u64| {
            let snap = agg.snapshot();
            let agent = &snap.agents[AGENT_CODEX];
            assert_eq!(agent.total.input_tokens, 30);
            assert_eq!(agent.total.output_tokens, 15);
            if n == 0 {
                assert_eq!(agent.buckets.len(), 1);
                assert_eq!(
                    agent.buckets["azure/gpt-m/high"].stats.cache_read_tokens,
                    12
                );
                return;
            }
            let stats = &agent.buckets["OpenAI/gpt-m/high"].stats;
            assert_eq!(stats.input_tokens, 10 * n);
            assert_eq!(stats.output_tokens, 5 * n);
            assert_eq!(stats.cache_read_tokens, 4 * n);
            assert_eq!(stats.cache_creation_tokens, 3 * n);
            assert_eq!(stats.reasoning_output_tokens, 2 * n);
        };
        check(3);
        for (id, remaining) in [("a", 1), ("b", 0)] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "codex.conversation_starts",
                vec![
                    kv_str("conversation.id", id),
                    kv_str("provider_name", "azure"),
                ],
            ));
            check(remaining);
        }
    }

    #[test]
    fn codex_pending_resolution_preserves_other_usage_after_saturation() {
        let agg = Aggregator::new();
        let sse = |cid, tokens| {
            make_log_req(
                SERVICE_CODEX_TUI,
                "codex.sse_event",
                vec![
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", cid),
                    kv_str("model", "gpt-m"),
                    kv_int("input_token_count", tokens),
                ],
            )
        };
        for n in [i64::MAX, i64::MAX, 1, 5] {
            agg.ingest_logs(&sse("a", n));
        }
        agg.ingest_logs(&sse("b", 7));
        agg.ingest_logs(&sse("", 3));
        assert_eq!(
            agg.snapshot().agents[AGENT_CODEX].total.input_tokens,
            u64::MAX
        );

        // 公開値が上限に達しても、別の会話と ID なしの内訳を失わない。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "a"),
                kv_str("provider_name", "azure"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        let snap = agg.snapshot();
        let buckets = &snap.agents[AGENT_CODEX].buckets;
        assert_eq!(buckets["azure/gpt-m/high"].stats.input_tokens, u64::MAX);
        assert_eq!(buckets["OpenAI/gpt-m/unknown"].stats.input_tokens, 10);

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_TUI,
            "codex.conversation_starts",
            vec![kv_str("model", "gpt-m"), kv_str("reasoning_effort", "low")],
        ));
        let snap = agg.snapshot();
        let buckets = &snap.agents[AGENT_CODEX].buckets;
        assert_eq!(buckets["OpenAI/gpt-m/low"].stats.input_tokens, 3);
        assert_eq!(buckets["OpenAI/gpt-m/unknown"].stats.input_tokens, 7);
    }

    /// conversation.id を一切持たない古い telemetry では、conversation.id 無しの span が
    /// unknown バケットへ積んだ usage を確定した effort へ移す互換処理を保つ。
    #[test]
    fn codex_span_effort_still_resolves_legacy_unknown_bucket() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                SERVICE_CODEX_EXEC,
                vec![handle_responses_span("high")],
            )),
            1
        );

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
                .map(|b| b.stats.input_tokens),
            Some(100)
        );
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
        );
    }

    /// `int_attr` / `f64_attr` が NaN / Infinity を受け取った時、累計を破壊しないことを確認する。
    #[test]
    fn claude_api_request_log_ignores_non_finite_double_values() {
        let agg = Aggregator::new();
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-7"),
                kv_str("effort", "max"),
                // double で infinity / NaN が紛れても、累計が壊れないこと。
                kv_double("input_tokens", f64::INFINITY),
                kv_double("output_tokens", f64::NAN),
                kv_double("duration_ms", f64::NEG_INFINITY),
                kv_double("cost_usd", f64::INFINITY),
            ],
        );
        agg.ingest_logs(&log_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent.buckets.get("anthropic/claude-opus-4-7/max").unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 0);
        assert_eq!(bucket.stats.output_tokens, 0);
        assert_eq!(bucket.stats.duration_ms, 0);
        assert!(
            bucket.stats.cost_usd.is_finite() && bucket.stats.cost_usd == 0.0,
            "cost_usd は有限な 0 を保つ"
        );
    }

    /// metric の double 値が `u64` 範囲外でも、飽和した巨大値を累計に混ぜないことを確認する。
    #[test]
    fn metric_double_values_outside_u64_range_are_ignored() {
        let in_range = make_double_dp(vec![], 42.9);
        assert_eq!(number_value_as_u64(&in_range), 42);

        let too_large_number = make_double_dp(vec![], f64::MAX);
        assert_eq!(number_value_as_u64(&too_large_number), 0);

        let rounded_past_u64_max = make_double_dp(vec![], u64::MAX as f64);
        assert_eq!(number_value_as_u64(&rounded_past_u64_max), 0);

        let too_large_histogram = make_hist_dp(vec![], f64::MAX);
        assert_eq!(histogram_sum_as_u64(&too_large_histogram), 0);

        let rounded_histogram = make_hist_dp(vec![], u64::MAX as f64);
        assert_eq!(histogram_sum_as_u64(&rounded_histogram), 0);
    }

    /// 欠測マーカーに値が残っていても、集計や token source の選択には使わない。
    #[test]
    fn no_recorded_value_metrics_do_not_affect_usage_or_sources() {
        let agg = Aggregator::new();
        for (service, mut metrics) in [
            (
                SERVICE_CLAUDE,
                vec![
                    claude_token_metric("test-model", "high", "input", 999),
                    claude_cost_metric("test-model", "high", 9.0),
                ],
            ),
            (
                SERVICE_CODEX_EXEC,
                vec![
                    codex_token_metric("test-model", "input", 999.0),
                    codex_turn_count("test-model", 99),
                    codex_duration_metric("test-model", 999.0),
                ],
            ),
        ] {
            for metric in &mut metrics {
                // flags は bit field。将来のフラグと同時に立つ場合も欠測として扱う。
                match metric.data.as_mut().unwrap() {
                    MetricData::Sum(sum) => {
                        for point in &mut sum.data_points {
                            point.flags = 3;
                        }
                    }
                    MetricData::Histogram(hist) => {
                        for point in &mut hist.data_points {
                            point.flags = 3;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            assert_eq!(agg.ingest_metrics(&make_metric_req(service, metrics)), 0);
        }
        assert!(agg.snapshot().agents.is_empty());

        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![kv_str("model", "test-model"), kv_int("input_tokens", 5)],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "test-model"),
                kv_int("input_token_count", 7),
            ],
        ));
        let snapshot = agg.snapshot();
        assert_eq!(snapshot.agents[AGENT_CLAUDE].total.input_tokens, 5);
        assert_eq!(snapshot.agents[AGENT_CODEX].total.input_tokens, 7);
        assert_eq!(snapshot.agents[AGENT_CODEX].total.request_count, 0);
        assert_eq!(snapshot.agents[AGENT_CODEX].total.duration_ms, 0);
    }

    #[test]
    fn claude_missing_metric_points_do_not_rename_existing_buckets() {
        for mut metric in [
            claude_token_metric("test-model[1m]", "high", "input", 9),
            claude_cost_metric("test-model[1m]", "high", 9.0),
        ] {
            let agg = Aggregator::new();
            let log = make_log_req(
                SERVICE_CLAUDE,
                "claude_code.api_request",
                vec![
                    kv_str("model", "test-model"),
                    kv_str("effort", "high"),
                    kv_int("input_tokens", 5),
                ],
            );
            agg.ingest_logs(&log);
            let Some(MetricData::Sum(sum)) = metric.data.as_mut() else {
                unreachable!();
            };
            sum.data_points[0].flags = DataPointFlags::NoRecordedValueMask as u32;
            assert_eq!(
                agg.ingest_metrics(&make_metric_req(SERVICE_CLAUDE, vec![metric])),
                0
            );

            agg.ingest_logs(&log);
            let snapshot = agg.snapshot();
            let agent = &snapshot.agents[AGENT_CLAUDE];
            assert_eq!(agent.buckets.len(), 1);
            assert_eq!(
                agent.buckets["anthropic/test-model/high"]
                    .stats
                    .input_tokens,
                10
            );
        }
    }

    #[test]
    fn unknown_data_point_flags_preserve_recorded_values() {
        let mut integer = make_int_dp(vec![], 42);
        let mut double = make_double_dp(vec![], 42.5);
        let mut histogram = make_hist_dp(vec![], 42.5);
        for flags in [0, 2, 1 << 31] {
            integer.flags = flags;
            double.flags = flags;
            histogram.flags = flags;
            assert_eq!(number_value_as_u64(&integer), 42);
            assert_eq!(number_value_as_f64(&double), 42.5);
            assert_eq!(histogram_sum_as_u64(&histogram), 42);
        }
    }

    /// `conversation_id` 付きの SSE 完了ログを受けた後、別 conversation の session が
    /// 届いても、unknown バケットの内容が無関係な effort バケットへ移動しないことを確認する。
    #[test]
    fn codex_session_for_unrelated_conversation_does_not_move_pending_tokens() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-a"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "100"),
            ],
        ));
        // 関係ない conv-b の session が medium で届く。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-b"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/medium")),
            "conv-b の session で conv-a の pending を medium へ動かしてはならない"
        );
        let unknown = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(unknown.stats.input_tokens, 100);
    }

    /// `i64::MAX`(2^63-1) は f64 で表現できず `i64::MAX as f64` は 2^63 に丸め上がる。
    /// この境界の double を受け入れると `as i64` で `i64::MAX` にサチり、untrusted source が
    /// 累計へ巨大値を注入できてしまう。上限は strict `<` で弾くことを固定する。
    #[test]
    fn int_attr_rejects_double_saturating_to_i64_max() {
        let saturating = vec![kv_double("duration_ms", i64::MAX as f64)];
        assert_eq!(int_attr(&saturating, "duration_ms"), None);
        assert_eq!(u64_attr(&saturating, "duration_ms"), 0);

        // 範囲内の double は over-reject せずそのまま採用する。
        let in_range = vec![kv_double("duration_ms", 1_000_000_000_000.0)];
        assert_eq!(int_attr(&in_range, "duration_ms"), Some(1_000_000_000_000));

        // api_request 経路でも、サチる duration が累計へ混入しないこと。
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-8"),
                kv_str("effort", "max"),
                kv_double("duration_ms", i64::MAX as f64),
            ],
        ));
        let snap = agg.snapshot();
        let bucket = snap.agents[AGENT_CLAUDE]
            .buckets
            .get("anthropic/claude-opus-4-8/max")
            .unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.duration_ms, 0, "サチる duration は 0 に倒す");
    }

    /// 外部から届く数値の境界: 負の値・-0.0・NaN・±Infinity・範囲外は 0 (属性は `None`) に
    /// 倒し、2^53 のような範囲内の大きな値は丸めずに採用する。文字列の数値も有限値だけを読む。
    #[test]
    fn numeric_helpers_clamp_untrusted_values_at_their_bounds() {
        for (dp, expected) in [
            (make_int_dp(vec![], -1), 0),
            (make_int_dp(vec![], i64::MIN), 0),
            (make_int_dp(vec![], i64::MAX), i64::MAX as u64),
            (make_double_dp(vec![], -0.0), 0),
            (make_double_dp(vec![], -1.5), 0),
            (make_double_dp(vec![], f64::NAN), 0),
            (make_double_dp(vec![], f64::INFINITY), 0),
            (make_double_dp(vec![], f64::NEG_INFINITY), 0),
            (make_double_dp(vec![], 0.999), 0),
            (
                make_double_dp(vec![], 9_007_199_254_740_992.0),
                9_007_199_254_740_992,
            ),
        ] {
            assert_eq!(number_value_as_u64(&dp), expected, "{:?}", dp.value);
        }
        for (dp, expected) in [
            (make_double_dp(vec![], -2.0), 0.0),
            (make_double_dp(vec![], f64::NAN), 0.0),
            (make_double_dp(vec![], f64::INFINITY), 0.0),
            (make_int_dp(vec![], -3), 0.0),
            (make_double_dp(vec![], 0.25), 0.25),
        ] {
            assert_eq!(number_value_as_f64(&dp), expected, "{:?}", dp.value);
        }

        let mut no_sum = make_hist_dp(vec![], 1.0);
        no_sum.sum = None;
        assert_eq!(histogram_sum_as_u64(&no_sum), 0);
        assert_eq!(histogram_sum_as_u64(&make_hist_dp(vec![], -1.0)), 0);
        assert_eq!(histogram_sum_as_u64(&make_hist_dp(vec![], f64::NAN)), 0);

        let attrs = vec![
            kv_str("nan", "NaN"),
            kv_str("inf", "inf"),
            kv_str("overflow", "1e400"),
            kv_str("text", "1.5"),
            kv_str("negative", "-5"),
            kv_double("negative_double", -2.5),
            kv_int("int", 7),
        ];
        assert_eq!(f64_attr(&attrs, "nan"), None);
        assert_eq!(f64_attr(&attrs, "inf"), None);
        assert_eq!(
            f64_attr(&attrs, "overflow"),
            None,
            "文字列から溢れた Infinity も弾く"
        );
        assert_eq!(f64_attr(&attrs, "text"), Some(1.5));
        assert_eq!(f64_attr(&attrs, "int"), Some(7.0));
        assert_eq!(f64_attr(&attrs, "missing"), None);
        assert_eq!(int_attr(&attrs, "negative"), Some(-5));
        assert_eq!(u64_attr(&attrs, "negative"), 0, "負の値は 0 に倒す");
        assert_eq!(u64_attr(&attrs, "negative_double"), 0);
        assert_eq!(u64_attr(&attrs, "missing"), 0);

        // 加算: 非有限・負の値は 0 として扱い、和が溢れたら f64::MAX に張り付ける。
        assert_eq!(finite_saturating_add_f64(f64::NAN, 1.0), 1.0);
        assert_eq!(finite_saturating_add_f64(-1.0, 2.0), 2.0);
        assert_eq!(finite_saturating_add_f64(1.0, f64::NEG_INFINITY), 1.0);
        assert_eq!(finite_saturating_add_f64(f64::MAX, f64::MAX), f64::MAX);
    }

    /// 実ログでは `handle_responses` span が `gen_ai.usage.*` を持ち、その値は
    /// `codex.turn.token_usage` metric と完全一致する (同一 usage の別表現)。
    /// span 経路は effort 補完専用であり、ここから token を計上すると三重計上になる。
    #[test]
    fn codex_handle_responses_span_usage_does_not_double_count_metric() {
        let agg = Aggregator::new();
        // turn metric が usage を計上する。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.5", "input", 100.0),
                codex_token_metric("gpt-5.5", "output", 20.0),
            ],
        ));
        // 同一 usage を gen_ai.usage.* で持つ span が届いても、effort 補完だけ行い
        // token は二重計上しない。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("codex.request.reasoning_effort", "high"),
                kv_int("gen_ai.usage.input_tokens", 100),
                kv_int("gen_ai.usage.cache_read.input_tokens", 64),
                kv_int("gen_ai.usage.output_tokens", 20),
                kv_int("codex.usage.reasoning_output_tokens", 5),
                kv_int("codex.usage.total_tokens", 120),
            ])],
        ));
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(
            agent.total.input_tokens, 100,
            "span 由来で input を二重計上しない"
        );
        assert_eq!(
            agent.total.output_tokens, 20,
            "span 由来で output を二重計上しない"
        );
        assert_eq!(
            agent.total.cache_read_tokens, 0,
            "metric は cached_input を持たないため、span の cache を勝手に足さない"
        );
    }

    /// 実ログの `session_task.turn` span には `codex.turn.token_usage.*` が載るが、
    /// 同じ値は `codex.turn.token_usage` metric と `codex.sse_event` 完了ログにも現れる。
    /// trace span は source of truth にせず、metric/log 経路だけを計上する。
    #[test]
    fn codex_session_task_turn_span_usage_does_not_double_count_metric() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.5", "input", 100.0),
                codex_token_metric("gpt-5.5", "output", 20.0),
                codex_token_metric("gpt-5.5", "cached_input", 64.0),
                codex_token_metric("gpt-5.5", "reasoning_output", 5.0),
            ],
        ));

        let count = agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![opentelemetry_proto::tonic::trace::v1::Span {
                trace_id: vec![1; 16],
                span_id: vec![2; 8],
                trace_state: String::new(),
                parent_span_id: vec![],
                flags: 0,
                name: "session_task.turn".into(),
                kind: 0,
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                attributes: vec![
                    kv_str("model", "gpt-5.5"),
                    kv_str("codex.turn.reasoning_effort", "xhigh"),
                    kv_int("codex.turn.token_usage.input_tokens", 100),
                    kv_int("codex.turn.token_usage.output_tokens", 20),
                    kv_int("codex.turn.token_usage.cached_input_tokens", 64),
                    kv_int("codex.turn.token_usage.reasoning_output_tokens", 5),
                    kv_int("codex.turn.token_usage.total_tokens", 120),
                ],
                dropped_attributes_count: 0,
                events: vec![],
                dropped_events_count: 0,
                links: vec![],
                dropped_links_count: 0,
                status: None,
            }],
        ));

        assert_eq!(count, 0);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 100);
        assert_eq!(agent.total.output_tokens, 20);
        assert_eq!(agent.total.cache_read_tokens, 64);
        assert_eq!(agent.total.reasoning_output_tokens, 5);
    }

    /// 実ログでは `session_task.review` span にも `codex.turn.token_usage.*` が載る。
    /// `session_task.turn` と同じく trace span は source of truth にしない。
    #[test]
    fn codex_session_task_review_span_usage_does_not_double_count_metric() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![
                codex_token_metric("gpt-5.5", "input", 100.0),
                codex_token_metric("gpt-5.5", "output", 20.0),
                codex_token_metric("gpt-5.5", "cached_input", 64.0),
                codex_token_metric("gpt-5.5", "reasoning_output", 5.0),
            ],
        ));

        let count = agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![opentelemetry_proto::tonic::trace::v1::Span {
                trace_id: vec![1; 16],
                span_id: vec![2; 8],
                trace_state: String::new(),
                parent_span_id: vec![],
                flags: 0,
                name: "session_task.review".into(),
                kind: 0,
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                attributes: vec![
                    kv_str("model", "gpt-5.5"),
                    kv_str("codex.turn.reasoning_effort", "xhigh"),
                    kv_int("codex.turn.token_usage.input_tokens", 100),
                    kv_int("codex.turn.token_usage.output_tokens", 20),
                    kv_int("codex.turn.token_usage.cached_input_tokens", 64),
                    kv_int("codex.turn.token_usage.reasoning_output_tokens", 5),
                    kv_int("codex.turn.token_usage.total_tokens", 120),
                ],
                dropped_attributes_count: 0,
                events: vec![],
                dropped_events_count: 0,
                links: vec![],
                dropped_links_count: 0,
                status: None,
            }],
        ));

        assert_eq!(count, 0);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 100);
        assert_eq!(agent.total.output_tokens, 20);
        assert_eq!(agent.total.cache_read_tokens, 64);
        assert_eq!(agent.total.reasoning_output_tokens, 5);
    }

    /// 実 CI ログでは同一ジョブ内で複数 conversation が high / xhigh の別 effort で並走する。
    /// `conversation.id` 単位で effort を引き当て、それぞれ別バケットへ正しく計上できること。
    #[test]
    fn codex_concurrent_high_and_xhigh_conversations_are_bucketed_separately() {
        let agg = Aggregator::new();
        for (cid, effort) in [("conv-high", "high"), ("conv-xhigh", "xhigh")] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "",
                vec![
                    kv_str("event.name", "codex.conversation_starts"),
                    kv_str("conversation.id", cid),
                    kv_str("provider_name", PROVIDER_OPENAI),
                    kv_str("model", "gpt-5.5"),
                    kv_str("reasoning_effort", effort),
                ],
            ));
        }
        for (cid, input, output) in [("conv-high", 100, 10), ("conv-xhigh", 200, 20)] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "",
                vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", cid),
                    kv_str("model", "gpt-5.5"),
                    kv_int("input_token_count", input),
                    kv_int("output_token_count", output),
                ],
            ));
        }

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let high = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/high"))
            .expect("high バケット");
        assert_eq!(high.stats.input_tokens, 100);
        assert_eq!(high.stats.output_tokens, 10);
        let xhigh = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("xhigh バケット");
        assert_eq!(xhigh.stats.input_tokens, 200);
        assert_eq!(xhigh.stats.output_tokens, 20);
        // 別 conversation を unknown へ取りこぼさず、合算は両者の和になる。
        assert_eq!(agent.total.input_tokens, 300);
        assert_eq!(agent.total.output_tokens, 30);
    }

    /// 実ログ形状: `codex.turn.token_usage` は 1 つの metric の中に input / output /
    /// cached_input / reasoning_output / total の data point をまとめて載せる
    /// (CI 実ログの形)。`total` は他種別と重複するため無視し、残りを同じ bucket へ
    /// 集計することを検証する。token_type ごとに metric を分ける既存テストとは別に、
    /// 1 metric 複数 data point の実形状を押さえる。
    #[test]
    fn codex_turn_token_usage_single_metric_multi_points_skips_total() {
        let agg = Aggregator::new();
        let metric = Metric {
            name: "codex.turn.token_usage".into(),
            description: String::new(),
            unit: String::new(),
            metadata: vec![],
            data: Some(delta_hist(vec![
                make_hist_dp(
                    vec![kv_str("model", "gpt-5.5"), kv_str("token_type", "input")],
                    2_709_567.0,
                ),
                make_hist_dp(
                    vec![kv_str("model", "gpt-5.5"), kv_str("token_type", "output")],
                    11_905.0,
                ),
                make_hist_dp(
                    vec![
                        kv_str("model", "gpt-5.5"),
                        kv_str("token_type", "cached_input"),
                    ],
                    2_568_064.0,
                ),
                make_hist_dp(
                    vec![
                        kv_str("model", "gpt-5.5"),
                        kv_str("token_type", "reasoning_output"),
                    ],
                    5_775.0,
                ),
                make_hist_dp(
                    vec![kv_str("model", "gpt-5.5"), kv_str("token_type", "total")],
                    2_721_472.0,
                ),
            ])),
        };
        agg.ingest_metrics(&make_metric_req(SERVICE_CODEX_EXEC, vec![metric]));
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/{UNKNOWN}"))
            .unwrap();
        assert_eq!(bucket.stats.input_tokens, 2_709_567);
        assert_eq!(bucket.stats.output_tokens, 11_905);
        assert_eq!(bucket.stats.cache_read_tokens, 2_568_064);
        assert_eq!(bucket.stats.reasoning_output_tokens, 5_775);
        // total(2_721_472) は input 等と重複するため加算されない。
        assert_eq!(agent.total.input_tokens, 2_709_567);
    }

    /// 実ログ形状: `claude_code.api_request` は `cost_usd` を DoubleValue で送り、
    /// 併せて `cost_usd_micros` など otel-logger が集計に使わない付随属性も持つ。
    /// DoubleValue から cost を読み取り、未対応属性は無視して 1 リクエストとして
    /// 計上することを検証する (新モデル名 `claude-opus-4-8` / `effort=max` の形)。
    #[test]
    fn claude_api_request_log_reads_double_cost_and_ignores_extra_attrs() {
        let agg = Aggregator::new();
        let log_req = make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-4-8"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 3874),
                kv_int("output_tokens", 552),
                kv_int("cache_read_tokens", 16216),
                kv_int("cache_creation_tokens", 25277),
                kv_double("cost_usd", 0.294048),
                kv_int("cost_usd_micros", 294048),
                kv_int("duration_ms", 6084),
            ],
        );
        agg.ingest_logs(&log_req);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket = agent.buckets.get("anthropic/claude-opus-4-8/max").unwrap();
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 3874);
        assert_eq!(bucket.stats.output_tokens, 552);
        assert_eq!(bucket.stats.cache_read_tokens, 16216);
        assert_eq!(bucket.stats.cache_creation_tokens, 25277);
        assert_eq!(bucket.stats.duration_ms, 6084);
        assert!((bucket.stats.cost_usd - 0.294048).abs() < 1e-9);
    }

    /// キャッシュ作成の保持期間別内訳は合計の別表現で、加算対象ではない。
    /// logs と metrics の到着順にかかわらず、合計を一度だけ計上する。
    #[test]
    fn claude_cache_creation_breakdown_does_not_double_count_total() {
        for metrics_first in [true, false] {
            let agg = Aggregator::new();
            let metrics = make_metric_req(
                SERVICE_CLAUDE,
                vec![claude_token_metric(
                    "test-model",
                    "high",
                    "cacheCreation",
                    1000,
                )],
            );
            if metrics_first {
                agg.ingest_metrics(&metrics);
            }
            agg.ingest_logs(&make_log_req(
                SERVICE_CLAUDE,
                "claude_code.api_request",
                vec![
                    kv_str("model", "test-model"),
                    kv_str("effort", "high"),
                    kv_str("cache_creation_tokens", "1000"),
                    kv_str("cache_creation_1h_tokens", "300"),
                    kv_str("cache_creation_5m_tokens", "700"),
                ],
            ));
            if !metrics_first {
                agg.ingest_metrics(&metrics);
            }
            let snapshot = agg.snapshot();
            let agent = &snapshot.agents[AGENT_CLAUDE];
            assert_eq!(agent.total.cache_creation_tokens, 1000);
            assert_eq!(agent.total.request_count, 1);
            assert_eq!(agent.buckets.len(), 1);
            assert_eq!(
                agent.buckets["anthropic/test-model/high"]
                    .stats
                    .cache_creation_tokens,
                agent.total.cache_creation_tokens,
            );
        }
    }

    /// バグ回帰: `conversation.id` 付きの `handle_responses` span が effort を補完する際、
    /// 別 conversation の `codex_last_session` を上書きしてはならない。上書きすると、
    /// conversation.id を持たない後続 metric (turn count / duration) の effort バケットが
    /// 無関係な conversation の span に引きずられる。
    #[test]
    fn codex_handle_responses_span_with_conversation_id_keeps_last_session() {
        let agg = Aggregator::new();
        // conv-a/high を登録。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        // conv-b/medium を登録。last session は conv-b/medium になる。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-b"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));
        // conv-a を狙った handle_responses span が xhigh を運ぶ (conversation.id=conv-a)。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("codex.request.reasoning_effort", "xhigh"),
            ])],
        ));
        // conversation.id を持たない turn count metric が届く。last session は依然
        // conv-b/medium のはずなので medium バケットに入る (conv-a の xhigh に汚染されない)。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_turn_count("gpt-5.5", 1)],
        ));
        // conv-a 自身の SSE が来れば、span で更新された xhigh で計上される
        // (codex_sessions[conv-a] は xhigh に更新されている)。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-a"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "10"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let medium = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/medium"))
            .expect("conversation.id 無し metric は last session(conv-b/medium)の effort を使う");
        assert_eq!(medium.stats.request_count, 1);
        // medium バケットに conv-a の token が混ざっていないこと。
        assert_eq!(medium.stats.input_tokens, 0);
        let xhigh = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("conv-a の SSE は span で更新された xhigh バケットへ入る");
        assert_eq!(xhigh.stats.input_tokens, 10);
    }

    /// バグ回帰: Codex 0.140.0+ の Apps Server (`service.name=codex-app-server`)
    /// から届く `codex.conversation_starts` + `codex.sse_event` を取りこぼさず、
    /// Codex 系の集計対象として扱う。
    #[test]
    fn codex_app_server_logs_are_aggregated() {
        let agg = Aggregator::new();
        // session を Apps Server サービスから登録。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_APP_SERVER,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-app-server"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));

        // SSE 完了ログにも Apps Server サービスがセットされる。
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_APP_SERVER,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-app-server"),
                kv_str("model", "gpt-5.5"),
                kv_int("input_token_count", 1000),
                kv_int("output_token_count", 200),
                kv_int("cached_token_count", 50),
                kv_int("reasoning_token_count", 30),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).expect("codex agent");
        let bucket = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("xhigh バケット");
        assert_eq!(bucket.stats.input_tokens, 1000);
        assert_eq!(bucket.stats.output_tokens, 200);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.reasoning_output_tokens, 30);
    }

    #[test]
    fn codex_desktop_telemetry_is_aggregated_without_double_count() {
        let agg = Aggregator::new();
        let service = "Codex Desktop";
        agg.ingest_logs(&make_log_req(
            service,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "desktop-conversation"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "desktop-model"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        // Desktop も span から当該 conversation の effort を補完する。effort を記録し直す
        // だけでは累計の内訳は変わらないので、summary の合図 (戻り値) は 0 のまま。
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                service,
                vec![handle_responses_span_with_attrs(vec![
                    kv_str("conversation.id", "desktop-conversation"),
                    kv_str("codex.request.reasoning_effort", "xhigh"),
                ])],
            )),
            0
        );
        assert_eq!(
            agg.ingest_logs(&make_log_req(
                service,
                "",
                vec![
                    kv_str("event.name", "codex.sse_event"),
                    kv_str("event.kind", "response.completed"),
                    kv_str("conversation.id", "desktop-conversation"),
                    kv_str("model", "desktop-model"),
                    kv_int("input_token_count", 100),
                    kv_int("output_token_count", 20),
                    kv_int("cached_token_count", 50),
                    kv_int("reasoning_token_count", 7),
                ],
            )),
            1
        );
        // 同じ usage の後着 metrics は加算せず、turn 数と所要時間だけを補う。
        assert_eq!(
            agg.ingest_metrics(&make_metric_req(
                service,
                vec![
                    codex_token_metric("desktop-model", "input", 100.0),
                    codex_token_metric("desktop-model", "output", 20.0),
                    codex_turn_count("desktop-model", 1),
                    codex_duration_metric("desktop-model", 500.0),
                ]
            )),
            2
        );
        let snap = agg.snapshot();
        let stats = &snap.agents[AGENT_CODEX];
        let bucket = &stats.buckets["OpenAI/desktop-model/xhigh"];
        assert_eq!(stats.buckets.len(), 1);
        assert_eq!(stats.total.input_tokens, 100);
        assert_eq!(bucket.stats.output_tokens, 20);
        assert_eq!(bucket.stats.cache_read_tokens, 50);
        assert_eq!(bucket.stats.reasoning_output_tokens, 7);
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.duration_ms, 500);
    }

    #[test]
    fn codex_exec_server_operational_traces_do_not_affect_usage() {
        let agg = Aggregator::new();
        assert_eq!(
            agg.ingest_traces(&make_trace_req(
                "codex-exec-server",
                vec![opentelemetry_proto::tonic::trace::v1::Span {
                    name: "fs.get_metadata".to_string(),
                    attributes: vec![kv_str("conversation.id", "exec-conversation")],
                    ..Default::default()
                }],
            )),
            0
        );
        assert!(agg.snapshot().agents.is_empty());
    }

    /// `codex-app-server` サービスでも tool-only な SSE completion は token usage に
    /// 加算しない (`input_token_count == tool_token_count` で他が 0 の挙動を維持)。
    #[test]
    fn codex_app_server_sse_tool_only_completion_is_ignored() {
        let agg = Aggregator::new();
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_APP_SERVER,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "23067"),
                kv_str("output_token_count", "0"),
                kv_int("cached_token_count", 0),
                kv_int("reasoning_token_count", 0),
                kv_str("tool_token_count", "23067"),
            ],
        ));

        assert_eq!(count, 0);
        assert!(!agg.snapshot().agents.contains_key(AGENT_CODEX));
    }

    /// `codex-app-server` サービスからの `handle_responses` span による
    /// effort 補完も Codex 系として扱う (現状 metrics は来ないが、将来追加されても
    /// 集計経路を統一しておく)。
    #[test]
    fn codex_app_server_handle_responses_span_is_aggregated() {
        let agg = Aggregator::new();
        let updates = agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_APP_SERVER,
            vec![handle_responses_span_with_attrs(vec![kv_str(
                "codex.request.reasoning_effort",
                "xhigh",
            )])],
        ));
        // span だけでは累計の内訳は変わらないので、summary の合図にはならない。
        assert_eq!(updates, 0);
        // それでも session は seed され、後続の metric は span の effort で振り分けられる。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_APP_SERVER,
            vec![codex_turn_count("gpt-5.5", 1)],
        ));
        let snap = agg.snapshot();
        assert_eq!(
            snap.agents[AGENT_CODEX]
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
                .map(|b| b.stats.request_count),
            Some(1)
        );
    }

    /// `is_codex_service` は Desktop と各 Codex server も Codex として扱い、
    /// 既存の Claude や未知の service.name は false で弾く。
    #[test]
    fn is_codex_service_recognizes_all_codex_binaries() {
        assert!(is_codex_service(SERVICE_CODEX_TUI));
        assert!(is_codex_service(SERVICE_CODEX_EXEC));
        assert!(is_codex_service(SERVICE_CODEX_APP_SERVER));
        assert!(is_codex_service(SERVICE_CODEX_MCP_SERVER));
        assert!(is_codex_service(SERVICE_CODEX_DESKTOP));
        assert!(is_codex_service(SERVICE_CODEX_EXEC_SERVER));
        assert!(!is_codex_service(SERVICE_CLAUDE));
        assert!(!is_codex_service(""));
        assert!(!is_codex_service("codex-unknown"));
        // 大小文字違いは別 service として扱う (OTLP exporter 側で正規化される前提)。
        assert!(!is_codex_service("Codex_Exec"));
    }

    /// 実ログ形状 (codex-app-server から届く `codex.sse_event`) の最小再現:
    /// `input_token_count` が `stringValue` で送られても u64 として読み取り、
    /// xhigh セッションのバケットへ取りこぼさず集計する。
    #[test]
    fn codex_app_server_sse_string_input_tokens_are_parsed() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_APP_SERVER,
            "",
            vec![
                kv_str("event.name", "codex.conversation_starts"),
                kv_str("conversation.id", "conv-string"),
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-5.5"),
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));
        // 実ログ通り stringValue で input/output が送られるケース。
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_APP_SERVER,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-string"),
                kv_str("model", "gpt-5.5"),
                kv_str("input_token_count", "1234"),
                kv_str("output_token_count", "56"),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let bucket = snap
            .agents
            .get(AGENT_CODEX)
            .unwrap()
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect("xhigh バケット");
        assert_eq!(bucket.stats.input_tokens, 1234);
        assert_eq!(bucket.stats.output_tokens, 56);
    }

    /// バグ回帰: `codex_last_session` が None の初回 seed では、`conversation.id` 付きの
    /// `handle_responses` span でも last session を更新する。これを怠ると、後続の
    /// conversation.id を持たない metric が `codex_last_session=None` のせいで
    /// `effort=unknown` バケットへ落ち、span から拾えた effort 情報が失われる。
    /// 別 conversation の上書きを防ぐ既存方針 (codex_handle_responses_span_with_conversation_id_keeps_last_session)
    /// は、last session が None でない場合のみ適用するのが正しい。
    #[test]
    fn codex_handle_responses_span_with_conversation_id_seeds_empty_last_session() {
        let agg = Aggregator::new();
        // 初回の handle_responses span が conversation.id=conv-a/effort=xhigh を運ぶ。
        // conversation_starts は未着、codex_last_session も None の状態。
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("conversation.id", "conv-a"),
                kv_str("codex.request.reasoning_effort", "xhigh"),
            ])],
        ));
        // 続けて conversation.id を持たない metric が届く。last session を初回 seed
        // できていれば xhigh バケットへ入り、できていなければ unknown バケットへ落ちる。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-5.5", "input", 42.0)],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let xhigh = agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.5/xhigh"))
            .expect(
                "conversation.id 付き初回 span が last session を seed して xhigh で計上される",
            );
        assert_eq!(xhigh.stats.input_tokens, 42);
        // unknown バケットに漏れていないこと (last session 未 seed のとき発生する旧バグ)。
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.5/unknown"))
        );
    }

    /// バグ回帰: SSE 完了ログが session 未着のまま到着すると、pending エントリは
    /// `codex_provider_from_session(None)` のデフォルト (OpenAI) で keyed される。
    /// 後で conversation_starts が非デフォルト provider (Azure / openai-compatible
    /// custom endpoint) で届いた場合、旧実装は `provider=session の provider` だけで
    /// pending を引いていたため lookup が miss し、unknown バケットの値が永久に残った。
    /// 修正後は `(model, conversation_id)` でマッチする pending すべてを取得し、
    /// 各 from バケットから to バケットへ移動する。
    #[test]
    fn codex_late_session_with_nondefault_provider_moves_pending() {
        let agg = Aggregator::new();
        // 先に SSE 完了ログを受ける。session は未着なので、pending は
        // 実ログの model_reasoning_effort を使った OpenAI/gpt-5.6-terra/high バケットへ
        // 暫定計上される。provider は session が届くまで既定の OpenAI になる。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-x"),
                kv_str("model", "gpt-5.6-terra"),
                kv_str("model_reasoning_effort", "high"),
                kv_str("input_token_count", "100"),
            ],
        ));
        let provisional = agg.snapshot();
        let provisional_agent = provisional.agents.get(AGENT_CODEX).unwrap();
        let provisional_bucket = provisional_agent
            .buckets
            .get(&format!("{PROVIDER_OPENAI}/gpt-5.6-terra/high"))
            .expect("session 未着でも実ログの model_reasoning_effort=high を保持する");
        assert_eq!(provisional_bucket.stats.input_tokens, 100);
        assert!(
            !provisional_agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.6-terra/{UNKNOWN}"))
        );
        // 後から conversation_starts が provider_name=azure で届く。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-x"),
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-5.6-terra"),
                // session より response に近い SSE の high を優先する。
                kv_str("reasoning_effort", "xhigh"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        // pending が move されて azure/gpt-5.6-terra/high バケットに移っているはず。
        let bucket = agent
            .buckets
            .get("azure/gpt-5.6-terra/high")
            .expect("azure/gpt-5.6-terra/high バケットへ移動しているはず");
        assert_eq!(bucket.stats.input_tokens, 100);
        assert!(
            !agent.buckets.contains_key("azure/gpt-5.6-terra/xhigh"),
            "session の xhigh で SSE の high を上書きしない"
        );
        // SSE 時に暫定計上された OpenAI/gpt-5.6-terra/high バケットは空になり、
        // 0 値で残らないこと (move_codex_bucket_stats が空になったら削除する)。
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.6-terra/high")),
            "SSE 時の OpenAI/gpt-5.6-terra/high バケットは pending の移動後に削除されるべき"
        );
    }

    /// session に reasoning_effort が無くても、SSE 自身の既知 effort を使って
    /// 暫定 OpenAI provider から遅着した非デフォルト provider へ移動する。
    #[test]
    fn codex_late_session_without_effort_moves_known_sse_effort_to_provider() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-provider-only"),
                kv_str("model", "gpt-5.6-terra"),
                kv_str("model_reasoning_effort", "high"),
                kv_str("input_token_count", "100"),
            ],
        ));

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-provider-only"),
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-5.6-terra"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(
            agent.buckets["azure/gpt-5.6-terra/high"].stats.input_tokens,
            100
        );
        assert!(
            !agent
                .buckets
                .contains_key(&format!("{PROVIDER_OPENAI}/gpt-5.6-terra/high"))
        );
    }

    /// 新しい Claude model 名は固定 allowlist で弾かず、telemetry の値をそのまま
    /// provider/model/effort バケットへ保持する。
    #[test]
    fn claude_fable_model_name_is_preserved_without_allowlist() {
        let agg = Aggregator::new();
        let count = agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "fable"),
                kv_str("effort", "high"),
                kv_int("input_tokens", 42),
                kv_int("output_tokens", 7),
            ],
        ));

        assert_eq!(count, 1);
        let snap = agg.snapshot();
        let bucket = snap
            .agents
            .get(AGENT_CLAUDE)
            .and_then(|agent| {
                agent
                    .buckets
                    .get(&format!("{PROVIDER_ANTHROPIC}/fable/high"))
            })
            .expect("Fable バケット");
        assert_eq!(bucket.stats.request_count, 1);
        assert_eq!(bucket.stats.input_tokens, 42);
        assert_eq!(bucket.stats.output_tokens, 7);
    }

    /// 2026-09-10/11 のローカル実ログ (Claude Code 2.1.267) では、同じ `claude-opus-5` に
    /// effort=high と effort=max のログが混在する一方、metrics は完全名 `claude-opus-5[1m]`
    /// の max だけを送っていた。完全名を学習した時点で effort 違いのバケットもすべて
    /// 完全名側へ移さないと、`/stats` に bare と完全名が並んで同じ model が二重に見える。
    #[test]
    fn claude_bare_merge_moves_every_effort_bucket() {
        let agg = Aggregator::new();
        for (effort, input, output) in [("high", 330, 144_006), ("max", 141_657, 3_724_126)] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CLAUDE,
                "claude_code.api_request",
                vec![
                    kv_str("model", "claude-opus-5"),
                    kv_str("effort", effort),
                    kv_int("input_tokens", input),
                    kv_int("output_tokens", output),
                ],
            ));
        }
        // metrics は完全名かつ max のみだが、bare 名の high バケットも巻き取る必要がある。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric(
                "claude-opus-5[1m]",
                "max",
                "input",
                141_657,
            )],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert!(
            !agent
                .buckets
                .keys()
                .any(|key| key.contains("/claude-opus-5/")),
            "bare 名のバケットが残ると同じ model が二重に見える: {:?}",
            agent.buckets.keys().collect::<Vec<_>>()
        );
        let high = agent
            .buckets
            .get("anthropic/claude-opus-5[1m]/high")
            .expect("high バケットも完全名へ移る");
        assert_eq!(high.stats.input_tokens, 330);
        assert_eq!(high.stats.output_tokens, 144_006);
        let max = agent
            .buckets
            .get("anthropic/claude-opus-5[1m]/max")
            .expect("max バケット");
        // ログを token source に採用済みなので、後着 metrics 分は加算しない。
        assert_eq!(max.stats.input_tokens, 141_657);
        assert_eq!(max.stats.output_tokens, 3_724_126);
        assert_eq!(agent.total.input_tokens, 141_657 + 330);
        assert_eq!(agent.total.output_tokens, 3_724_126 + 144_006);
    }

    /// Codex 0.153.4 / 0.154.0 の実ログでは `codex.tool_decision` / `codex.websocket_request`
    /// など token を持たないログイベントが usage 付きイベントより桁違いに多く届く。
    /// これらを usage として拾うと token source が Logs へ切り替わり、後着の
    /// `codex.turn.token_usage` metrics を丸ごと捨ててしまう。
    #[test]
    fn codex_non_usage_log_events_do_not_affect_usage() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-6-astra"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));
        for event in [
            "codex.tool_decision",
            "codex.tool_result",
            "codex.websocket_request",
            "codex.websocket_connect",
            "codex.api_request",
            "codex.startup_phase",
            "codex.user_prompt",
            "codex.turn_ttft",
            "codex.agent_communication",
            "codex.skill_invocation",
            "codex.sandbox_outcome",
        ] {
            agg.ingest_logs(&make_log_req(
                SERVICE_CODEX_EXEC,
                "",
                vec![
                    kv_str("event.name", event),
                    kv_str("model", "gpt-6-astra"),
                    kv_str("duration_ms", "12"),
                    kv_str("success", "true"),
                ],
            ));
        }
        let snap = agg.snapshot();
        assert!(
            snap.agents
                .get(AGENT_CODEX)
                .is_none_or(|agent| !agent.total.has_usage()),
            "token を持たないログイベントで usage を計上してはいけない"
        );

        // token source が奪われていないので、後着の metrics をそのまま採用できる。
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-6-astra", "input", 4_230_150.0)],
        ));
        let snap = agg.snapshot();
        let bucket = snap
            .agents
            .get(AGENT_CODEX)
            .and_then(|agent| {
                agent
                    .buckets
                    .get(&format!("{PROVIDER_OPENAI}/gpt-6-astra/medium"))
            })
            .expect("metrics 由来のバケット");
        assert_eq!(bucket.stats.input_tokens, 4_230_150);
    }

    /// 1M 有効と無効の Claude Code が同じ receiver へ送ると、metrics に完全名
    /// `claude-opus-5[1m]` と接尾辞なし `claude-opus-5` の両方が現れる。
    /// `claude_usage_source_key` は model を bare 化するため 1 key が 2 バケットに対応する。
    /// 取り消しをログ側の 1 バケットへまとめて押し付けると、引ききれない分が bucket 側で
    /// 0 にクランプされ `total` だけ余分に減って `total == Σbuckets` が壊れる。
    #[test]
    fn claude_metric_usage_is_cancelled_per_bucket() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric(
                "claude-opus-5[1m]",
                "max",
                "input",
                100,
            )],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric("claude-opus-5", "max", "input", 50)],
        ));
        // ログが届いて token source が Logs へ切り替わる。metrics 分は計上した
        // バケットそれぞれから取り消さなければならない。
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-5"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 100),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        let bucket_sum: u64 = agent.buckets.values().map(|b| b.stats.input_tokens).sum();
        assert_eq!(
            agent.total.input_tokens, bucket_sum,
            "total と bucket 合計が乖離してはいけない: total={} buckets={:?}",
            agent.total.input_tokens, agent.buckets
        );
        assert_eq!(agent.total.input_tokens, 100);
    }

    /// metrics が接尾辞なしの model 名を直接送ってきた場合、それは「ログで接尾辞が
    /// 落ちた表記」ではなく実在する別バリアント (1M 無効版)。単価が異なるため
    /// 完全名バケットへ畳み込むと、コスト按分がそのまま誤る。
    #[test]
    fn claude_bare_metric_model_is_not_folded_into_variant() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric("claude-opus-5", "max", "input", 50)],
        ));
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric(
                "claude-opus-5[1m]",
                "max",
                "input",
                100,
            )],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert_eq!(
            agent
                .buckets
                .get("anthropic/claude-opus-5/max")
                .expect("接尾辞なしは別バリアントとして残る")
                .stats
                .input_tokens,
            50
        );
        assert_eq!(
            agent
                .buckets
                .get("anthropic/claude-opus-5[1m]/max")
                .expect("1M バケット")
                .stats
                .input_tokens,
            100
        );
    }

    /// 実ログの `codex.turn.token_usage` には `cache_write_input=0` の data point が混ざる。
    /// 0 の点で token source を Metrics へ固定すると、以降その model の SSE 完了ログを
    /// 恒久的に取り込めなくなる (histogram の `sum` 省略でも同じ形になる)。
    #[test]
    fn codex_zero_value_token_metric_does_not_latch_source() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", PROVIDER_OPENAI),
                kv_str("model", "gpt-6-astra"),
                kv_str("reasoning_effort", "medium"),
            ],
        ));
        let hits = agg.ingest_metrics(&make_metric_req(
            SERVICE_CODEX_EXEC,
            vec![codex_token_metric("gpt-6-astra", "cache_write_input", 0.0)],
        ));
        assert_eq!(hits, 0, "0 の data point は usage として数えない");

        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-6-astra"),
                kv_int("input_token_count", 1000),
                kv_int("output_token_count", 200),
            ],
        ));

        let snap = agg.snapshot();
        let bucket = snap
            .agents
            .get(AGENT_CODEX)
            .and_then(|agent| {
                agent
                    .buckets
                    .get(&format!("{PROVIDER_OPENAI}/gpt-6-astra/medium"))
            })
            .expect("SSE を token source として採用できる");
        assert_eq!(bucket.stats.input_tokens, 1000);
        assert_eq!(bucket.stats.output_tokens, 200);
    }

    /// `handle_responses` span が `codex.conversation_starts` より先に届くと、span から
    /// 合成した session の provider は暫定値 (OpenAI) になる。これを確定扱いにすると
    /// SSE usage が pending に積まれず、後から非既定 provider の session が届いても
    /// 確定バケットへ移せない。span 先着でも provider 未確定なら pending を維持する。
    #[test]
    fn codex_span_before_conversation_starts_moves_pending_to_real_provider() {
        let agg = Aggregator::new();
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("codex.request.reasoning_effort", "high"),
                kv_str("conversation.id", "conv-1"),
                kv_str("model", "gpt-6-astra"),
            ])],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-6-astra"),
                kv_str("conversation.id", "conv-1"),
                kv_int("input_token_count", 1000),
                kv_int("output_token_count", 200),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-6-astra"),
                kv_str("conversation.id", "conv-1"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get("azure/gpt-6-astra/high")
            .expect("確定した provider のバケットへ移る");
        assert_eq!(bucket.stats.input_tokens, 1000);
        assert_eq!(bucket.stats.output_tokens, 200);
        assert!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-6-astra/high"))
                .is_none_or(|b| !b.stats.has_any_value()),
            "暫定 provider のバケットに usage を残してはいけない: {:?}",
            agent.buckets
        );
    }

    /// 回帰テスト: SSE が先、`handle_responses` span が次、`conversation_starts` が最後、
    /// という順序でも pending を確定 provider へ移せること。
    ///
    /// span から合成した session は provider が暫定 (OpenAI) にすぎないため、そこで
    /// pending を消費してしまうと、後から届いた非既定 provider の session で usage を
    /// 移動できず、暫定バケットに取り残される。
    #[test]
    fn codex_span_after_sse_before_conversation_starts_moves_pending_to_real_provider() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-6-astra"),
                kv_str("conversation.id", "conv-1"),
                kv_int("input_token_count", 1000),
                kv_int("output_token_count", 200),
            ],
        ));
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("codex.request.reasoning_effort", "high"),
                kv_str("conversation.id", "conv-1"),
                kv_str("model", "gpt-6-astra"),
            ])],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-6-astra"),
                kv_str("reasoning_effort", "high"),
                kv_str("conversation.id", "conv-1"),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get("azure/gpt-6-astra/high")
            .expect("確定した provider のバケットへ移る");
        assert_eq!(bucket.stats.input_tokens, 1000);
        assert_eq!(bucket.stats.output_tokens, 200);
        assert!(
            agent
                .buckets
                .get(&format!("{PROVIDER_OPENAI}/gpt-6-astra/high"))
                .is_none_or(|b| !b.stats.has_any_value()),
            "暫定 provider のバケットに usage を残してはいけない: {:?}",
            agent.buckets
        );
    }

    /// 回帰テスト: `conversation_starts` が model / effort を持たない場合でも、
    /// `handle_responses` span から回収済みの値を空文字で消さないこと。
    ///
    /// `extract_session_from_attrs` は欠けた属性を空文字で埋めるため、`conversation.id`
    /// だけの `conversation_starts` (resume や属性欠落) が成立する。これで session を
    /// 丸ごと置換すると、span から拾えた effort が失われて usage が `unknown` バケットへ
    /// 落ちる。
    #[test]
    fn codex_conversation_starts_without_attrs_keeps_span_model_and_effort() {
        let agg = Aggregator::new();
        agg.ingest_traces(&make_trace_req(
            SERVICE_CODEX_EXEC,
            vec![handle_responses_span_with_attrs(vec![
                kv_str("codex.request.reasoning_effort", "high"),
                kv_str("conversation.id", "conv-1"),
                kv_str("model", "gpt-6-astra"),
            ])],
        ));
        // provider だけを持つ conversation_starts。model / effort は付いていない。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("provider_name", "azure"),
                kv_str("conversation.id", "conv-1"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("model", "gpt-6-astra"),
                kv_str("conversation.id", "conv-1"),
                kv_int("input_token_count", 100),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CODEX).unwrap();
        let bucket = agent
            .buckets
            .get("azure/gpt-6-astra/high")
            .unwrap_or_else(|| panic!("span の effort を保持する: {:?}", agent.buckets));
        assert_eq!(bucket.stats.input_tokens, 100);
    }

    /// 再開時に provider が省略されても、既に確定している同じ conversation の値を消さない。
    #[test]
    fn codex_partial_conversation_start_preserves_confirmed_provider() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-1"),
                kv_str("provider_name", "azure"),
                kv_str("model", "gpt-6-astra"),
                kv_str("reasoning_effort", "high"),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![kv_str("conversation.id", "conv-1")],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-1"),
                kv_str("provider_name", ""),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-1"),
                kv_int("input_token_count", 100),
            ],
        ));

        let snapshot = agg.snapshot();
        let agent = snapshot.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 100);
        assert_eq!(agent.buckets.len(), 1);
        assert_eq!(
            agent.buckets["azure/gpt-6-astra/high"].stats.input_tokens,
            100
        );
    }

    /// effort が未確定でも、先に確定した provider へ pending 使用量を移す。
    #[test]
    fn codex_late_provider_without_effort_moves_pending_and_keeps_effort_recoverable() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-1"),
                kv_str("model", "gpt-6-astra"),
                kv_int("input_token_count", 100),
            ],
        ));
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "codex.conversation_starts",
            vec![
                kv_str("conversation.id", "conv-1"),
                kv_str("provider_name", "azure"),
            ],
        ));
        let snapshot = agg.snapshot();
        let agent = snapshot.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 100);
        assert_eq!(agent.buckets.len(), 1);
        assert_eq!(
            agent.buckets["azure/gpt-6-astra/unknown"]
                .stats
                .input_tokens,
            100
        );

        // provider 確定後に届いた、effort 未確定の SSE も後から補完できる。
        agg.ingest_logs(&make_log_req(
            SERVICE_CODEX_EXEC,
            "",
            vec![
                kv_str("event.name", "codex.sse_event"),
                kv_str("event.kind", "response.completed"),
                kv_str("conversation.id", "conv-1"),
                kv_str("model", "gpt-6-astra"),
                kv_int("input_token_count", 50),
            ],
        ));

        // provider を先に補完した後も、遅着 span から effort を回収できる。
        let mut span = handle_responses_span("high");
        span.attributes.push(kv_str("conversation.id", "conv-1"));
        agg.ingest_traces(&make_trace_req(SERVICE_CODEX_EXEC, vec![span]));
        let snapshot = agg.snapshot();
        let agent = snapshot.agents.get(AGENT_CODEX).unwrap();
        assert_eq!(agent.total.input_tokens, 150);
        assert_eq!(agent.buckets.len(), 1);
        assert_eq!(
            agent.buckets["azure/gpt-6-astra/high"].stats.input_tokens,
            150
        );
    }

    /// 回帰テスト: Claude Code 2.1.278 以降は `claude_code.llm_request` span が
    /// token usage と model / effort を持つ。これは `claude_code.api_request` ログと
    /// 1:1 で対応する同じ request の別表現なので、trace 側からも集計すると累計が倍になる。
    /// `ingest_traces` が Codex service だけを対象にする契約を固定する。
    #[test]
    fn claude_llm_request_span_is_not_counted_as_usage() {
        let agg = Aggregator::new();
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-5[1m]"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 100),
                kv_int("output_tokens", 200),
                kv_int("cache_read_tokens", 300),
                kv_int("cache_creation_tokens", 400),
            ],
        ));
        let before = agg.snapshot();

        // 同じ request を表す span。属性名はログ側と同じで、実ログでも同一値が載る。
        let llm_request_span = opentelemetry_proto::tonic::trace::v1::Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            trace_state: String::new(),
            parent_span_id: vec![],
            flags: 0,
            name: "claude_code.llm_request".into(),
            kind: 1,
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            attributes: vec![
                kv_str("span.type", "llm_request"),
                kv_str("model", "claude-opus-5[1m]"),
                kv_str("effort", "max"),
                kv_int("input_tokens", 100),
                kv_int("output_tokens", 200),
                kv_int("cache_read_tokens", 300),
                kv_int("cache_creation_tokens", 400),
            ],
            dropped_attributes_count: 0,
            events: vec![],
            dropped_events_count: 0,
            links: vec![],
            dropped_links_count: 0,
            status: None,
        };
        assert_eq!(
            agg.ingest_traces(&make_trace_req(SERVICE_CLAUDE, vec![llm_request_span])),
            0,
            "Claude の span はセッション情報を持たないので 0 を返す"
        );

        let after = agg.snapshot();
        let before_total = &before.agents.get(AGENT_CLAUDE).unwrap().total;
        let after_total = &after.agents.get(AGENT_CLAUDE).unwrap().total;
        assert_eq!(before_total.input_tokens, after_total.input_tokens);
        assert_eq!(before_total.output_tokens, after_total.output_tokens);
        assert_eq!(
            before_total.cache_read_tokens,
            after_total.cache_read_tokens
        );
        assert_eq!(
            before_total.cache_creation_tokens,
            after_total.cache_creation_tokens
        );
        assert_eq!(after_total.input_tokens, 100);
    }

    /// 回帰テスト: metrics 分を取り消して全項目が 0 になったバケットは残さない。
    /// 値を持たない provider/model/effort が `/stats` と summary に並ぶのを避ける。
    #[test]
    fn claude_metric_cancellation_removes_emptied_bucket() {
        let agg = Aggregator::new();
        agg.ingest_metrics(&make_metric_req(
            SERVICE_CLAUDE,
            vec![claude_token_metric("claude-opus-5", "", "input", 500)],
        ));
        assert!(
            agg.snapshot()
                .agents
                .get(AGENT_CLAUDE)
                .is_some_and(|a| a.buckets.contains_key("anthropic/claude-opus-5/unknown")),
            "metrics 由来のバケットができている"
        );

        // 同じ model/effort のログが届いたら metrics 分を取り消してログ側を採用する。
        agg.ingest_logs(&make_log_req(
            SERVICE_CLAUDE,
            "claude_code.api_request",
            vec![
                kv_str("model", "claude-opus-5"),
                kv_int("input_tokens", 700),
            ],
        ));

        let snap = agg.snapshot();
        let agent = snap.agents.get(AGENT_CLAUDE).unwrap();
        assert_eq!(agent.total.input_tokens, 700);
        assert_eq!(
            agent.buckets.len(),
            1,
            "空になったバケットを残さない: {:?}",
            agent.buckets
        );
    }
}
