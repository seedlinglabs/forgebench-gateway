//! Operator metrics in the Prometheus text format.
//!
//! Names, labels and buckets are those of the Python gateway. One [`Metrics`] covers the whole
//! process, where Python's workers each counted their own share.
//!
//! A label comes from the fixed lists below, never from a request. So there are at most 76 pairs of
//! operation and outcome, and no name, key or model can reach the output.

use crate::query::Query;
use crate::reply::{Answer, NO_STORE, Refusal};
use gw_types::{Clock, Number, PyStyle, Rendered, Secret, SystemClock, Value, py_dumps};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const PREFIX: &str = "forgebench_gateway_";
const CONTENT_TYPE: &str = "text/plain; version=1.0.0; charset=utf-8";
const BUCKETS: [f64; 15] =
    [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0];

/// The `operation` label of a request, or `None` if it isn't counted. `path` is the canonical
/// route: percent-decoded, and with `/v1` added to an unversioned alias.
pub fn operation_label(method: &str, path: &str) -> Option<&'static str> {
    if method != "POST" {
        return None;
    }
    if let Some((model, method)) =
        path.strip_prefix("/v1beta/models/").and_then(|rest| rest.rsplit_once(':'))
    {
        return match method {
            _ if model.is_empty() => None,
            "generateContent" => Some("gemini_generate"),
            "streamGenerateContent" => Some("gemini_stream"),
            "countTokens" => Some("gemini_count_tokens"),
            _ => None,
        };
    }
    Some(match path {
        "/v1/chat/completions" => "chat_completions",
        "/v1/embeddings" => "embeddings",
        "/v1/moderations" => "moderations",
        "/v1/rerank" => "rerank",
        "/v1/ocr" => "ocr",
        "/v1/audio/speech" => "audio_speech",
        "/v1/audio/transcriptions" => "audio_transcriptions",
        "/v1/audio/translations" => "audio_translations",
        "/v1/images/generations" => "images_generations",
        "/v1/images/edits" => "images_edits",
        "/v1/messages" => "messages",
        "/v1/messages/count_tokens" => "messages_count_tokens",
        "/v1/responses" => "responses",
        "/v1/responses/input_tokens" => "responses_input_tokens",
        "/v1/responses/compact" => "responses_compact",
        "/v1beta/interactions" => "interactions",
        _ => return None,
    })
}

/// The `outcome` label.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Outcome {
    /// A complete 2xx response.
    Success,
    /// A complete 4xx response.
    Denied,
    /// Any other complete response, or a failure before the response started.
    Error,
    /// The response never finished, whatever its status.
    Interrupted,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Denied => "denied",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
        }
    }
}

struct Series<T> {
    operation: &'static str,
    outcome: Option<Outcome>,
    /// Unix time of the first event.
    created: f64,
    value: T,
}

#[derive(Default)]
struct Histogram {
    /// By upper bound, the last one without a bound.
    counts: [u64; BUCKETS.len() + 1],
    sum: f64,
}

impl Histogram {
    fn observe(&mut self, seconds: f64) {
        let at = BUCKETS.iter().position(|bound| seconds <= *bound).unwrap_or(BUCKETS.len());
        if let Some(count) = self.counts.get_mut(at) {
            *count = count.saturating_add(1);
        }
        self.sum += seconds;
    }
}

/// Series in the order of their first event, as Python lists them.
type Family<T> = Vec<Series<T>>;

fn series<'a, T: Default>(
    family: &'a mut Family<T>,
    operation: &'static str,
    outcome: Option<Outcome>,
    now: f64,
) -> Option<&'a mut T> {
    let known = |s: &Series<T>| s.operation == operation && s.outcome == outcome;
    let at = family.iter().position(known).unwrap_or_else(|| {
        family.push(Series { operation, outcome, created: now, value: T::default() });
        family.len() - 1
    });
    family.get_mut(at).map(|series| &mut series.value)
}

#[derive(Default)]
struct State {
    requests: Family<u64>,
    active: Family<i64>,
    first_body: Family<Histogram>,
    duration: Family<Histogram>,
}

/// All counters of this process.
pub struct Metrics {
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
    lost: Option<Arc<AtomicU64>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock::new()))
    }
}

