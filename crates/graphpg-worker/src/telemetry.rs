//! Logs, metrics and traces (`telemetry:` in the configuration).
//!
//! With an OTLP endpoint, all three are exported over OTLP/HTTP to `<endpoint>/v1/<signal>`,
//! tagged with the `service.name` and `service.version` resource (plus `OTEL_RESOURCE_ATTRIBUTES`).
//!
//! Every run of a job is a trace of its own, with a span for each step. A run can wait for days, so
//! it does not continue the trace of the request that added it but links to it; its later tries do
//! continue its first. What a run calls (`http` and `graphql` steps, `http` targets) and the jobs it
//! adds get its `traceparent`.

use crate::config::{LogFormat, TelemetryConfig};
use crate::db::quote_ident;
use sqlx::{AssertSqlSafe, PgPool};
use std::future::Future;
use tracing::Span;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

pub type BoxLayer = Box<dyn Layer<Registry> + Send + Sync + 'static>;

/// Keeps the exporters running; flushes what they hold when dropped.
#[derive(Default)]
pub struct TelemetryGuard {
    #[cfg(feature = "otel")]
    providers: otel::Providers,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        #[cfg(feature = "otel")]
        self.providers.shutdown();
    }
}

/// Installs the global subscriber, with `layers` for logs besides the output, and starts the OTLP
/// exporters that `config` asks for.
///
/// Call it outside the async runtime, and drop the guard there: the exporters send from threads of
/// their own with a blocking HTTP client, which can neither be made nor dropped inside a runtime.
pub fn init(config: &TelemetryConfig, layers: Vec<BoxLayer>) -> TelemetryGuard {
    let json = config.logs.format == LogFormat::Json;
    let mut logs = layers;
    logs.push(if json {
        Box::new(tracing_subscriber::fmt::layer().json())
    } else {
        Box::new(tracing_subscriber::fmt::layer())
    });
    #[cfg(feature = "otel")]
    let (traces, providers) = {
        let (traces, exported, providers) = otel::init(config);
        logs.extend(exported);
        (traces, providers)
    };
    #[cfg(not(feature = "otel"))]
    let traces: Option<BoxLayer> = {
        if config.otlp.resolved_endpoint().is_some() {
            eprintln!(
                "telemetry.otlp is set, but this build has no OTLP export (the `otel` feature)"
            );
        }
        None
    };

    // The level is that of the logs: spans are recorded whatever it is
    let mut all: Vec<BoxLayer> = logs
        .into_iter()
        .map(|layer| {
            let level = config.logs.level.clone();
            let filter =
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
            Box::new(layer.with_filter(filter)) as BoxLayer
        })
        .collect();
    all.extend(traces);
    tracing_subscriber::registry().with(all).init();
    TelemetryGuard {
        #[cfg(feature = "otel")]
        providers,
    }
}

/// What a run belongs to.
#[derive(Clone, Default)]
struct Origin {
    job_id: String,
    traceparent: Option<String>,
}

tokio::task_local! {
    static ORIGIN: Origin;
}

/// Runs `future` as the run `job_id`, which `traceparent` led to.
pub fn as_run<F: Future>(
    job_id: &str,
    traceparent: Option<&str>,
    future: F,
) -> impl Future<Output = F::Output> {
    let origin = Origin {
        job_id: job_id.to_string(),
        traceparent: traceparent
            .filter(|value| trace_id(value).is_some())
            .map(str::to_string),
    };
    ORIGIN.scope(origin, future)
}

/// The run that this is a part of.
pub fn run_id() -> Option<String> {
    ORIGIN.try_with(|origin| origin.job_id.clone()).ok()
}

/// The `traceparent` for what the current run calls: of its current span, or while no traces are
/// exported here, the one that led to the run.
pub fn traceparent() -> Option<String> {
    #[cfg(feature = "otel")]
    if let Some(own) = otel::traceparent(&Span::current()) {
        return Some(own);
    }
    ORIGIN
        .try_with(|origin| origin.traceparent.clone())
        .ok()
        .flatten()
}

