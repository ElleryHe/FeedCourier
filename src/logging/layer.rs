//! Unified redacting `tracing_subscriber::Layer` driving BOTH stdout (`text` or `json`) and
//! asynchronous bounded log storage (`logs.db` or ClickHouse) from a single redaction pass.

use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber, span};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter, Layer};

use crate::config::LogFormat;

use super::redact::{redact_field, redact_text};
use super::{LogRecord, level_to_num};

/// Single-pass tracing layer that redacts every event once, emits formatted output to stdout
/// according to `RUST_LOG` + `LOG_FORMAT`, and pushes matching records non-blockingly into the
/// bounded storage channel (`try_send`, incrementing `dropped` if full).
pub struct RedactingLayer {
    stdout_filter: EnvFilter,
    format: LogFormat,
    store_min_level_num: i32,
    tx: Option<mpsc::Sender<LogRecord>>,
    dropped: Arc<AtomicU64>,
}

impl RedactingLayer {
    pub fn new(
        stdout_filter: EnvFilter,
        format: LogFormat,
        store_min_level_num: i32,
        tx: Option<mpsc::Sender<LogRecord>>,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        Self {
            stdout_filter,
            format,
            store_min_level_num,
            tx,
            dropped,
        }
    }

    fn is_store_target(target: &str) -> bool {
        target.starts_with("feedcourier") || target.starts_with("tower_http")
    }

    fn store_enabled(&self, meta: &Metadata<'_>) -> bool {
        self.tx.is_some()
            && level_to_num(*meta.level()) >= self.store_min_level_num
            && Self::is_store_target(meta.target())
    }

    fn store_max_level(&self) -> LevelFilter {
        if self.tx.is_none() {
            return LevelFilter::OFF;
        }
        match self.store_min_level_num {
            ..=10 => LevelFilter::TRACE,
            11..=20 => LevelFilter::DEBUG,
            21..=30 => LevelFilter::INFO,
            31..=40 => LevelFilter::WARN,
            41..=50 => LevelFilter::ERROR,
            _ => LevelFilter::OFF,
        }
    }
}

struct RedactingVisitor {
    message: String,
    fields: Map<String, Value>,
    feed_id: Option<i64>,
    task_id: Option<i64>,
    route_id: Option<i64>,
    channel_id: Option<i64>,
    destination_id: Option<i64>,
    plugin_id: Option<String>,
}

impl RedactingVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Map::new(),
            feed_id: None,
            task_id: None,
            route_id: None,
            channel_id: None,
            destination_id: None,
            plugin_id: None,
        }
    }

    fn record_i64_field(&mut self, name: &str, value: i64) {
        if super::redact::is_sensitive_field_name(name) {
            self.fields
                .insert(name.to_string(), Value::String("[redacted]".to_string()));
            return;
        }
        match name {
            "feed_id" => self.feed_id = Some(value),
            "task_id" => self.task_id = Some(value),
            "route_id" => self.route_id = Some(value),
            "channel_id" => self.channel_id = Some(value),
            "destination_id" => self.destination_id = Some(value),
            _ => {}
        }
        self.fields
            .insert(name.to_string(), Value::Number(value.into()));
    }

    fn record_str_field(&mut self, name: &str, raw: &str) {
        if name == "message" {
            self.message = redact_text(raw);
            return;
        }
        let redacted = redact_field(name, raw);
        if name == "plugin_id" && !redacted.is_empty() && redacted != "[redacted]" {
            self.plugin_id = Some(redacted.clone());
        }
        self.fields
            .insert(name.to_string(), Value::String(redacted));
    }
}

