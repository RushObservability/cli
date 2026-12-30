use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use url::Url;

#[cfg(test)]
#[path = "api_tests.rs"]
mod coverage_tests;

use crate::{
    config::Config,
    model::{QuerySpec, Signal, TailRecord},
};

#[derive(Debug, Error)]
pub enum ApiError {
    #[error(
        "Rush rejected the API key or session (401). Create an API key in Settings and set RUSH_API_KEY"
    )]
    Unauthorized,
    #[error("Rush denied access to this tenant or operation (403)")]
    Forbidden,
    #[error(
        "Rush returned a redirect ({status}); configure the final API URL directly. Redirects are disabled to protect credentials and query data"
    )]
    Redirect { status: StatusCode },
    #[error("Rush returned {status}: {message}")]
    Response { status: StatusCode, message: String },
    #[error(
        "Rush sent more than {max} bytes in one response; refusing to buffer it. \
This should not happen against a healthy server"
    )]
    ResponseTooLarge { max: usize },
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),
}

/// Longest server-supplied error text we will repeat back.
const MAX_SERVER_MESSAGE_CHARS: usize = 300;

/// Make server-supplied text safe to print to a terminal.
///
/// The message in an error body is chosen by whoever is answering our
/// requests. In JSON mode it is written straight to stderr, which bypasses the
/// TUI: ratatui discards control characters when it fills its cell buffer, but
/// `eprintln!` does not, so raw bytes would reach the terminal verbatim.
///
/// Removed:
/// - control characters, which covers ESC and therefore every CSI/OSC escape
///   sequence a terminal would act on, plus newlines that would let one error
///   forge additional output lines
/// - Unicode bidirectional overrides, which can reorder displayed text so it
///   reads differently from its bytes (the Trojan Source trick)
///
/// The result is also length-capped: the body cap is measured in megabytes,
/// which is far more than belongs on one error line.
fn sanitise_server_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| {
            // is_control covers C0, C1 and DEL. Bidi controls are Cf, not Cc,
            // so they have to be named.
            !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= MAX_SERVER_MESSAGE_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_SERVER_MESSAGE_CHARS).collect();
    out.push('…');
    out
}

/// Largest response body we will buffer, in bytes.
///
/// A tail query asks for at most a few thousand rows, so a healthy server stays
/// far below this. The cap exists so a hostile or malfunctioning server cannot
/// make the client allocate without bound: the request timeout limits how long
/// a body may stream for, but says nothing about how large it may be.
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Read a response body, refusing to buffer more than `max` bytes.
///
/// Chunks are counted as they arrive rather than trusting Content-Length,
/// which a hostile server can omit or understate; chunked encoding has no
/// length at all. Reading stops at the first chunk that would exceed the cap,
/// so the peak allocation is bounded by `max` plus one chunk.
async fn read_body_capped(
    mut response: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, ApiError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(ApiError::ResponseTooLarge { max });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Clone)]
pub struct RushClient {
    http: Client,
    base_url: String,
    tenant: String,
    api_key: Option<String>,
}

