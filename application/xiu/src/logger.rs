use std::fs;
use std::io::IsTerminal;
use std::str::FromStr;
use std::sync::{OnceLock, RwLock};

use anyhow::{bail, Context as _, Result};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_appender::rolling::{Builder as RollingBuilder, Rotation};
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{reload, EnvFilter, Registry};

use crate::config::{LogConfig, LogFile, LogFormat};

pub type FilterReloadHandle = reload::Handle<HotFilter, Registry>;

const TIMESTAMP_FMT: &str = "%Y-%m-%dT%H:%M:%S%.3f%:z";

#[derive(Default)]
struct RecordedSpanFields {
    fields: Vec<(&'static str, String)>,
}

impl RecordedSpanFields {
    fn upsert(&mut self, name: &'static str, val: String) {
        if let Some((_, existing)) = self.fields.iter_mut().find(|(k, _)| *k == name) {
            *existing = val;
        } else {
            self.fields.push((name, val));
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

impl Visit for RecordedSpanFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.upsert(field.name(), value.to_owned());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.upsert(field.name(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.upsert(field.name(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.upsert(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.upsert(field.name(), format!("{value:?}"));
    }
}

struct RetroSpanRule {
    target_prefix: Option<String>,
    span_name: Option<String>,
    fields: Vec<(String, Option<String>)>,
    level: LevelFilter,
}

impl RetroSpanRule {
    fn parse_all(directive: &str) -> Vec<Self> {
        let mut rules = Vec::new();
        // Split top-level comma-separated directives while respecting `{...}` field lists
        let mut start = 0usize;
        let mut brace_depth = 0usize;
        let bytes = directive.as_bytes();
        for i in 0..=bytes.len() {
            if i < bytes.len() {
                match bytes[i] {
                    b'{' => brace_depth += 1,
                    b'}' => brace_depth = brace_depth.saturating_sub(1),
                    b',' if brace_depth == 0 => {
                        if let Some(r) = Self::parse_one(&directive[start..i]) {
                            rules.push(r);
                        }
                        start = i + 1;
                    }
                    _ => {}
                }
            } else if let Some(r) = Self::parse_one(&directive[start..]) {
                rules.push(r);
            }
        }
        rules
    }

    fn parse_one(part: &str) -> Option<Self> {
        let part = part.trim();
        let open_bracket = part.find('[')?;
        let close_bracket = part.rfind("]=")?;
        if close_bracket <= open_bracket {
            return None;
        }
        let target_raw = part[..open_bracket].trim();
        let target_prefix = (!target_raw.is_empty()).then(|| target_raw.to_owned());
        let level_raw = part[close_bracket + 2..].trim();
        let level = LevelFilter::from_str(level_raw).ok()?;

        let inside = part[open_bracket + 1..close_bracket].trim();
        let (span_name, fields_raw) = match inside.find('{') {
            Some(brace_open) => {
                let brace_close = inside.rfind('}')?;
                let name = inside[..brace_open].trim();
                (
                    (!name.is_empty()).then(|| name.to_owned()),
                    Some(&inside[brace_open + 1..brace_close]),
                )
            }
            None => ((!inside.is_empty()).then(|| inside.to_owned()), None),
        };

        let mut fields = Vec::new();
        if let Some(f_str) = fields_raw {
            for kv in f_str.split(',') {
                let kv = kv.trim();
                if kv.is_empty() {
                    continue;
                }
                if let Some((k, v)) = kv.split_once('=') {
                    let clean_v = v.trim().trim_matches('"').to_owned();
                    fields.push((k.trim().to_owned(), Some(clean_v)));
                } else {
                    fields.push((kv.to_owned(), None));
                }
            }
        }

        Some(Self {
            target_prefix,
            span_name,
            fields,
            level,
        })
    }
}

/// Reloadable `EnvFilter` layer that also retroactively matches already-active long-lived
/// session/stream spans via `Registry` span extensions (enabling zero-disconnect hot debug on live streams).
pub struct HotFilter {
    env_filter: EnvFilter,
    retro_rules: Vec<RetroSpanRule>,
}

impl HotFilter {
    pub fn try_new(directive: &str) -> std::result::Result<Self, String> {
        let trimmed = directive.trim();
        if trimmed.is_empty() {
            return Err(String::from("filter directive must not be empty"));
        }
        let env_filter = EnvFilter::try_new(trimmed).map_err(|e| e.to_string())?;
        let retro_rules = RetroSpanRule::parse_all(trimmed);
        Ok(Self {
            env_filter,
            retro_rules,
        })
    }
}

impl<S> Layer<S> for HotFilter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn register_callsite(
        &self,
        metadata: &'static Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        <EnvFilter as Layer<S>>::register_callsite(&self.env_filter, metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        <EnvFilter as Layer<S>>::max_level_hint(&self.env_filter)
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: Context<'_, S>) -> bool {
        if <EnvFilter as Layer<S>>::enabled(&self.env_filter, metadata, ctx.clone()) {
            return true;
        }
        if self.retro_rules.is_empty() || !metadata.is_event() {
            return false;
        }
        let Some(current) = ctx.lookup_current() else {
            return false;
        };
        for rule in &self.retro_rules {
            if metadata.level() > &rule.level {
                continue;
            }
            if let Some(prefix) = &rule.target_prefix {
                if !metadata.target().starts_with(prefix.as_str()) {
                    continue;
                }
            }
            for span in current.scope() {
                if let Some(expected_name) = &rule.span_name {
                    if span.name() != expected_name {
                        continue;
                    }
                }
                let exts = span.extensions();
                let Some(rec) = exts.get::<RecordedSpanFields>() else {
                    continue;
                };
                let all_match = rule.fields.iter().all(|(k, expected_v)| match expected_v {
                    Some(ev) => rec.get(k).is_some_and(|actual| actual == ev),
                    None => rec.get(k).is_some(),
                });
                if all_match {
                    return true;
                }
            }
        }
        false
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut rec = RecordedSpanFields::default();
            attrs.record(&mut rec);
            span.extensions_mut().replace(rec);
        }
        self.env_filter.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut exts = span.extensions_mut();
            if let Some(rec) = exts.get_mut::<RecordedSpanFields>() {
                values.record(rec);
            } else {
                let mut rec = RecordedSpanFields::default();
                values.record(&mut rec);
                exts.insert(rec);
            }
        }
        self.env_filter.on_record(id, values, ctx);
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.env_filter.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.env_filter.on_exit(id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        self.env_filter.on_close(id, ctx);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.env_filter.on_event(event, ctx);
    }
}

struct LogReloadState {
    handle: Option<FilterReloadHandle>,
    current: String,
}

static LOG_STATE: OnceLock<RwLock<LogReloadState>> = OnceLock::new();

fn state_lock() -> &'static RwLock<LogReloadState> {
    LOG_STATE.get_or_init(|| {
        RwLock::new(LogReloadState {
            handle: None,
            current: String::from("info"),
        })
    })
}

/// Guard holding the background non-blocking file appender thread.
/// Dropping this guard flushes buffered log lines before process exit.
#[must_use = "must bind LoggerGuard to a named variable (e.g. let _log_guard = ...) until graceful shutdown completes"]
pub struct LoggerGuard {
    _file_guard: Option<WorkerGuard>,
}

pub fn parse_rotation(rotate: &str) -> Result<Rotation> {
    match rotate.trim() {
        "day" => Ok(Rotation::DAILY),
        "hour" => Ok(Rotation::HOURLY),
        "minute" => Ok(Rotation::MINUTELY),
        "never" => Ok(Rotation::NEVER),
        other => bail!("invalid log rotate mode '{other}', expected day|hour|minute|never"),
    }
}

pub fn resolve_initial_directive(cfg: &LogConfig) -> String {
    if let Ok(env_val) = std::env::var("RUST_LOG") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(filter) = cfg
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return filter.to_owned();
    }
    let level = cfg.level.trim();
    if level.is_empty() {
        String::from("info")
    } else {
        level.to_owned()
    }
}

pub fn build_non_blocking_file(file_cfg: &LogFile) -> Result<(NonBlocking, WorkerGuard)> {
    let rotation = parse_rotation(&file_cfg.rotate)?;
    let dir = file_cfg.path.trim();
    if dir.is_empty() {
        bail!("log.file.path must not be empty");
    }
    let prefix = file_cfg.prefix.trim();
    if prefix.is_empty() {
        bail!("log.file.prefix must not be empty");
    }
    fs::create_dir_all(dir).with_context(|| format!("failed to create log directory '{dir}'"))?;

    let mut builder = RollingBuilder::new()
        .rotation(rotation)
        .filename_prefix(prefix)
        .filename_suffix("log");
    if file_cfg.max_files > 0 {
        builder = builder.max_log_files(file_cfg.max_files);
    }
    let appender = builder
        .build(dir)
        .with_context(|| format!("failed to initialize rolling file appender in '{dir}'"))?;
    Ok(tracing_appender::non_blocking(appender))
}

/// Initializes the global `tracing` subscriber (including the `tracing-log` compatibility bridge).
pub fn init(cfg: &LogConfig) -> Result<LoggerGuard> {
    let directive = resolve_initial_directive(cfg);
    let hot_filter = HotFilter::try_new(&directive)
        .map_err(|e| anyhow::anyhow!("invalid log filter directive '{directive}': {e}"))?;
    let (filter_layer, reload_handle) = reload::Layer::new(hot_filter);

    let (non_blocking, file_guard) = match &cfg.file {
        Some(f) if f.enabled => {
            let (nb, guard) = build_non_blocking_file(f)?;
            (Some(nb), Some(guard))
        }
        _ => (None, None),
    };

    let timer = ChronoLocal::new(TIMESTAMP_FMT.to_owned());
    let stdout_ansi = std::io::stdout().is_terminal();

    let console_text = (cfg.console && cfg.format == LogFormat::Text).then(|| {
        fmt::layer()
            .with_timer(timer.clone())
            .with_ansi(stdout_ansi)
            .with_target(true)
    });
    let console_json = (cfg.console && cfg.format == LogFormat::Json).then(|| {
        fmt::layer()
            .json()
            .with_timer(timer.clone())
            .with_ansi(false)
            .with_current_span(true)
            .with_span_list(false)
            .flatten_event(true)
    });
    let file_text = match (&non_blocking, cfg.format) {
        (Some(writer), LogFormat::Text) => Some(
            fmt::layer()
                .with_writer(writer.clone())
                .with_timer(timer.clone())
                .with_ansi(false)
                .with_target(true),
        ),
        _ => None,
    };
    let file_json = match (&non_blocking, cfg.format) {
        (Some(writer), LogFormat::Json) => Some(
            fmt::layer()
                .json()
                .with_writer(writer.clone())
                .with_timer(timer)
                .with_ansi(false)
                .with_current_span(true)
                .with_span_list(false)
                .flatten_event(true),
        ),
        _ => None,
    };

    let subscriber = tracing_subscriber::registry()
        .with(filter_layer)
        .with(console_text)
        .with(console_json)
        .with(file_text)
        .with(file_json);

    if subscriber.try_init().is_ok() {
        if let Ok(mut st) = state_lock().write() {
            st.handle = Some(reload_handle);
            st.current = directive;
        }
    }

    Ok(LoggerGuard {
        _file_guard: file_guard,
    })
}

/// Builds an isolated reloadable subscriber writing to `writer` (used for parallel scoped tests).
pub fn build_writer_subscriber<W>(
    directive: &str,
    format: LogFormat,
    ansi: bool,
    writer: W,
) -> Result<(impl Subscriber + Send + Sync, FilterReloadHandle)>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let hot_filter = HotFilter::try_new(directive)
        .map_err(|e| anyhow::anyhow!("invalid log filter directive '{directive}': {e}"))?;
    let (filter_layer, reload_handle) = reload::Layer::new(hot_filter);
    let timer = ChronoLocal::new(TIMESTAMP_FMT.to_owned());

    let (text_layer, json_layer) = match format {
        LogFormat::Text => (
            Some(
                fmt::layer()
                    .with_writer(writer)
                    .with_timer(timer)
                    .with_ansi(ansi)
                    .with_target(true),
            ),
            None,
        ),
        LogFormat::Json => (
            None,
            Some(
                fmt::layer()
                    .json()
                    .with_writer(writer)
                    .with_timer(timer)
                    .with_ansi(false)
                    .with_current_span(true)
                    .with_span_list(false)
                    .flatten_event(true),
            ),
        ),
    };

    let sub = tracing_subscriber::registry()
        .with(filter_layer)
        .with(text_layer)
        .with(json_layer);
    Ok((sub, reload_handle))
}

pub fn current_filter() -> String {
    state_lock()
        .read()
        .map(|s| s.current.clone())
        .unwrap_or_else(|_| String::from("info"))
}

pub fn update_filter(directive: &str) -> std::result::Result<String, String> {
    let trimmed = directive.trim();
    let new_filter = HotFilter::try_new(trimmed)?;
    let mut st = state_lock()
        .write()
        .map_err(|_| String::from("log reload state lock poisoned"))?;
    if let Some(handle) = &st.handle {
        handle.reload(new_filter).map_err(|e| e.to_string())?;
    }
    st.current = trimmed.to_owned();
    Ok(trimmed.to_owned())
}