impl Metrics {
    /// Counters at zero.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self { state: Mutex::default(), clock, lost: None }
    }

    /// Also show how often a provider's reply was waiting unread. Python has no such counter.
    #[must_use]
    pub fn with_lost(self, count: Arc<AtomicU64>) -> Self {
        Self { lost: Some(count), ..self }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The counters are valid after every statement, so a panic elsewhere doesn't spoil them.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follow one request from before authentication until its response ends. `None` for a route
    /// that isn't counted.
    pub fn watch(self: &Arc<Self>, method: &str, path: &str) -> Option<Watch> {
        let operation = operation_label(method, path)?;
        let started = self.clock.mono();
        let now = self.clock.wall();
        if let Some(active) = series(&mut self.lock().active, operation, None, now) {
            *active += 1;
        }
        Some(Watch {
            metrics: self.clone(),
            operation,
            started,
            status: None,
            first_body: None,
            complete: false,
            failed: false,
            cut: false,
        })
    }

    fn record(&self, watch: &Watch, outcome: Outcome) {
        let seconds = |at: Duration| at.saturating_sub(watch.started).as_secs_f64();
        let (finished, now) = (self.clock.mono(), self.clock.wall());
        let (operation, outcome) = (watch.operation, Some(outcome));
        let mut state = self.lock();
        if let Some(active) = series(&mut state.active, operation, None, now) {
            *active -= 1;
        }
        if let Some(count) = series(&mut state.requests, operation, outcome, now) {
            *count = count.saturating_add(1);
        }
        if let Some(histogram) = series(&mut state.duration, operation, outcome, now) {
            histogram.observe(seconds(finished));
        }
        if let Some(first) = watch.first_body
            && let Some(histogram) = series(&mut state.first_body, operation, outcome, now)
        {
            histogram.observe(seconds(first));
        }
    }

    /// The whole output.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let state = self.lock();
        let head = |out: &mut String, name: &str, help: &str, kind: &str| {
            let _ = writeln!(out, "# HELP {PREFIX}{name} {help}\n# TYPE {PREFIX}{name} {kind}");
        };
        // Python lists the creation times after the samples of each family.
        fn created<T>(out: &mut String, name: &str, help: &str, family: &Family<T>) {
            if family.is_empty() {
                return;
            }
            let _ = writeln!(out, "# HELP {PREFIX}{name} {help}\n# TYPE {PREFIX}{name} gauge");
            for s in family {
                line(out, name, None, s, &go_float(s.created));
            }
        }

        let help = "Inference requests by final outcome.";
        head(&mut out, "requests_total", help, "counter");
        for s in &state.requests {
            line(&mut out, "requests_total", None, s, &go_float(s.value as f64));
        }
        created(&mut out, "requests_created", help, &state.requests);

        head(&mut out, "active_requests", "Inference requests currently in progress.", "gauge");
        for s in &state.active {
            line(&mut out, "active_requests", None, s, &go_float(s.value as f64));
        }

        let histograms = [
            (
                "time_to_first_body_seconds",
                "Seconds until the first non-empty response body send completes.",
                &state.first_body,
            ),
            (
                "request_duration_seconds",
                "Seconds through completion of the ASGI request.",
                &state.duration,
            ),
        ];
        for (name, help, family) in histograms {
            head(&mut out, name, help, "histogram");
            let bucket = format!("{name}_bucket");
            for s in family {
                let mut total = 0u64;
                let bounds = BUCKETS.iter().copied().chain([f64::INFINITY]);
                for (bound, count) in bounds.zip(s.value.counts) {
                    total = total.saturating_add(count);
                    line(&mut out, &bucket, Some(bound), s, &go_float(total as f64));
                }
                line(&mut out, &format!("{name}_count"), None, s, &go_float(total as f64));
                line(&mut out, &format!("{name}_sum"), None, s, &go_float(s.value.sum));
            }
            created(&mut out, &format!("{name}_created"), help, family);
        }
        if let Some(lost) = &self.lost {
            let help = "Replies of a provider that waited unread until the gateway looked again.";
            head(&mut out, "lost_events_total", help, "counter");
            let count = go_float(lost.load(Ordering::Relaxed) as f64);
            let _ = writeln!(out, "{PREFIX}lost_events_total {count}");
        }
        out
    }
}

/// Labels in name order. Their values are fixed words that need no escapes.
fn line<T>(out: &mut String, name: &str, le: Option<f64>, series: &Series<T>, value: &str) {
    let _ = write!(out, "{PREFIX}{name}{{");
    if let Some(bound) = le {
        let _ = write!(out, "le=\"{}\",", go_float(bound));
    }
    let _ = write!(out, "operation=\"{}\"", series.operation);
    if let Some(outcome) = series.outcome {
        let _ = write!(out, ",outcome=\"{}\"", outcome.label());
    }
    let _ = writeln!(out, "}} {value}");
}