impl Visit for RedactingVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_i64_field(field.name(), value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        let name = field.name();
        if super::redact::is_sensitive_field_name(name) {
            self.fields
                .insert(name.to_string(), Value::String("[redacted]".to_string()));
            return;
        }
        if let Ok(signed) = i64::try_from(value) {
            match name {
                "feed_id" => self.feed_id = Some(signed),
                "task_id" => self.task_id = Some(signed),
                "route_id" => self.route_id = Some(signed),
                "channel_id" => self.channel_id = Some(signed),
                "destination_id" => self.destination_id = Some(signed),
                _ => {}
            }
        }
        self.fields
            .insert(name.to_string(), Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        let name = field.name();
        if super::redact::is_sensitive_field_name(name) {
            self.fields
                .insert(name.to_string(), Value::String("[redacted]".to_string()));
            return;
        }
        self.fields.insert(name.to_string(), Value::Bool(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        let name = field.name();
        if super::redact::is_sensitive_field_name(name) {
            self.fields
                .insert(name.to_string(), Value::String("[redacted]".to_string()));
            return;
        }
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.fields.insert(name.to_string(), Value::Number(num));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_str_field(field.name(), value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_str_field(field.name(), &value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_str_field(field.name(), &format!("{value:?}"));
    }
}

#[derive(Debug, Default)]
struct SpanFields {
    fields: Map<String, Value>,
    feed_id: Option<i64>,
    task_id: Option<i64>,
    route_id: Option<i64>,
    channel_id: Option<i64>,
    destination_id: Option<i64>,
    plugin_id: Option<String>,
}

impl<S> Layer<S> for RedactingLayer
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        let stdout_interest = Filter::<S>::callsite_enabled(&self.stdout_filter, meta);
        if self.store_enabled(meta) {
            Interest::always()
        } else {
            stdout_interest
        }
    }

    fn enabled(&self, meta: &Metadata<'_>, ctx: Context<'_, S>) -> bool {
        self.store_enabled(meta) || Filter::enabled(&self.stdout_filter, meta, &ctx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Filter::<S>::max_level_hint(&self.stdout_filter)
            .map(|stdout_lf| stdout_lf.max(self.store_max_level()))
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        Filter::on_new_span(&self.stdout_filter, attrs, id, ctx.clone());
        if let Some(span) = ctx.span(id) {
            let mut visitor = RedactingVisitor::new();
            attrs.record(&mut visitor);
            span.extensions_mut().insert(SpanFields {
                fields: visitor.fields,
                feed_id: visitor.feed_id,
                task_id: visitor.task_id,
                route_id: visitor.route_id,
                channel_id: visitor.channel_id,
                destination_id: visitor.destination_id,
                plugin_id: visitor.plugin_id,
            });
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        Filter::on_record(&self.stdout_filter, id, values, ctx.clone());
        if let Some(span) = ctx.span(id) {
            let mut visitor = RedactingVisitor::new();
            values.record(&mut visitor);
            let mut exts = span.extensions_mut();
            if let Some(sf) = exts.get_mut::<SpanFields>() {
                for (k, v) in visitor.fields {
                    sf.fields.insert(k, v);
                }
                if visitor.feed_id.is_some() {
                    sf.feed_id = visitor.feed_id;
                }
                if visitor.task_id.is_some() {
                    sf.task_id = visitor.task_id;
                }
                if visitor.route_id.is_some() {
                    sf.route_id = visitor.route_id;
                }
                if visitor.channel_id.is_some() {
                    sf.channel_id = visitor.channel_id;
                }
                if visitor.destination_id.is_some() {
                    sf.destination_id = visitor.destination_id;
                }
                if visitor.plugin_id.is_some() {
                    sf.plugin_id = visitor.plugin_id;
                }
            } else {
                exts.insert(SpanFields {
                    fields: visitor.fields,
                    feed_id: visitor.feed_id,
                    task_id: visitor.task_id,
                    route_id: visitor.route_id,
                    channel_id: visitor.channel_id,
                    destination_id: visitor.destination_id,
                    plugin_id: visitor.plugin_id,
                });
            }
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        Filter::on_enter(&self.stdout_filter, id, ctx);
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        Filter::on_exit(&self.stdout_filter, id, ctx);
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        Filter::on_close(&self.stdout_filter, id, ctx);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level_num = level_to_num(*meta.level());
        let emit_stdout = Filter::enabled(&self.stdout_filter, meta, &ctx);
        let emit_store = self.store_enabled(meta);

        if !emit_stdout && !emit_store {
            return;
        }

        let now = Utc::now();
        let ts_ms = now.timestamp_millis();
        let mut visitor = RedactingVisitor::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                let exts = span.extensions();
                if let Some(sf) = exts.get::<SpanFields>() {
                    for (k, v) in &sf.fields {
                        visitor.fields.insert(k.clone(), v.clone());
                    }
                    if sf.feed_id.is_some() {
                        visitor.feed_id = sf.feed_id;
                    }
                    if sf.task_id.is_some() {
                        visitor.task_id = sf.task_id;
                    }
                    if sf.route_id.is_some() {
                        visitor.route_id = sf.route_id;
                    }
                    if sf.channel_id.is_some() {
                        visitor.channel_id = sf.channel_id;
                    }
                    if sf.destination_id.is_some() {
                        visitor.destination_id = sf.destination_id;
                    }
                    if sf.plugin_id.is_some() {
                        visitor.plugin_id = sf.plugin_id.clone();
                    }
                }
            }
        }
        event.record(&mut visitor);

        let level_str = level_label(*meta.level());
        let target = meta.target();

        if emit_stdout {
            let line = match self.format {
                LogFormat::Text => format_text_line(
                    &now.to_rfc3339_opts(SecondsFormat::Millis, true),
                    level_str,
                    target,
                    &visitor.message,
                    &visitor.fields,
                ),
                LogFormat::Json => format_json_line(
                    &now.to_rfc3339_opts(SecondsFormat::Millis, true),
                    level_str,
                    target,
                    &visitor.message,
                    &visitor.fields,
                ),
            };
            let mut handle = io::stdout().lock();
            let _ = writeln!(handle, "{line}");
        }

        if emit_store && let Some(ref tx) = self.tx {
            let fields_json =
                serde_json::to_string(&visitor.fields).unwrap_or_else(|_| "{}".to_string());
            let record = LogRecord {
                ts_ms,
                level: level_str.to_string(),
                level_num,
                target: target.to_string(),
                message: visitor.message,
                fields_json,
                feed_id: visitor.feed_id,
                task_id: visitor.task_id,
                route_id: visitor.route_id,
                channel_id: visitor.channel_id,
                destination_id: visitor.destination_id,
                plugin_id: visitor.plugin_id,
            };
            if tx.try_send(record).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::TRACE => "TRACE",
        Level::DEBUG => "DEBUG",
        Level::INFO => "INFO",
        Level::WARN => "WARN",
        Level::ERROR => "ERROR",
    }
}

fn escape_text_line_breaks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn escape_quoted_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn format_text_line(
    ts: &str,
    level: &str,
    target: &str,
    message: &str,
    fields: &Map<String, Value>,
) -> String {
    let safe_msg = escape_text_line_breaks(message);
    let mut out = format!("{ts} {level:>5} {target}: {safe_msg}");
    for (k, v) in fields {
        out.push(' ');
        out.push_str(k);
        out.push('=');
        match v {
            Value::String(s) => {
                if s.is_empty()
                    || s.chars()
                        .any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '='))
                {
                    out.push('"');
                    out.push_str(&escape_quoted_value(s));
                    out.push('"');
                } else {
                    out.push_str(s);
                }
            }
            other => out.push_str(&other.to_string()),
        }
    }
    out
}

fn format_json_line(
    ts: &str,
    level: &str,
    target: &str,
    message: &str,
    fields: &Map<String, Value>,
) -> String {
    let mut obj = Map::with_capacity(5);
    obj.insert("ts".to_string(), Value::String(ts.to_string()));
    obj.insert("level".to_string(), Value::String(level.to_string()));
    obj.insert("target".to_string(), Value::String(target.to_string()));
    obj.insert("message".to_string(), Value::String(message.to_string()));
    if !fields.is_empty() {
        obj.insert("fields".to_string(), Value::Object(fields.clone()));
    }
    serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn text_formatter_escapes_newlines_tabs_and_quotes() {
        let mut fields = Map::new();
        fields.insert(
            "uri".to_string(),
            Value::String("/api/v1/health".to_string()),
        );
        fields.insert(
            "detail".to_string(),
            Value::String("bad\"quote\nFAKE ERROR\tindented".to_string()),
        );
        let line = format_text_line(
            "2026-11-25T00:00:00.000Z",
            "INFO",
            "feedcourier::test",
            "line1\n2026-11-25T00:00:00.000Z ERROR forged",
            &fields,
        );
        assert!(
            !line.contains('\n'),
            "text log must stay single-line: {line}"
        );
        assert!(!line.contains('\r'));
        assert!(line.contains(r"line1\n2026-11-25T00:00:00.000Z ERROR forged"));
        assert!(line.contains("uri=/api/v1/health"));
        assert!(line.contains(r#"detail="bad\"quote\nFAKE ERROR\tindented""#));
    }

    #[test]
    fn redacting_layer_inherits_and_redacts_span_fields() {
        let (tx, mut rx) = mpsc::channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("off"),
            LogFormat::Text,
            10,
            Some(tx),
            dropped,
        );
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                target: "tower_http::trace",
                "http_request",
                method = "POST",
                uri = "/api/v1/routes",
                feed_id = 42_i64,
                bot_token = "123456:SECRET",
                token_name = "ops-bot"
            );
            let _enter = span.enter();
            tracing::info!(target: "tower_http::trace", status = 200_u64, "finished request");
        });

        let rec = rx.try_recv().expect("expected captured log record");
        assert_eq!(rec.feed_id, Some(42));
        let fields: Map<String, Value> = serde_json::from_str(&rec.fields_json).unwrap();
        assert_eq!(fields.get("method").and_then(Value::as_str), Some("POST"));
        assert_eq!(
            fields.get("uri").and_then(Value::as_str),
            Some("/api/v1/routes")
        );
        assert_eq!(fields.get("status").and_then(Value::as_u64), Some(200));
        assert_eq!(
            fields.get("bot_token").and_then(Value::as_str),
            Some("[redacted]")
        );
        assert_eq!(
            fields.get("token_name").and_then(Value::as_str),
            Some("ops-bot")
        );
    }

    struct TestCallsite;

    impl tracing::callsite::Callsite for TestCallsite {
        fn set_interest(&self, _: Interest) {}
        fn metadata(&self) -> &Metadata<'_> {
            unreachable!("TestCallsite::metadata should not be called directly")
        }
    }

    static TEST_CALLSITE: TestCallsite = TestCallsite;

    macro_rules! static_meta {
        ($name:expr, $target:expr, $level:expr, $kind:expr) => {{
            static META: Metadata<'static> = Metadata::new(
                $name,
                $target,
                $level,
                None,
                None,
                None,
                tracing::field::FieldSet::new(&[], tracing::callsite::Identifier(&TEST_CALLSITE)),
                $kind,
            );
            &META
        }};
    }

    #[test]
    fn disabled_third_party_callsites_return_never_and_skip_spans_and_events() {
        let (tx, mut rx) = mpsc::channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("feedcourier=info,tower_http=info"),
            LogFormat::Text,
            30,
            Some(tx),
            dropped,
        );

        let sqlx_debug = static_meta!(
            "sqlx.query",
            "sqlx::query",
            Level::DEBUG,
            tracing::metadata::Kind::SPAN
        );
        let h2_trace = static_meta!(
            "h2.frame",
            "h2::codec::framed_read",
            Level::TRACE,
            tracing::metadata::Kind::EVENT
        );
        let hyper_debug = static_meta!(
            "hyper.conn",
            "hyper::proto::h1::conn",
            Level::DEBUG,
            tracing::metadata::Kind::EVENT
        );
        let tower_debug = static_meta!(
            "http_request",
            "tower_http::trace",
            Level::DEBUG,
            tracing::metadata::Kind::SPAN
        );

        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, sqlx_debug).is_never()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, h2_trace).is_never()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, hyper_debug)
                .is_never()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, tower_debug)
                .is_never()
        );
        assert_eq!(
            Layer::<tracing_subscriber::Registry>::max_level_hint(&layer),
            Some(LevelFilter::INFO)
        );

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let sqlx_span = tracing::debug_span!(
                target: "sqlx::query",
                "sqlx.query",
                db.statement = "SELECT 1",
                bot_token = "123456:SECRET"
            );
            assert!(sqlx_span.is_disabled());
            assert!(sqlx_span.id().is_none());

            let h2_span = tracing::trace_span!(target: "h2::codec", "frame");
            assert!(h2_span.is_disabled());

            let hyper_span = tracing::debug_span!(target: "hyper::proto", "conn");
            assert!(hyper_span.is_disabled());

            assert!(!tracing::enabled!(target: "sqlx::query", Level::DEBUG));
            assert!(!tracing::enabled!(target: "h2::codec", Level::TRACE));
            assert!(!tracing::enabled!(target: "hyper::proto", Level::DEBUG));

            tracing::debug!(target: "sqlx::query", "should be skipped");
            tracing::trace!(target: "h2::codec", "should be skipped");
            tracing::debug!(target: "hyper::proto", "should be skipped");
        });

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn store_more_verbose_than_stdout_preserves_store_capture_span_inheritance_and_redaction() {
        let (tx, mut rx) = mpsc::channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("off"),
            LogFormat::Text,
            30,
            Some(tx),
            dropped,
        );

        let fc_info = static_meta!(
            "fc.info",
            "feedcourier::worker",
            Level::INFO,
            tracing::metadata::Kind::EVENT
        );
        let fc_debug = static_meta!(
            "fc.debug",
            "feedcourier::worker",
            Level::DEBUG,
            tracing::metadata::Kind::EVENT
        );
        let sqlx_info = static_meta!(
            "sqlx.info",
            "sqlx::query",
            Level::INFO,
            tracing::metadata::Kind::EVENT
        );

        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, fc_info).is_always()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, fc_debug).is_never()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, sqlx_info).is_never()
        );
        assert_eq!(
            Layer::<tracing_subscriber::Registry>::max_level_hint(&layer),
            Some(LevelFilter::INFO)
        );

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let disabled_span = tracing::info_span!(target: "sqlx::query", "query");
            assert!(disabled_span.is_disabled());

            let span = tracing::info_span!(
                target: "feedcourier::worker",
                "poll_feed",
                feed_id = 7_i64,
                api_key = "sk-super-secret"
            );
            assert!(!span.is_disabled());
            let _enter = span.enter();
            tracing::info!(
                target: "feedcourier::worker",
                "fetched https://user:pass@example.com/rss"
            );
            tracing::debug!(target: "feedcourier::worker", "below store threshold");
        });

        let rec = rx.try_recv().expect("expected stored info record");
        assert_eq!(rec.feed_id, Some(7));
        assert_eq!(rec.target, "feedcourier::worker");
        assert!(!rec.message.contains("user:pass"));
        let fields: Map<String, Value> = serde_json::from_str(&rec.fields_json).unwrap();
        assert_eq!(
            fields.get("api_key").and_then(Value::as_str),
            Some("[redacted]")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stdout_more_verbose_than_store_enables_third_party_without_storing() {
        let (tx, mut rx) = mpsc::channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("sqlx=debug"),
            LogFormat::Json,
            30,
            Some(tx),
            dropped,
        );

        let sqlx_debug = static_meta!(
            "sqlx.debug",
            "sqlx::query",
            Level::DEBUG,
            tracing::metadata::Kind::SPAN
        );
        let fc_info = static_meta!(
            "fc.info",
            "feedcourier::pipeline",
            Level::INFO,
            tracing::metadata::Kind::EVENT
        );
        let h2_debug = static_meta!(
            "h2.debug",
            "h2::codec",
            Level::DEBUG,
            tracing::metadata::Kind::EVENT
        );

        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, sqlx_debug)
                .is_always()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, fc_info).is_always()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, h2_debug).is_never()
        );
        assert_eq!(
            Layer::<tracing_subscriber::Registry>::max_level_hint(&layer),
            Some(LevelFilter::DEBUG)
        );

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let sqlx_span = tracing::debug_span!(target: "sqlx::query", "select_feeds");
            assert!(!sqlx_span.is_disabled());
            let _enter = sqlx_span.enter();
            assert!(tracing::enabled!(target: "sqlx::query", Level::DEBUG));
            assert!(!tracing::enabled!(target: "h2::codec", Level::DEBUG));
            tracing::debug!(target: "sqlx::query", rows = 3_u64, "query finished");
            tracing::info!(target: "feedcourier::pipeline", "pipeline ok");
        });

        let rec = rx.try_recv().expect("expected feedcourier info record");
        assert_eq!(rec.target, "feedcourier::pipeline");
        assert_eq!(rec.message, "pipeline ok");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn log_store_off_delegates_strictly_to_stdout_filter() {
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("feedcourier=info"),
            LogFormat::Text,
            10,
            None,
            dropped,
        );

        assert_eq!(layer.store_max_level(), LevelFilter::OFF);
        assert_eq!(
            Layer::<tracing_subscriber::Registry>::max_level_hint(&layer),
            Some(LevelFilter::INFO)
        );

        let fc_info = static_meta!(
            "fc.info",
            "feedcourier::api",
            Level::INFO,
            tracing::metadata::Kind::SPAN
        );
        let tower_info = static_meta!(
            "tower.info",
            "tower_http::trace",
            Level::INFO,
            tracing::metadata::Kind::SPAN
        );
        let sqlx_debug = static_meta!(
            "sqlx.debug",
            "sqlx::query",
            Level::DEBUG,
            tracing::metadata::Kind::EVENT
        );

        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, fc_info).is_always()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, tower_info).is_never()
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, sqlx_debug).is_never()
        );

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let fc_span = tracing::info_span!(target: "feedcourier::api", "req");
            assert!(!fc_span.is_disabled());
            let tower_span = tracing::info_span!(target: "tower_http::trace", "http");
            assert!(tower_span.is_disabled());
        });
    }

    #[test]
    fn dynamic_stdout_directive_propagates_sometimes_interest() {
        let (tx, _rx) = mpsc::channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let layer = RedactingLayer::new(
            EnvFilter::new("[dynamic_scope]=debug,feedcourier=info"),
            LogFormat::Text,
            30,
            Some(tx),
            dropped,
        );

        let sqlx_debug = static_meta!(
            "sqlx.dynamic",
            "sqlx::query",
            Level::DEBUG,
            tracing::metadata::Kind::EVENT
        );
        assert!(
            Layer::<tracing_subscriber::Registry>::register_callsite(&layer, sqlx_debug)
                .is_sometimes()
        );

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::enabled!(target: "sqlx::query", Level::DEBUG));
            let scope = tracing::info_span!(target: "feedcourier::test", "dynamic_scope");
            let _enter = scope.enter();
            assert!(tracing::enabled!(target: "sqlx::query", Level::DEBUG));
        });
    }

    #[test]
    fn store_max_level_maps_numeric_thresholds() {
        let (tx, _rx) = mpsc::channel(1);
        for (level_num, expected) in [
            (10, LevelFilter::TRACE),
            (20, LevelFilter::DEBUG),
            (30, LevelFilter::INFO),
            (40, LevelFilter::WARN),
            (50, LevelFilter::ERROR),
            (60, LevelFilter::OFF),
        ] {
            let layer = RedactingLayer::new(
                EnvFilter::new("off"),
                LogFormat::Text,
                level_num,
                Some(tx.clone()),
                Arc::new(AtomicU64::new(0)),
            );
            assert_eq!(layer.store_max_level(), expected);
        }
    }
}
