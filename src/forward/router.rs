//! service.name → route の振り分けと、ResourceLogs 等の分割ロジック。
//!
//! Sink はここの `notify` を呼ぶだけでよい。Router 内部で route ごとの channel に
//! `try_send` し、overflow は drop counter に加算する (drop-newest)。

use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{ResourceMetrics, metric::Data};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpValue;
use opentelemetry_proto::tonic::resource::v1::Resource;
use tokio::sync::mpsc;

use crate::cli::ProxyRoute;
use crate::config::ProxySignal;
use crate::sink::TelemetryRecord;

use super::{ExportRequest, RouteMetricsHandle};

/// route ごとに 1 個作られる送信レーン。
pub(super) struct RouteLane {
    pub name: String,
    pub route: ProxyRoute,
    pub sender: mpsc::Sender<ExportRequest>,
    pub metrics: RouteMetricsHandle,
}

/// Sink からの notify を受けて service.name で振り分ける公開 API。
#[derive(Clone)]
pub struct ProxyRouter {
    inner: Arc<RouterInner>,
}

struct RouterInner {
    /// route index → RouteLane。
    lanes: Vec<Arc<RouteLane>>,
    /// service.name（受信値をそのまま使用）→ route index。大文字・小文字を区別する。
    /// (OTLP service.name は case-sensitive)。
    matcher: HashMap<String, usize>,
}

impl ProxyRouter {
    pub(super) fn new(lanes: Vec<Arc<RouteLane>>) -> Self {
        let mut matcher = HashMap::new();
        for (i, lane) in lanes.iter().enumerate() {
            for sn in &lane.route.service_names {
                matcher.insert(sn.clone(), i);
            }
        }
        Self {
            inner: Arc::new(RouterInner { lanes, matcher }),
        }
    }

    /// route ごとの累計 metrics snapshot を返す。`/stats` から呼ぶ。
    pub fn snapshot(&self) -> Vec<(String, super::RouteMetricsSnapshot)> {
        self.inner
            .lanes
            .iter()
            .map(|lane| {
                // 手動の Atomic カウンタは、送信成功後の加算より先に worker が受信して
                // 減算すると underflow する。channel 自身の空き容量から、snapshot 時点で
                // 実際に queue に残っている件数を算出する。
                let depth = lane
                    .sender
                    .max_capacity()
                    .saturating_sub(lane.sender.capacity());
                let depth = u64::try_from(depth).unwrap_or(u64::MAX);
                (lane.name.clone(), lane.metrics.snapshot(depth))
            })
            .collect()
    }

    /// JSONL に保存済みの record を各 route に振り分けて `try_send` する。
    ///
    /// - service.name にマッチしない resource は skip
    /// - matched resource が 0 の route は send しない
    /// - channel overflow (bounded queue full) / closed は drop + counter 加算
    pub fn notify(&self, record: &TelemetryRecord) {
        for lane in &self.inner.lanes {
            if !lane.route.accepts_signal(record.signal()) {
                continue;
            }
            let filtered = match record {
                TelemetryRecord::Logs(req) => filter_logs(req, &self.inner.matcher, lane),
                TelemetryRecord::Traces(req) => filter_traces(req, &self.inner.matcher, lane),
                TelemetryRecord::Metrics(req) => filter_metrics(req, &self.inner.matcher, lane),
            };
            let Some(request) = filtered else {
                continue;
            };
            match lane.sender.try_send(request) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    let dropped = lane.metrics.dropped_total.fetch_add(1, Ordering::Relaxed) + 1;
                    // 大量ログの洪水を避けるため 2^n ごとに warn。
                    if dropped.is_power_of_two() {
                        tracing::warn!(
                            route = %lane.name,
                            dropped_total = dropped,
                            "proxy queue full: dropping OTLP batch"
                        );
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    let dropped = lane.metrics.dropped_total.fetch_add(1, Ordering::Relaxed) + 1;
                    // shutdown 済みの route への payload も、実際に転送されないため drop として数える。
                    // `Full` (一時的な背圧) と違い `Closed` は恒久的な転送停止なので warn で出す。
                    // notify は receiver を止める前に来なくなる設計なので、稼働中に Closed が
                    // 出るのは worker が死んだときだけである。
                    if dropped.is_power_of_two() {
                        tracing::warn!(
                            route = %lane.name,
                            dropped_total = dropped,
                            "proxy queue closed; dropping OTLP batch (worker gone?)"
                        );
                    }
                }
            }
        }
    }
}