impl RushClient {
    pub fn new(config: &Config) -> Result<Self, reqwest::Error> {
        let mut http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("rush-cli/", env!("CARGO_PKG_VERSION")));
        if Url::parse(&config.url).is_ok_and(|url| crate::config::is_loopback_host(&url)) {
            http = http.no_proxy();
        }
        Ok(Self {
            http: http.build()?,
            base_url: config.url.clone(),
            tenant: config.tenant.clone(),
            api_key: config.api_key.clone(),
        })
    }

    pub async fn fetch(&self, spec: &QuerySpec) -> Result<Vec<TailRecord>, ApiError> {
        let now = Timestamp::now();
        let window =
            SignedDuration::try_from(spec.window).unwrap_or(SignedDuration::from_secs(300));
        let from = now.checked_sub(window).unwrap_or(Timestamp::MIN);
        let time_range = json!({
            "from": format!("{from:.3}"),
            "to": format!("{now:.3}"),
        });
        let search = (!spec.search.trim().is_empty()).then(|| spec.search.trim());

        match spec.signal {
            Signal::Logs => {
                let body = json!({
                    "time_range": time_range,
                    "filters": spec.filters,
                    "limit": spec.limit,
                    "offset": 0,
                    "search": search,
                    "slim": true,
                });
                let response: LogResponse = self.post("/api/v1/logs", &body).await?;
                Ok(response.rows.into_iter().map(Into::into).collect())
            }
            Signal::Apm => {
                let body = json!({
                    "time_range": time_range,
                    "filters": spec.filters,
                    "group_by": [],
                    "aggregation": "count",
                    "limit": spec.limit,
                    "offset": 0,
                    "search": search,
                    "columns": "list",
                });
                let response: SpanResponse = self.post("/api/v1/query", &body).await?;
                Ok(response.rows.into_iter().map(Into::into).collect())
            }
        }
    }

    async fn post<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, ApiError> {
        let unified = crate::query_contract::adapt(path, body);
        let mut request = self
            .http
            .post(format!(
                "{}{}",
                self.base_url,
                if unified.is_some() {
                    crate::query_contract::ENDPOINT
                } else {
                    path
                }
            ))
            .header("X-Rush-Tenant", &self.tenant)
            .json(unified.as_ref().unwrap_or(body));
        if let Some(key) = self.api_key.as_deref() {
            request = request.bearer_auth(key);
        }
        let response = request.send().await?;
        let status = response.status();
        if status.is_redirection() {
            return Err(ApiError::Redirect { status });
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(ApiError::Unauthorized);
        }
        if status == StatusCode::FORBIDDEN {
            return Err(ApiError::Forbidden);
        }
        if !status.is_success() {
            // Error bodies are attacker-influenced too, so they get the same cap.
            let message = read_body_capped(response, MAX_RESPONSE_BYTES)
                .await
                .ok()
                .and_then(|body| String::from_utf8(body).ok())
                .unwrap_or_else(|| "request failed".to_string());
            let message = serde_json::from_str::<serde_json::Value>(&message)
                .ok()
                .and_then(|value| {
                    value
                        .pointer("/error/message")
                        .or_else(|| value.get("message"))?
                        .as_str()
                        .map(str::to_string)
                })
                .map(|text| sanitise_server_text(&text))
                // An all-control-character message sanitises to nothing, so
                // fall back rather than printing an empty reason.
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| format!("request failed ({status})"));
            return Err(ApiError::Response { status, message });
        }
        let body = read_body_capped(response, MAX_RESPONSE_BYTES).await?;
        (if let Some(request) = unified {
            crate::query_contract::decode(&body, &request)
        } else {
            serde_json::from_slice(&body)
        })
        .map_err(|error| ApiError::Response {
            status,
            message: format!("could not parse the response: {error}"),
        })
    }
}

#[derive(Debug, Deserialize)]
struct LogResponse {
    rows: Vec<LogRow>,
}

#[derive(Debug, Deserialize)]
struct LogRow {
    #[serde(rename = "Timestamp")]
    timestamp: i64,
    #[serde(rename = "TraceId", default)]
    trace_id: String,
    #[serde(rename = "SpanId", default)]
    span_id: String,
    #[serde(rename = "SeverityText", default)]
    severity_text: String,
    #[serde(rename = "ServiceName", default)]
    service_name: String,
    #[serde(rename = "Body", default)]
    body: String,
}