/// The trace that a `traceparent` (`00-<trace>-<span>-<flags>`) names, if it is one.
pub fn trace_id(traceparent: &str) -> Option<&str> {
    let parts: Vec<&str> = traceparent.split('-').collect();
    let hex = |part: &str, length: usize| {
        part.len() == length && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let id = |part: &str, length: usize| hex(part, length) && part.bytes().any(|b| b != b'0');
    match parts[..] {
        ["00", trace, span, flags] if id(trace, 32) && id(span, 16) && hex(flags, 2) => Some(trace),
        _ => None,
    }
}

/// [`trace_id`] of a trace that is recorded, so that there is one to look at.
pub fn recorded_trace_id(traceparent: &str) -> Option<&str> {
    let flags = traceparent.rsplit('-').next()?;
    let sampled = u8::from_str_radix(flags, 16).ok()? & 1 == 1;
    trace_id(traceparent).filter(|_| sampled)
}

/// Puts the span of a try into the trace of its run: the first try begins it, `first`, the others
/// continue it. Links it to `origin`.
pub async fn join_trace(
    span: &Span,
    pool: &PgPool,
    schema: &str,
    job_id: &str,
    first: bool,
    origin: Option<&str>,
) {
    #[cfg(feature = "otel")]
    otel::join_trace(span, pool, schema, job_id, first, origin).await;
    #[cfg(not(feature = "otel"))]
    let _ = (span, pool, schema, job_id, first, origin);
}

/// The `traceparent` of the first try of a run.
pub async fn of_run(
    pool: &PgPool,
    schema: &str,
    job_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let sql = format!(
        "SELECT traceparent FROM {}.traces WHERE job_id = $1",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_optional(pool)
        .await
}

#[cfg(feature = "otel")]
mod otel {
    use super::BoxLayer;
    use crate::config::TelemetryConfig;
    use crate::db::quote_ident;
    use crate::metrics;
    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, TracerProvider,
    };
    use opentelemetry::{Context, KeyValue};
    use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
    use opentelemetry_sdk::logs::SdkLoggerProvider;
    use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
    use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
    use opentelemetry_sdk::Resource;
    use sqlx::{AssertSqlSafe, PgPool};
    use std::collections::HashMap;
    use tracing::Span;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_subscriber::filter::{dynamic_filter_fn, filter_fn};
    use tracing_subscriber::Layer;

    #[derive(Default)]
    pub struct Providers {
        tracer: Option<SdkTracerProvider>,
        meter: Option<SdkMeterProvider>,
        logger: Option<SdkLoggerProvider>,
    }

    impl Providers {
        pub fn shutdown(&mut self) {
            if let Some(provider) = self.tracer.take() {
                let _ = provider.shutdown();
            }
            if let Some(provider) = self.meter.take() {
                let _ = provider.shutdown();
            }
            if let Some(provider) = self.logger.take() {
                let _ = provider.shutdown();
            }
        }
    }

    /// The exporter's own HTTP client: exporting its events would log more of them.
    fn exporter_internal(target: &str) -> bool {
        ["hyper", "h2", "reqwest", "tower", "opentelemetry", "rustls"]
            .iter()
            .any(|prefix| target.starts_with(prefix))
    }

    /// The layers that feed the exporters: of traces, and of logs.
    pub fn init(config: &TelemetryConfig) -> (Option<BoxLayer>, Option<BoxLayer>, Providers) {
        let mut providers = Providers::default();
        let (mut traces, mut logs) = (None, None);
        let otlp = &config.otlp;
        let Some(endpoint) = otlp.resolved_endpoint() else {
            return (traces, logs, providers);
        };
        let resource = Resource::builder()
            .with_service_name(config.resolved_service_name())
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let headers: HashMap<String, String> = otlp.headers.clone().into_iter().collect();
        let url = |signal: &str| format!("{endpoint}/v1/{signal}");
        let mut exported = Vec::new();

        if otlp.traces {
            match opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(url("traces"))
                .with_headers(headers.clone())
                .build()
            {
                Ok(exporter) => {
                    let ratio = Sampler::TraceIdRatioBased(config.traces.sample_ratio);
                    let provider = SdkTracerProvider::builder()
                        .with_batch_exporter(exporter)
                        .with_sampler(Sampler::ParentBased(Box::new(ratio)))
                        .with_resource(resource.clone())
                        .build();
                    let layer = tracing_opentelemetry::layer()
                        .with_tracer(provider.tracer("graphpg-worker"))
                        // Its own spans, not those of apalis around them. Events are logs.
                        // Dynamic, so that it is asked every time: after a bare `enabled!`, as in
                        // sqlx, the answer to that would count for the next span of the thread
                        .with_filter(dynamic_filter_fn(|meta, _| {
                            meta.is_span() && meta.target().starts_with("graphpg_worker")
                        }));
                    traces = Some(Box::new(layer) as BoxLayer);
                    providers.tracer = Some(provider);
                    exported.push("traces");
                }
                Err(err) => eprintln!("OTLP trace export disabled: {err}"),
            }
        }

        if otlp.metrics {
            match opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_endpoint(url("metrics"))
                .with_headers(headers.clone())
                .build()
            {
                Ok(exporter) => {
                    use opentelemetry::metrics::MeterProvider as _;
                    let reader = PeriodicReader::builder(exporter)
                        .with_interval(otlp.interval.0)
                        .build();
                    let provider = SdkMeterProvider::builder()
                        .with_reader(reader)
                        .with_resource(resource.clone())
                        .build();
                    metrics::export_to(&provider.meter("graphpg-worker"), otlp.interval.0);
                    providers.meter = Some(provider);
                    exported.push("metrics");
                }
                Err(err) => eprintln!("OTLP metric export disabled: {err}"),
            }
        }

        if otlp.logs {
            match opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .with_endpoint(url("logs"))
                .with_headers(headers)
                .build()
            {
                Ok(exporter) => {
                    let provider = SdkLoggerProvider::builder()
                        .with_batch_exporter(exporter)
                        .with_resource(resource)
                        .build();
                    let layer =
                        opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(
                            &provider,
                        )
                        .with_filter(filter_fn(|meta| !exporter_internal(meta.target())));
                    logs = Some(Box::new(layer) as BoxLayer);
                    providers.logger = Some(provider);
                    exported.push("logs");
                }
                Err(err) => eprintln!("OTLP log export disabled: {err}"),
            }
        }

        if !exported.is_empty() {
            eprintln!("exporting {} over OTLP to {endpoint}", exported.join(", "));
        }
        (traces, logs, providers)
    }

    /// `None` while no traces are exported. Starts the span: its parent can no longer change.
    pub fn traceparent(span: &Span) -> Option<String> {
        let context = span.context();
        let span = context.span();
        let span = span.span_context();
        span.is_valid().then(|| {
            format!(
                "00-{}-{}-{:02x}",
                span.trace_id(),
                span.span_id(),
                span.trace_flags().to_u8()
            )
        })
    }

    fn span_context(traceparent: &str) -> Option<SpanContext> {
        super::trace_id(traceparent)?;
        let mut parts = traceparent.split('-').skip(1);
        let context = SpanContext::new(
            TraceId::from_hex(parts.next()?).ok()?,
            SpanId::from_hex(parts.next()?).ok()?,
            TraceFlags::new(u8::from_str_radix(parts.next()?, 16).ok()?),
            true,
            TraceState::default(),
        );
        Some(context)
    }

    pub async fn join_trace(
        span: &Span,
        pool: &PgPool,
        schema: &str,
        job_id: &str,
        first: bool,
        origin: Option<&str>,
    ) {
        // Without the layer there is nothing to join
        if span.set_parent(Context::new()).is_err() {
            return;
        }
        let warn = |error: sqlx::Error| tracing::warn!(job_id, %error, "the trace of the run is not known: this try gets its own");
        let before = if first {
            None
        } else {
            let before = super::of_run(pool, schema, job_id).await;
            before.unwrap_or_else(|error| {
                warn(error);
                None
            })
        };
        if let Some(context) = before.as_deref().and_then(span_context) {
            let _ = span.set_parent(Context::new().with_remote_span_context(context));
        }
        if let Some(origin) = origin.and_then(span_context) {
            span.add_link(origin);
        }
        let Some(own) = traceparent(span) else { return };
        if let Some(id) = super::recorded_trace_id(&own) {
            span.record("trace_id", id);
        }
        if before.is_none() {
            let sql = format!(
                "INSERT INTO {}.traces (job_id, traceparent) VALUES ($1, $2)
                 ON CONFLICT (job_id) DO UPDATE SET traceparent = excluded.traceparent",
                quote_ident(schema)
            );
            let stored = sqlx::query(AssertSqlSafe(sql))
                .bind(job_id)
                .bind(own)
                .execute(pool)
                .await;
            if let Err(error) = stored {
                warn(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn reads_a_traceparent() {
        assert_eq!(trace_id(TRACE), Some("4bf92f3577b34da6a3ce929d0e0e4736"));
        for other in [
            "",
            "x",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
        ] {
            assert_eq!(trace_id(other), None);
        }
        assert!(recorded_trace_id(TRACE).is_some());
        assert!(recorded_trace_id(&TRACE.replace("-01", "-00")).is_none());
    }

    #[tokio::test]
    async fn a_run_without_a_trace_passes_on_what_led_to_it() {
        assert_eq!(traceparent(), None);
        as_run("j", Some(TRACE), async {
            assert_eq!(traceparent().as_deref(), Some(TRACE));
            assert_eq!(run_id().as_deref(), Some("j"));
        })
        .await;
        as_run("j", Some("nonsense"), async {
            assert_eq!(traceparent(), None);
        })
        .await;
    }
}