/// `floatToGoString` of prometheus_client: Python's `repr`, but with an exponent from a million up.
fn go_float(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "+Inf" } else { "-Inf" }.into();
    }
    let number = Number::from_f64(value).map(Value::Number);
    let Some(text) = number.and_then(|n| py_dumps(&n, PyStyle::Compact).ok()) else {
        return "NaN".into();
    };
    match text.split_once('.') {
        Some((whole, fraction)) if value > 0.0 && whole.len() > 6 => {
            let (first, rest) = whole.split_at(1);
            let digits = format!("{first}.{rest}{fraction}");
            format!("{}e+0{}", digits.trim_end_matches(['0', '.']), whole.len() - 1)
        }
        _ => text,
    }
}

/// One counted request. Dropping it counts the request, so a cancelled one isn't lost.
#[must_use = "dropping it counts the request as interrupted"]
pub struct Watch {
    metrics: Arc<Metrics>,
    operation: &'static str,
    started: Duration,
    status: Option<u16>,
    first_body: Option<Duration>,
    complete: bool,
    failed: bool,
    cut: bool,
}

impl Watch {
    /// The response starts. Its status alone says nothing about whether a stream finishes.
    pub fn status(&mut self, status: u16) {
        self.status = Some(status);
    }

    /// A piece of the body was written to the client. `last` is true at the proper end.
    pub fn sent(&mut self, bytes: usize, last: bool) {
        if bytes > 0 && self.first_body.is_none() {
            self.first_body = Some(self.metrics.clock.mono());
        }
        self.complete |= last;
    }

    /// The handler failed, other than by losing its client.
    pub fn failed(&mut self) {
        self.failed = true;
    }

    /// The client left or the request was cancelled. Only needed if the last piece may already have
    /// been written: an unfinished response counts as interrupted anyway.
    pub fn interrupted(&mut self) {
        self.cut = true;
    }

    /// How the request would count if it ended now.
    pub fn outcome(&self) -> Outcome {
        match self.status {
            _ if self.cut => Outcome::Interrupted,
            None if self.failed => Outcome::Error,
            Some(status) if self.complete && !self.failed => match status {
                200..300 => Outcome::Success,
                400..500 => Outcome::Denied,
                _ => Outcome::Error,
            },
            _ => Outcome::Interrupted,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.metrics.record(self, self.outcome());
    }
}

/// Guards `/metrics` with the operator's own token. No client key opens it.
pub struct MetricsAccess {
    digest: [u8; 32],
}

impl MetricsAccess {
    /// `token` is `FORGEBENCH_GATEWAY_METRICS_TOKEN`.
    pub fn new(token: &Secret) -> Self {
        Self { digest: Sha256::digest(token.expose()).into() }
    }

    /// `GET /metrics`. `authorization` holds every header of that name, `api_key` is true if there
    /// is an `x-api-key` header, and `has_body` if the request carried any body byte.
    pub fn scrape(
        &self,
        metrics: &Metrics,
        authorization: &[&[u8]],
        api_key: bool,
        query: &Query,
        has_body: bool,
    ) -> Answer {
        let token = match authorization {
            [header] if !api_key => header.split_at_checked(7),
            _ => None,
        };
        let token = token.filter(|(scheme, _)| scheme.eq_ignore_ascii_case(b"bearer "));
        let same = token.is_some_and(|(_, token)| {
            let digest: [u8; 32] = Sha256::digest(token).into();
            // No early exit, so the time says nothing about how much of a guess was right.
            let pairs = digest.iter().zip(&self.digest);
            pairs.fold(0, |diff, (a, b)| std::hint::black_box(diff | (a ^ b))) == 0
        });
        if !same {
            return Err(Refusal::new(401, "Invalid metrics token")
                .with("cache-control", NO_STORE)
                .with("www-authenticate", "Bearer"));
        }
        if query.is_sent() {
            return Err(
                Refusal::bad("Metrics do not accept parameters").with("cache-control", NO_STORE)
            );
        }
        if has_body {
            return Err(
                Refusal::bad("Metrics do not accept a body").with("cache-control", NO_STORE)
            );
        }
        let headers =
            vec![("cache-control", NO_STORE.to_owned()), ("content-type", CONTENT_TYPE.to_owned())];
        Ok(Rendered { status: 200, headers, body: metrics.render().into() })
    }
}