impl From<LogRow> for TailRecord {
    fn from(row: LogRow) -> Self {
        Self {
            signal: Signal::Logs,
            timestamp_ns: row.timestamp,
            service: row.service_name,
            level: row.severity_text.to_lowercase(),
            summary: row.body,
            trace_id: row.trace_id,
            span_id: row.span_id,
            duration_ns: None,
            http_method: None,
            http_path: None,
            http_status_code: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct SpanResponse {
    rows: Vec<SpanRow>,
}

#[derive(Debug, Deserialize)]
struct SpanRow {
    timestamp: i64,
    #[serde(default)]
    service_name: String,
    #[serde(default)]
    span_name: String,
    #[serde(default)]
    http_method: String,
    #[serde(default)]
    http_path: String,
    #[serde(default)]
    http_status_code: u16,
    #[serde(default)]
    duration_ns: u64,
    #[serde(default)]
    status: String,
    #[serde(default)]
    trace_id: String,
    #[serde(default)]
    span_id: String,
}

impl From<SpanRow> for TailRecord {
    fn from(row: SpanRow) -> Self {
        let summary = match (row.http_method.is_empty(), row.http_path.is_empty()) {
            (false, false) => format!("{} {}", row.http_method, row.http_path),
            _ => row.span_name,
        };
        let level = if row.http_status_code >= 500 || row.status.eq_ignore_ascii_case("error") {
            "error".to_string()
        } else if row.http_status_code >= 400 {
            "warn".to_string()
        } else {
            row.status.to_lowercase()
        };
        Self {
            signal: Signal::Apm,
            timestamp_ns: row.timestamp,
            service: row.service_name,
            level,
            summary,
            trace_id: row.trace_id,
            span_id: row.span_id,
            duration_ns: Some(row.duration_ns),
            http_method: (!row.http_method.is_empty()).then_some(row.http_method),
            http_path: (!row.http_path.is_empty()).then_some(row.http_path),
            http_status_code: (row.http_status_code > 0).then_some(row.http_status_code),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use httpmock::{Method::POST, MockServer};

    use crate::{
        config::Config,
        model::{Filter, QuerySpec, Signal},
    };

    use super::*;

    fn config(server: &MockServer) -> Config {
        Config {
            url: server.base_url(),
            web_url: "http://localhost:5173".into(),
            tenant: "default".into(),
            api_key: Some("test-key".into()),
            poll_interval_ms: 1000,
            window_seconds: 300,
            buffer_size: 5000,
        }
    }

    #[tokio::test]
    async fn redirects_never_forward_credentials_tenant_or_query() {
        for status in [301, 302, 303, 307, 308] {
            for same_origin in [false, true] {
                let source = MockServer::start();
                let other_origin = MockServer::start();
                let destination = if same_origin { &source } else { &other_origin };
                let capture = destination.mock(|when, then| {
                    when.path("/capture");
                    then.status(200).json_body(json!({ "rows": [] }));
                });
                let redirect = source.mock(|when, then| {
                    when.method(POST)
                        .path("/api/v1/query/execute")
                        .header("authorization", "Bearer test-key")
                        .header("x-rush-tenant", "default")
                        .body_includes("private-query");
                    then.status(status)
                        .header("location", destination.url("/capture"));
                });
                let spec = QuerySpec {
                    signal: Signal::Logs,
                    search: "private-query".into(),
                    filters: vec![],
                    window: Duration::from_secs(60),
                    limit: 1,
                };
                let error = RushClient::new(&config(&source))
                    .unwrap()
                    .fetch(&spec)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(error, ApiError::Redirect { status: actual } if actual.as_u16() == status)
                );
                assert!(error.to_string().contains("final API URL"));
                redirect.assert();
                capture.assert_calls(0);
            }
        }
    }

    #[test]
    fn sanitiser_strips_escape_sequences() {
        // The whole point: ESC must not survive to reach a terminal.
        let evil = "\u{1b}[2J\u{1b}[31mowned\u{1b}[0m";
        let clean = sanitise_server_text(evil);
        assert!(!clean.contains('\u{1b}'), "ESC survived: {clean:?}");
        assert_eq!(clean, "[2J[31mowned[0m");
    }

    #[test]
    fn sanitiser_collapses_forged_lines() {
        // Newlines would let one error body forge extra output lines.
        let clean = sanitise_server_text("real error\nrush: fake line\r\nanother");
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
    }

    #[test]
    fn sanitiser_strips_bidi_overrides() {
        // Trojan Source: reorders displayed text away from its bytes.
        let clean = sanitise_server_text("safe\u{202e}reversed\u{2069}");
        assert!(!clean.contains('\u{202e}'), "bidi override survived");
        assert!(!clean.contains('\u{2069}'));
        assert_eq!(clean, "safereversed");
    }

    #[test]
    fn sanitiser_keeps_ordinary_text_intact() {
        // Must not mangle legitimate messages, including non-ASCII.
        for text in [
            "tenant not found",
            "quota exceeded (limit 1000)",
            "café über 日本語",
        ] {
            assert_eq!(sanitise_server_text(text), text);
        }
    }

    #[test]
    fn sanitiser_caps_absurdly_long_messages() {
        let clean = sanitise_server_text(&"a".repeat(10_000));
        assert_eq!(clean.chars().count(), MAX_SERVER_MESSAGE_CHARS + 1);
        assert!(clean.ends_with('…'));
    }

    #[test]
    fn sanitiser_returns_empty_for_control_only_input() {
        // The caller falls back to a generic reason rather than printing nothing.
        assert!(sanitise_server_text("\u{1b}\u{7f}\u{0}").is_empty());
    }

    #[tokio::test]
    async fn escape_sequences_in_a_server_error_never_reach_the_caller() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/api/v1/query/execute");
            then.status(500).json_body(json!({
                "error": {"code":"internal_error", "message": "\u{1b}[2Jboom\nrush: forged line", "request_id":"test"}
            }));
        });
        let spec = QuerySpec {
            signal: Signal::Logs,
            search: String::new(),
            filters: vec![],
            window: Duration::from_secs(60),
            limit: 100,
        };

        let error = RushClient::new(&config(&server))
            .unwrap()
            .fetch(&spec)
            .await
            .unwrap_err();

        let rendered = error.to_string();
        assert!(
            !rendered.contains('\u{1b}'),
            "ESC reached the caller: {rendered:?}"
        );
        assert!(
            !rendered.contains('\n'),
            "newline reached the caller: {rendered:?}"
        );
        assert!(
            rendered.contains("boom"),
            "the real message should survive: {rendered}"
        );
    }

    #[tokio::test]
    async fn body_within_the_cap_is_read_in_full() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/echo");
            then.status(200).body("x".repeat(512));
        });
        let response = reqwest::Client::new()
            .post(server.url("/echo"))
            .send()
            .await
            .expect("request should reach the mock server");
        let body = read_body_capped(response, 1024)
            .await
            .expect("a body under the cap must be accepted");
        assert_eq!(body.len(), 512);
    }

    #[tokio::test]
    async fn body_over_the_cap_is_refused() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/flood");
            then.status(200).body("x".repeat(4096));
        });
        let response = reqwest::Client::new()
            .post(server.url("/flood"))
            .send()
            .await
            .expect("request should reach the mock server");
        let error = read_body_capped(response, 256)
            .await
            .expect_err("a body over the cap must be refused");
        assert!(
            matches!(error, ApiError::ResponseTooLarge { max: 256 }),
            "expected ResponseTooLarge, got {error:?}"
        );
        // The message must be actionable without leaking the body back.
        let text = error.to_string();
        assert!(text.contains("256"), "error should state the cap: {text}");
        assert!(
            !text.contains("xxxx"),
            "error must not echo the body: {text}"
        );
    }

    #[tokio::test]
    async fn a_body_exactly_at_the_cap_is_accepted() {
        // Guards an off-by-one at the boundary.
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/exact");
            then.status(200).body("x".repeat(100));
        });
        let response = reqwest::Client::new()
            .post(server.url("/exact"))
            .send()
            .await
            .expect("request should reach the mock server");
        let body = read_body_capped(response, 100)
            .await
            .expect("a body exactly at the cap must be accepted");
        assert_eq!(body.len(), 100);
    }

    #[tokio::test]
    async fn log_query_uses_auth_tenant_search_and_slim_rows() {
        let server = MockServer::start();
        let request = server.mock(|when, then| {
            when.method(POST)
                .path("/api/v1/query/execute")
                .header("authorization", "Bearer test-key")
                .header("x-rush-tenant", "default")
                .body_includes("\"search\":\"panic\"")
                .body_includes("\"slim\":true");
            then.status(200).json_body(
                json!({"version":"v1","signal":"logs","operation":"search","data":{
                    "rows": [{
                        "Timestamp": 1_700_000_000_000_000_000_i64,
                        "TraceId": "trace-1",
                        "SpanId": "span-1",
                        "SeverityText": "ERROR",
                        "SeverityNumber": 17,
                        "ServiceName": "gateway",
                        "Body": "panic in request",
                        "TimestampNs": "1700000000000000000",
                        "BlockNumber": "1",
                        "BlockOffset": "2",
                        "BodyHash": "3"
                    }],
                    "total": 1
                }}),
            );
        });
        let spec = QuerySpec {
            signal: Signal::Logs,
            search: "panic".into(),
            filters: vec![],
            window: Duration::from_secs(60),
            limit: 100,
        };

        let rows = RushClient::new(&config(&server))
            .unwrap()
            .fetch(&spec)
            .await
            .unwrap();

        request.assert();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].service, "gateway");
        assert_eq!(rows[0].level, "error");
    }

    #[tokio::test]
    async fn apm_query_sends_structured_filters_and_list_projection() {
        let server = MockServer::start();
        let request = server.mock(|when, then| {
            when.method(POST)
                .path("/api/v1/query/execute")
                .body_includes("\"columns\":\"list\"")
                .body_includes("\"field\":\"service_name\"");
            then.status(200).json_body(
                json!({"version":"v1","signal":"spans","operation":"search","data":{
                    "rows": [{
                        "timestamp": 1_700_000_000_000_000_000_i64,
                        "service_name": "articles",
                        "span_name": "GET /articles",
                        "http_method": "GET",
                        "http_path": "/articles",
                        "http_status_code": 200,
                        "duration_ns": 25_000_000,
                        "status": "ok",
                        "trace_id": "trace-2",
                        "span_id": "span-2"
                    }],
                    "total": 1
                }}),
            );
        });
        let spec = QuerySpec {
            signal: Signal::Apm,
            search: String::new(),
            filters: vec!["service_name=articles".parse::<Filter>().unwrap()],
            window: Duration::from_secs(60),
            limit: 100,
        };

        let rows = RushClient::new(&config(&server))
            .unwrap()
            .fetch(&spec)
            .await
            .unwrap();

        request.assert();
        assert_eq!(rows[0].signal, Signal::Apm);
        assert_eq!(rows[0].summary, "GET /articles");
        assert_eq!(rows[0].duration_ns, Some(25_000_000));
    }

    #[tokio::test]
    async fn maps_unauthorized_responses_to_actionable_error() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/api/v1/query/execute");
            then.status(401);
        });
        let spec = QuerySpec {
            signal: Signal::Logs,
            search: String::new(),
            filters: vec![],
            window: Duration::from_secs(60),
            limit: 100,
        };

        let error = RushClient::new(&config(&server))
            .unwrap()
            .fetch(&spec)
            .await
            .unwrap_err();

        assert!(matches!(error, ApiError::Unauthorized));
        assert!(error.to_string().contains("RUSH_API_KEY"));
    }
}