impl TelemetryRecord {
    /// signal 種別を返す。router の filter 分岐に使う。
    pub fn signal(&self) -> ProxySignal {
        match self {
            TelemetryRecord::Logs(_) => ProxySignal::Logs,
            TelemetryRecord::Traces(_) => ProxySignal::Traces,
            TelemetryRecord::Metrics(_) => ProxySignal::Metrics,
        }
    }
}

fn filter_logs(
    req: &ExportLogsServiceRequest,
    matcher: &HashMap<String, usize>,
    lane: &RouteLane,
) -> Option<ExportRequest> {
    let target_idx = *matcher
        .get(lane.route.service_names.first()?)
        .unwrap_or(&usize::MAX);
    let resource_logs: Vec<_> = req
        .resource_logs
        .iter()
        .filter(|rl| service_name_matches_lane(rl.resource.as_ref(), matcher, target_idx, lane))
        .cloned()
        .collect();
    if resource_logs.is_empty() {
        return None;
    }
    Some(ExportRequest::Logs(Box::new(ExportLogsServiceRequest {
        resource_logs,
    })))
}

fn filter_traces(
    req: &ExportTraceServiceRequest,
    matcher: &HashMap<String, usize>,
    lane: &RouteLane,
) -> Option<ExportRequest> {
    let target_idx = *matcher
        .get(lane.route.service_names.first()?)
        .unwrap_or(&usize::MAX);
    let resource_spans: Vec<_> = req
        .resource_spans
        .iter()
        .filter(|rs| service_name_matches_lane(rs.resource.as_ref(), matcher, target_idx, lane))
        .cloned()
        .collect();
    if resource_spans.is_empty() {
        return None;
    }
    Some(ExportRequest::Traces(Box::new(ExportTraceServiceRequest {
        resource_spans,
    })))
}

fn filter_metrics(
    req: &ExportMetricsServiceRequest,
    matcher: &HashMap<String, usize>,
    lane: &RouteLane,
) -> Option<ExportRequest> {
    let target_idx = *matcher
        .get(lane.route.service_names.first()?)
        .unwrap_or(&usize::MAX);
    let mut resource_metrics: Vec<_> = req
        .resource_metrics
        .iter()
        .filter(|rm| service_name_matches_lane(rm.resource.as_ref(), matcher, target_idx, lane))
        .cloned()
        .collect();
    if resource_metrics.is_empty() {
        return None;
    }
    // 元の resource を条件で選んでから、転送するコピーだけを書き換える。
    for resource in &mut resource_metrics {
        override_metric_attributes(
            resource,
            &lane.route.metric_attribute_overrides,
            &lane.route.metric_attribute_removals,
        );
    }
    Some(ExportRequest::Metrics(Box::new(
        ExportMetricsServiceRequest { resource_metrics },
    )))
}

/// 転送先が一意に決まり、その転送先の追加条件をすべて満たす resource だけを通す。
fn service_name_matches_lane(
    resource: Option<&Resource>,
    matcher: &HashMap<String, usize>,
    target_idx: usize,
    lane: &RouteLane,
) -> bool {
    let Some(service) = unique_string_attribute(resource, "service.name") else {
        return false;
    };
    matcher.get(service) == Some(&target_idx)
        && resource_attributes_match(resource, &lane.route.resource_attributes)
}

fn resource_attributes_match(
    resource: Option<&Resource>,
    required: &BTreeMap<String, String>,
) -> bool {
    required
        .iter()
        .all(|(key, expected)| unique_string_attribute(resource, key) == Some(expected.as_str()))
}

/// 同じキーが複数あると上流と解釈が分かれるため、値の型を調べる前に重複を除外する。
fn unique_string_attribute<'a>(resource: Option<&'a Resource>, key: &str) -> Option<&'a str> {
    let mut matches = resource?.attributes.iter().filter(|kv| kv.key == key);
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    match first.value.as_ref()?.value.as_ref()? {
        OtlpValue::StringValue(value) => Some(value),
        _ => None,
    }
}

fn upsert_attributes(
    attributes: &mut Vec<KeyValue>,
    overrides: &BTreeMap<String, String>,
    removals: &[String],
) {
    attributes.retain(|kv| !overrides.contains_key(&kv.key) && !removals.contains(&kv.key));
    attributes.extend(overrides.iter().map(|(key, value)| KeyValue {
        key: key.clone(),
        value: Some(AnyValue {
            value: Some(OtlpValue::StringValue(value.clone())),
        }),
        ..KeyValue::default()
    }));
}

fn override_metric_attributes(
    resource: &mut ResourceMetrics,
    overrides: &BTreeMap<String, String>,
    removals: &[String],
) {
    if overrides.is_empty() && removals.is_empty() {
        return;
    }
    for scope in &mut resource.scope_metrics {
        for metric in &mut scope.metrics {
            match metric.data.as_mut() {
                Some(Data::Gauge(data)) => {
                    for point in &mut data.data_points {
                        upsert_attributes(&mut point.attributes, overrides, removals);
                    }
                }
                Some(Data::Sum(data)) => {
                    for point in &mut data.data_points {
                        upsert_attributes(&mut point.attributes, overrides, removals);
                    }
                }
                Some(Data::Histogram(data)) => {
                    for point in &mut data.data_points {
                        upsert_attributes(&mut point.attributes, overrides, removals);
                    }
                }
                Some(Data::ExponentialHistogram(data)) => {
                    for point in &mut data.data_points {
                        upsert_attributes(&mut point.attributes, overrides, removals);
                    }
                }
                Some(Data::Summary(data)) => {
                    for point in &mut data.data_points {
                        upsert_attributes(&mut point.attributes, overrides, removals);
                    }
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ProxyRoute;
    use crate::config::ProxyTransport;
    use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpValue;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use std::sync::Arc;

    #[test]
    fn resource_filter_requires_one_exact_string_per_key() {
        let required = BTreeMap::from([("profile".into(), "work".into())]);
        assert!(!resource_attributes_match(None, &required));
        let mut r = resource_for("claude-code");
        assert!(!resource_attributes_match(Some(&r), &required));
        r.attributes.push(kv_str("profile", "home"));
        assert!(!resource_attributes_match(Some(&r), &required));
        r.attributes.pop();
        r.attributes.push(kv_str("profile", "work"));
        assert!(resource_attributes_match(Some(&r), &required));
        r.attributes.push(kv_str("profile", "work"));
        assert!(!resource_attributes_match(Some(&r), &required));
    }

    #[test]
    fn resource_filter_rejects_non_string_values_and_requires_every_condition() {
        let required = BTreeMap::from([
            ("profile".into(), "work".into()),
            ("region".into(), "west".into()),
        ]);
        let mut resource = resource_for("claude-code");
        resource.attributes.push(kv_str("region", "west"));
        for value in [
            None,
            Some(AnyValue { value: None }),
            Some(AnyValue {
                value: Some(OtlpValue::BoolValue(true)),
            }),
            Some(AnyValue {
                value: Some(OtlpValue::IntValue(1)),
            }),
        ] {
            resource.attributes.push(KeyValue {
                key: "profile".into(),
                value,
                ..Default::default()
            });
            assert!(!resource_attributes_match(Some(&resource), &required));
            resource.attributes.pop();
        }
        resource.attributes.push(kv_str("profile", "work"));
        assert!(resource_attributes_match(Some(&resource), &required));
        resource.attributes.remove(1);
        assert!(!resource_attributes_match(Some(&resource), &required));
        assert!(resource_attributes_match(None, &BTreeMap::new()));
    }

    #[test]
    fn resource_conditions_filter_logs_and_traces_without_rewriting_them() {
        use opentelemetry_proto::tonic::trace::v1::ResourceSpans;

        let (lane, mut rx) = make_lane("work", vec!["claude-code"]);
        let mut lane = Arc::try_unwrap(lane).ok().unwrap();
        lane.route.resource_attributes = BTreeMap::from([("profile".into(), "work".into())]);
        lane.route.metric_attribute_overrides =
            BTreeMap::from([("user.email".into(), "you@example.com".into())]);
        lane.route.metric_attribute_removals = vec!["profile".into()];
        let router = ProxyRouter::new(vec![Arc::new(lane)]);
        let mut marked = resource_for("claude-code");
        marked.attributes.push(kv_str("profile", "work"));
        marked
            .attributes
            .push(kv_str("user.email", "original@example.com"));
        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![
                resource_logs_for("claude-code"),
                ResourceLogs {
                    resource: Some(marked.clone()),
                    ..Default::default()
                },
            ],
        })));
        let ExportRequest::Logs(logs) = rx.try_recv().unwrap() else {
            panic!("logs expected")
        };
        assert_eq!(logs.resource_logs.len(), 1);
        assert_eq!(logs.resource_logs[0].resource.as_ref(), Some(&marked));
        router.notify(&TelemetryRecord::Traces(Box::new(
            ExportTraceServiceRequest {
                resource_spans: vec![
                    ResourceSpans {
                        resource: Some(resource_for("claude-code")),
                        ..Default::default()
                    },
                    ResourceSpans {
                        resource: Some(marked.clone()),
                        ..Default::default()
                    },
                ],
            },
        )));
        let ExportRequest::Traces(traces) = rx.try_recv().unwrap() else {
            panic!("traces expected")
        };
        assert_eq!(traces.resource_spans.len(), 1);
        assert_eq!(traces.resource_spans[0].resource.as_ref(), Some(&marked));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn metric_forwarding_filters_mixed_profiles_and_preserves_original() {
        use opentelemetry_proto::tonic::metrics::v1::{Metric, NumberDataPoint, ScopeMetrics, Sum};
        let (lane, mut rx) = make_lane("work", vec!["claude-code"]);
        let mut lane = Arc::try_unwrap(lane).ok().unwrap();
        lane.route.resource_attributes = BTreeMap::from([("profile".into(), "work".into())]);
        lane.route.metric_attribute_overrides =
            BTreeMap::from([("user.email".into(), "you@example.com".into())]);
        lane.route.metric_attribute_removals = vec!["user.account_uuid".into()];
        let mut marked = ResourceMetrics {
            resource: Some(resource_for("claude-code")),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "tokens".into(),
                    data: Some(Data::Sum(Sum {
                        data_points: vec![NumberDataPoint {
                            attributes: vec![
                                kv_str("user.email", "bot@example.com"),
                                kv_str("user.email", "duplicate@example.com"),
                                kv_str("user.account_uuid", "account"),
                                kv_str("session.id", "session-1"),
                            ],
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let unmarked = marked.clone();
        marked
            .resource
            .as_mut()
            .unwrap()
            .attributes
            .push(kv_str("profile", "work"));
        let req = ExportMetricsServiceRequest {
            resource_metrics: vec![unmarked, marked],
        };
        let before = req.clone();
        let router = ProxyRouter::new(vec![Arc::new(lane)]);
        router.notify(&TelemetryRecord::Metrics(Box::new(req.clone())));
        let ExportRequest::Metrics(out) = rx.try_recv().unwrap() else {
            panic!("metrics expected")
        };
        assert_eq!(out.resource_metrics.len(), 1);
        let Some(Data::Sum(sum)) = &out.resource_metrics[0].scope_metrics[0].metrics[0].data else {
            panic!("sum expected")
        };
        assert_eq!(
            sum.data_points[0].attributes,
            vec![
                kv_str("session.id", "session-1"),
                kv_str("user.email", "you@example.com")
            ]
        );
        assert_eq!(req, before);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rewriting_supports_all_metric_kinds_and_inserts_missing_keys() {
        use opentelemetry_proto::tonic::metrics::v1::{
            ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
            HistogramDataPoint, Metric, NumberDataPoint, ScopeMetrics, Sum, Summary,
            SummaryDataPoint,
        };
        let variants = vec![
            Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint::default()],
            }),
            Data::Sum(Sum {
                data_points: vec![NumberDataPoint::default()],
                ..Default::default()
            }),
            Data::Histogram(Histogram {
                data_points: vec![HistogramDataPoint::default()],
                ..Default::default()
            }),
            Data::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![ExponentialHistogramDataPoint::default()],
                ..Default::default()
            }),
            Data::Summary(Summary {
                data_points: vec![SummaryDataPoint::default()],
            }),
        ];
        for data in variants {
            let mut resource = ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        data: Some(data),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            override_metric_attributes(
                &mut resource,
                &BTreeMap::from([("user.email".into(), "you@example.com".into())]),
                &[],
            );
            let attrs = match resource.scope_metrics[0].metrics[0].data.as_ref().unwrap() {
                Data::Gauge(v) => &v.data_points[0].attributes,
                Data::Sum(v) => &v.data_points[0].attributes,
                Data::Histogram(v) => &v.data_points[0].attributes,
                Data::ExponentialHistogram(v) => &v.data_points[0].attributes,
                Data::Summary(v) => &v.data_points[0].attributes,
            };
            assert_eq!(attrs, &vec![kv_str("user.email", "you@example.com")]);
        }
    }

    fn kv_str(k: &str, v: &str) -> KeyValue {
        KeyValue {
            key: k.to_string(),
            value: Some(AnyValue {
                value: Some(OtlpValue::StringValue(v.to_string())),
            }),
            key_strindex: 0,
        }
    }

    fn resource_for(service: &str) -> Resource {
        Resource {
            attributes: vec![kv_str("service.name", service)],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        }
    }

    fn resource_logs_for(service: &str) -> ResourceLogs {
        ResourceLogs {
            resource: Some(resource_for(service)),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope::default()),
                log_records: vec![LogRecord::default()],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }
    }

    fn make_lane(
        name: &str,
        service_names: Vec<&str>,
    ) -> (Arc<RouteLane>, mpsc::Receiver<ExportRequest>) {
        let (tx, rx) = mpsc::channel(4);
        (
            Arc::new(RouteLane {
                name: name.to_string(),
                route: ProxyRoute {
                    resource_attributes: Default::default(),
                    metric_attribute_overrides: Default::default(),
                    metric_attribute_removals: Default::default(),
                    name: name.to_string(),
                    service_names: service_names.into_iter().map(|s| s.to_string()).collect(),
                    signals: ProxySignal::ALL.to_vec(),
                    transport: ProxyTransport::Grpc,
                    endpoint: "https://example.invalid".to_string(),
                    headers: Vec::new(),
                },
                sender: tx,
                metrics: Arc::new(super::super::RouteMetrics::default()),
            }),
            rx,
        )
    }

    #[test]
    fn splits_resources_by_service_name() {
        let (anthropic, _a_rx) = make_lane("anthropic", vec!["claude-code"]);
        let (openai, _o_rx) = make_lane("openai", vec!["codex_cli_rs", "codex-app-server"]);
        let router = ProxyRouter::new(vec![anthropic.clone(), openai.clone()]);

        let req = ExportLogsServiceRequest {
            resource_logs: vec![
                resource_logs_for("claude-code"),
                resource_logs_for("codex_cli_rs"),
                resource_logs_for("unknown-service"),
            ],
        };
        router.notify(&TelemetryRecord::Logs(Box::new(req)));

        let snapshot = router.snapshot().into_iter().collect::<HashMap<_, _>>();
        assert_eq!(snapshot["anthropic"].queue_depth, 1);
        assert_eq!(snapshot["openai"].queue_depth, 1);
        // unknown-service は振り分け対象外なので dropped は上がらない。
        assert_eq!(anthropic.metrics.dropped_total.load(Ordering::Relaxed), 0);
        assert_eq!(openai.metrics.dropped_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn skips_resource_without_service_name() {
        let (openai, _rx) = make_lane("openai", vec!["codex_cli_rs"]);
        let router = ProxyRouter::new(vec![openai.clone()]);
        let mut resource_logs = resource_logs_for("codex_cli_rs");
        resource_logs.resource = None;

        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![resource_logs],
        })));

        assert_eq!(router.snapshot()[0].1.queue_depth, 0);
        assert_eq!(openai.metrics.dropped_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn respects_signal_types() {
        let (mut anthropic, _rx) = make_lane("anthropic", vec!["claude-code"]);
        // logs だけを転送する route にする。
        Arc::get_mut(&mut anthropic).unwrap().route.signals = vec![ProxySignal::Logs];
        let router = ProxyRouter::new(vec![anthropic.clone()]);

        let req = ExportMetricsServiceRequest {
            resource_metrics: vec![opentelemetry_proto::tonic::metrics::v1::ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![kv_str("service.name", "claude-code")],
                    dropped_attributes_count: 0,
                    entity_refs: vec![],
                }),
                scope_metrics: vec![],
                schema_url: String::new(),
            }],
        };
        router.notify(&TelemetryRecord::Metrics(Box::new(req)));

        assert_eq!(router.snapshot()[0].1.queue_depth, 0);
    }

    #[test]
    fn routes_traces_and_metrics_by_service_name() {
        let (openai, mut rx) = make_lane("openai", vec!["codex_cli_rs"]);
        let router = ProxyRouter::new(vec![openai]);

        router.notify(&TelemetryRecord::Traces(Box::new(
            ExportTraceServiceRequest {
                resource_spans: vec![
                    opentelemetry_proto::tonic::trace::v1::ResourceSpans {
                        resource: Some(resource_for("codex_cli_rs")),
                        ..Default::default()
                    },
                    opentelemetry_proto::tonic::trace::v1::ResourceSpans {
                        resource: Some(resource_for("unknown-service")),
                        ..Default::default()
                    },
                ],
            },
        )));
        match rx.try_recv().expect("trace が route に配送される") {
            ExportRequest::Traces(request) => {
                assert_eq!(request.resource_spans.len(), 1);
                assert_eq!(
                    request.resource_spans[0].resource,
                    Some(resource_for("codex_cli_rs"))
                );
            }
            _ => panic!("trace 以外の signal が配送された"),
        }

        router.notify(&TelemetryRecord::Metrics(Box::new(
            ExportMetricsServiceRequest {
                resource_metrics: vec![
                    opentelemetry_proto::tonic::metrics::v1::ResourceMetrics {
                        resource: Some(resource_for("codex_cli_rs")),
                        ..Default::default()
                    },
                    opentelemetry_proto::tonic::metrics::v1::ResourceMetrics {
                        resource: Some(resource_for("unknown-service")),
                        ..Default::default()
                    },
                ],
            },
        )));
        match rx.try_recv().expect("metrics が route に配送される") {
            ExportRequest::Metrics(request) => {
                assert_eq!(request.resource_metrics.len(), 1);
                assert_eq!(
                    request.resource_metrics[0].resource,
                    Some(resource_for("codex_cli_rs"))
                );
            }
            _ => panic!("metrics 以外の signal が配送された"),
        }
    }

    #[test]
    fn drops_when_channel_is_full() {
        let (tx, _rx) = mpsc::channel::<ExportRequest>(1);
        // 意図的に _rx を保持 (drop で channel が closed にならないよう)。
        let lane = Arc::new(RouteLane {
            name: "anthropic".to_string(),
            route: ProxyRoute {
                resource_attributes: Default::default(),
                metric_attribute_overrides: Default::default(),
                metric_attribute_removals: Default::default(),
                name: "anthropic".to_string(),
                service_names: vec!["claude-code".to_string()],
                signals: ProxySignal::ALL.to_vec(),
                transport: ProxyTransport::Grpc,
                endpoint: "https://example.invalid".to_string(),
                headers: Vec::new(),
            },
            sender: tx,
            metrics: Arc::new(super::super::RouteMetrics::default()),
        });
        let router = ProxyRouter::new(vec![lane.clone()]);

        let make_req = || {
            TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
                resource_logs: vec![resource_logs_for("claude-code")],
            }))
        };

        router.notify(&make_req()); // queue=1
        router.notify(&make_req()); // dropped=1
        router.notify(&make_req()); // dropped=2

        assert_eq!(router.snapshot()[0].1.queue_depth, 1);
        assert_eq!(lane.metrics.dropped_total.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn queue_depth_uses_channel_state_after_receive() {
        let (lane, mut rx) = make_lane("anthropic", vec!["claude-code"]);
        let router = ProxyRouter::new(vec![lane]);
        let request = TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![resource_logs_for("claude-code")],
        }));

        router.notify(&request);
        assert_eq!(router.snapshot()[0].1.queue_depth, 1);

        rx.try_recv().expect("queue から request を受信できること");
        assert_eq!(router.snapshot()[0].1.queue_depth, 0);
    }

    /// 目印の属性 `marker` を付けた ResourceLogs。
    fn marked_resource_logs(service: &str, marker: &str) -> ResourceLogs {
        let mut resource_logs = resource_logs_for(service);
        resource_logs
            .resource
            .as_mut()
            .unwrap()
            .attributes
            .push(kv_str("marker", marker));
        resource_logs
    }

    fn markers(request: ExportRequest) -> Vec<String> {
        let ExportRequest::Logs(request) = request else {
            panic!("logs 以外の signal が配送された");
        };
        request
            .resource_logs
            .iter()
            .map(|rl| {
                let attrs = &rl.resource.as_ref().unwrap().attributes;
                match attrs.iter().find(|kv| kv.key == "marker") {
                    Some(KeyValue {
                        value:
                            Some(AnyValue {
                                value: Some(OtlpValue::StringValue(marker)),
                            }),
                        ..
                    }) => marker.clone(),
                    _ => panic!("marker が無い"),
                }
            })
            .collect()
    }

    /// 1 つの batch に複数 route の resource が混ざっていても、各 route にはその route の
    /// resource だけを、受信した順のまま 1 batch で渡す。route の 2 番目以降の
    /// service.name (`Codex Desktop` など) も、最初の名前と同じ route に載せる。
    #[test]
    fn each_lane_receives_only_its_resources_in_the_received_order() {
        let (anthropic, mut anthropic_rx) = make_lane("anthropic", vec!["claude-code"]);
        let (openai, mut openai_rx) = make_lane(
            "openai",
            vec!["codex_cli_rs", "codex_exec", "Codex Desktop"],
        );
        let router = ProxyRouter::new(vec![anthropic, openai]);

        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![
                marked_resource_logs("claude-code", "c1"),
                marked_resource_logs("Codex Desktop", "o1"),
                marked_resource_logs("unknown-service", "u1"),
                marked_resource_logs("claude-code", "c2"),
                marked_resource_logs("codex_exec", "o2"),
                marked_resource_logs("codex_cli_rs", "o3"),
            ],
        })));

        assert_eq!(markers(anthropic_rx.try_recv().unwrap()), ["c1", "c2"]);
        assert_eq!(markers(openai_rx.try_recv().unwrap()), ["o1", "o2", "o3"]);
        assert!(
            anthropic_rx.try_recv().is_err(),
            "route ごとに 1 batch だけ"
        );
        assert!(openai_rx.try_recv().is_err(), "route ごとに 1 batch だけ");
    }

    /// service.name は完全一致で照合する (OTLP の service.name は大文字小文字を区別する)。
    /// 文字列でない service.name は名前が無いのと同じ扱いで、どの route にも載せない。
    /// どちらも転送の対象外なので drop にも数えない。
    #[test]
    fn service_names_match_exactly_and_only_as_strings() {
        let (anthropic, mut rx) = make_lane("anthropic", vec!["claude-code"]);
        let router = ProxyRouter::new(vec![anthropic.clone()]);
        let mut non_string = resource_logs_for("claude-code");
        non_string.resource.as_mut().unwrap().attributes = vec![KeyValue {
            key: "service.name".to_string(),
            value: Some(AnyValue {
                value: Some(OtlpValue::IntValue(1)),
            }),
            key_strindex: 0,
        }];
        let mut without_value = resource_logs_for("claude-code");
        without_value.resource.as_mut().unwrap().attributes[0].value = None;

        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![
                resource_logs_for("Claude-Code"),
                resource_logs_for("claude-code "),
                resource_logs_for(" claude-code"),
                resource_logs_for(""),
                non_string,
                without_value,
            ],
        })));

        assert!(
            rx.try_recv().is_err(),
            "一致しない resource だけなら送らない"
        );
        assert_eq!(anthropic.metrics.dropped_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn duplicate_service_names_are_not_forwarded_to_either_route() {
        let (anthropic, mut claude_rx) = make_lane("anthropic", vec!["claude-code"]);
        let (openai, mut codex_rx) = make_lane("openai", vec!["codex_exec"]);
        let router = ProxyRouter::new(vec![anthropic, openai]);
        let mut logs = vec![marked_resource_logs("claude-code", "valid")];
        for (first, second) in [
            ("claude-code", kv_str("service.name", "codex_exec")),
            ("codex_exec", kv_str("service.name", "claude-code")),
            ("claude-code", kv_str("service.name", "claude-code")),
            (
                "codex_exec",
                KeyValue {
                    key: "service.name".into(),
                    value: None,
                    ..Default::default()
                },
            ),
        ] {
            let mut item = marked_resource_logs(first, "duplicate");
            item.resource.as_mut().unwrap().attributes.push(second);
            logs.push(item);
        }
        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: logs,
        })));

        // 同じバッチに混在する正常な resource だけを転送する。
        assert_eq!(markers(claude_rx.try_recv().unwrap()), ["valid"]);
        assert!(codex_rx.try_recv().is_err());
    }

    /// resource を 1 つも持たない batch と、route が受け付けない signal は、channel に
    /// 何も積まない (空の export を上流へ送らない)。
    #[test]
    fn empty_batches_are_not_forwarded() {
        let (anthropic, mut rx) = make_lane("anthropic", vec!["claude-code"]);
        let router = ProxyRouter::new(vec![anthropic.clone()]);
        router.notify(&TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![],
        })));
        router.notify(&TelemetryRecord::Traces(Box::new(
            ExportTraceServiceRequest {
                resource_spans: vec![],
            },
        )));
        router.notify(&TelemetryRecord::Metrics(Box::new(
            ExportMetricsServiceRequest {
                resource_metrics: vec![],
            },
        )));
        assert!(rx.try_recv().is_err());
        assert_eq!(router.snapshot()[0].1.queue_depth, 0);
        assert_eq!(anthropic.metrics.dropped_total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn drops_when_channel_is_closed() {
        let (lane, rx) = make_lane("anthropic", vec!["claude-code"]);
        let router = ProxyRouter::new(vec![lane]);
        drop(rx);

        let request = TelemetryRecord::Logs(Box::new(ExportLogsServiceRequest {
            resource_logs: vec![resource_logs_for("claude-code")],
        }));
        router.notify(&request);

        let snapshot = router.snapshot();
        assert_eq!(snapshot[0].1.queue_depth, 0);
        assert_eq!(snapshot[0].1.dropped, 1);
    }
}
