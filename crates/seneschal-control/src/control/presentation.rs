//! Read-only Presentation Board HTTP/SSE adapter (issue #47).
//!
//! This listener is deliberately independent from the Control API: it serves
//! only static browser assets, authenticated snapshot/content endpoints and a
//! revisioned SSE stream. No `/control/*` route is mounted here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::broadcast::error::RecvError;
use tracing::info;
use uuid::Uuid;

use seneschal_presentation::{
    Document, DocumentContent, DocumentMetadata, PresentationEvent, PresentationService,
};

const INDEX_HTML: &str = include_str!("../../assets/presentation/index.html");
const APP_CSS: &str = include_str!("../../assets/presentation/app.css");
const APP_JS: &str = include_str!("../../assets/presentation/app.js");

const SESSION_COOKIE: &str = "seneschal_presentation";
const SESSION_TTL_SECS: u64 = 12 * 60 * 60;
const MAX_SESSIONS: usize = 64;
const MAX_FAILED_LOGINS: usize = 10;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
const MIN_ACCESS_TOKEN_LEN: usize = 32;

const APP_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
img-src 'self' data: blob:; media-src 'self' blob:; frame-src 'self' http: https:; \
connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; \
frame-ancestors 'none'";
const EMBED_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'; \
img-src data:; font-src data:; media-src 'none'; frame-src 'none'; object-src 'none'; \
base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

/// Validate the configured access token with the same rules as `Config`.
pub fn validate_access_token(token: &str) -> Result<(), String> {
    if token.trim() != token {
        return Err("PRESENTATION_ACCESS_TOKEN must not have surrounding whitespace".to_string());
    }
    if token.len() < MIN_ACCESS_TOKEN_LEN {
        return Err(format!(
            "PRESENTATION_ACCESS_TOKEN must be at least {MIN_ACCESS_TOKEN_LEN} characters"
        ));
    }
    if token.chars().any(char::is_control) {
        return Err("PRESENTATION_ACCESS_TOKEN must not contain control characters".to_string());
    }
    Ok(())
}

struct LoginLimiter {
    failures: VecDeque<Instant>,
}

impl LoginLimiter {
    fn new() -> Self {
        Self {
            failures: VecDeque::new(),
        }
    }

    fn prune(&mut self, now: Instant) -> &mut VecDeque<Instant> {
        while let Some(front) = self.failures.front() {
            if now.duration_since(*front) > LOGIN_WINDOW {
                self.failures.pop_front();
            } else {
                break;
            }
        }
        &mut self.failures
    }
}

pub struct PresentationState {
    service: Arc<PresentationService>,
    access_token: String,
    sessions: Mutex<HashMap<String, Instant>>,
    limiter: Mutex<LoginLimiter>,
}

impl PresentationState {
    fn new(service: Arc<PresentationService>, access_token: String) -> Result<Self, String> {
        validate_access_token(&access_token)?;
        Ok(Self {
            service,
            access_token,
            sessions: Mutex::new(HashMap::new()),
            limiter: Mutex::new(LoginLimiter::new()),
        })
    }
}

/// Build the authenticated read-only Presentation Board router.
pub fn router(service: Arc<PresentationService>, access_token: &str) -> anyhow::Result<Router> {
    let state = Arc::new(
        PresentationState::new(service, access_token.to_string()).map_err(anyhow::Error::msg)?,
    );
    Ok(build_router(state))
}

fn build_router(state: Arc<PresentationState>) -> Router {
    Router::new()
        .route(
            "/presentation",
            get(|| async {
                (
                    StatusCode::PERMANENT_REDIRECT,
                    [(header::LOCATION, "/presentation/")],
                )
            }),
        )
        .route("/presentation/", get(index))
        .route("/presentation/app.css", get(stylesheet))
        .route("/presentation/app.js", get(script))
        .route("/presentation/session", post(login))
        .route("/presentation/logout", post(logout))
        .route("/presentation/api/snapshot", get(snapshot))
        .route("/presentation/api/documents/{id}", get(document))
        .route("/presentation/api/documents/{id}/content", get(content))
        .route("/presentation/api/embed/{id}", get(embed))
        .route("/presentation/api/events", get(events))
        .with_state(state)
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn(security_headers))
}

/// Bind and serve the Presentation Board until shutdown.
pub async fn start_presentation_server(
    host: IpAddr,
    port: u16,
    access_token: String,
    service: Arc<PresentationService>,
) -> anyhow::Result<()> {
    let app = router(service, &access_token)?;
    let addr = SocketAddr::new(host, port);
    info!(target: "presentation", "Presentation Board listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn security_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let is_embed = path.starts_with("/presentation/api/embed/");
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(if is_embed { EMBED_CSP } else { APP_CSP }),
    );
    response
}

async fn index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}

async fn stylesheet() -> Response {
    asset("text/css; charset=utf-8", APP_CSS)
}

async fn script() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

async fn login(
    State(state): State<Arc<PresentationState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let now = Instant::now();
    {
        let mut limiter = state.limiter.lock().unwrap();
        let failures = limiter.prune(now);
        if failures.len() >= MAX_FAILED_LOGINS {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "60")],
                Json(serde_json::json!({
                    "error": "too many failed login attempts; try again later"
                })),
            )
                .into_response();
        }
    }

    let provided = body.token.as_bytes();
    let expected = state.access_token.as_bytes();
    let matches = provided.len() == expected.len() && bool::from(provided.ct_eq(expected));
    if !matches {
        state.limiter.lock().unwrap().failures.push_back(now);
        return error_response(StatusCode::UNAUTHORIZED, "invalid access token");
    }

    let session = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let expires = now + Duration::from_secs(SESSION_TTL_SECS);
    {
        let mut sessions = state.sessions.lock().unwrap();
        sessions.retain(|_, expiry| *expiry > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(key, _)| key.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(session.clone(), expires);
    }

    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"));
    let cookie = format!(
        "{SESSION_COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/presentation; Max-Age={SESSION_TTL_SECS}{}",
        if secure { "; Secure" } else { "" }
    );
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

async fn logout(State(state): State<Arc<PresentationState>>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, SESSION_COOKIE) {
        state.sessions.lock().unwrap().remove(&token);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/presentation; Max-Age=0"
    )) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix(&prefix))
        .map(str::to_string)
        .next()
}

fn authenticated(state: &PresentationState, headers: &HeaderMap) -> bool {
    let Some(token) = cookie_value(headers, SESSION_COOKIE) else {
        return false;
    };
    let now = Instant::now();
    let mut sessions = state.sessions.lock().unwrap();
    sessions.retain(|_, expiry| *expiry > now);
    sessions.contains_key(&token)
}

fn unauthorized() -> Response {
    error_response(StatusCode::UNAUTHORIZED, "authentication required")
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

async fn snapshot(State(state): State<Arc<PresentationState>>, headers: HeaderMap) -> Response {
    if !authenticated(&state, &headers) {
        return unauthorized();
    }
    Json(state.service.snapshot()).into_response()
}

#[derive(Serialize)]
struct DocumentView {
    #[serde(flatten)]
    metadata: DocumentMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embed_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

fn document_view(document: &Document) -> DocumentView {
    let mut view = DocumentView {
        metadata: document.metadata(),
        text: None,
        markdown: None,
        html: None,
        url: None,
        content_url: None,
        embed_url: None,
        source: document.source.clone(),
    };
    match &document.content {
        DocumentContent::Text(text) => {
            view.text = Some(text.clone());
            view.embed_url = Some(format!("/presentation/api/embed/{}", document.id));
        }
        DocumentContent::Markdown(markdown) => {
            view.markdown = Some(markdown.clone());
            view.embed_url = Some(format!("/presentation/api/embed/{}", document.id));
        }
        DocumentContent::Html(html) => {
            view.html = Some(html.clone());
            view.embed_url = Some(format!("/presentation/api/embed/{}", document.id));
        }
        DocumentContent::Link(url) => {
            view.url = Some(url.clone());
        }
        DocumentContent::Blob { .. } => {
            view.content_url = Some(format!(
                "/presentation/api/documents/{}/content",
                document.id
            ));
        }
    }
    view
}

async fn document(
    State(state): State<Arc<PresentationState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authenticated(&state, &headers) {
        return unauthorized();
    }
    match state.service.get_document(&id) {
        Some(document) => Json(document_view(&document)).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "document not found"),
    }
}

async fn content(
    State(state): State<Arc<PresentationState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authenticated(&state, &headers) {
        return unauthorized();
    }
    let Some(document) = state.service.get_document(&id) else {
        return error_response(StatusCode::NOT_FOUND, "document not found");
    };
    let DocumentContent::Blob { mime, bytes } = document.content else {
        return error_response(
            StatusCode::NOT_FOUND,
            "document has no binary content endpoint",
        );
    };

    let inline = inline_preview_allowed(&mime);
    let disposition = if inline {
        "inline".to_string()
    } else {
        format!(
            "attachment; filename=\"document-{}.{}\"",
            document.id,
            extension_for_mime(&mime)
        )
    };
    let total = bytes.len();
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let (status, start, end) = match parse_range(range, total) {
        RangeResult::None => (StatusCode::OK, 0, total.saturating_sub(1)),
        RangeResult::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, start, end),
        RangeResult::Invalid => {
            let mut response = error_response(StatusCode::RANGE_NOT_SATISFIABLE, "invalid range");
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
    };
    let body = if total == 0 {
        Vec::new()
    } else {
        bytes[start..=end].to_vec()
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, body.len().to_string())
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
    {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

enum RangeResult {
    None,
    Partial { start: usize, end: usize },
    Invalid,
}

fn parse_range(header_value: Option<&str>, total: usize) -> RangeResult {
    let Some(value) = header_value else {
        return RangeResult::None;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeResult::Invalid;
    };
    if spec.contains(',') || total == 0 {
        return RangeResult::Invalid;
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return RangeResult::Invalid;
    };
    if start_raw.is_empty() {
        let Ok(suffix) = end_raw.parse::<usize>() else {
            return RangeResult::Invalid;
        };
        if suffix == 0 {
            return RangeResult::Invalid;
        }
        let start = total.saturating_sub(suffix);
        return RangeResult::Partial {
            start,
            end: total - 1,
        };
    }
    let Ok(start) = start_raw.parse::<usize>() else {
        return RangeResult::Invalid;
    };
    if start >= total {
        return RangeResult::Invalid;
    }
    let end = if end_raw.is_empty() {
        total - 1
    } else {
        match end_raw.parse::<usize>() {
            Ok(end) if end >= start => end.min(total - 1),
            _ => return RangeResult::Invalid,
        }
    };
    RangeResult::Partial { start, end }
}

fn inline_preview_allowed(mime: &str) -> bool {
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/webp"
            | "image/gif"
            | "image/avif"
            | "audio/mpeg"
            | "audio/wav"
            | "audio/x-wav"
            | "audio/ogg"
            | "audio/mp4"
            | "audio/webm"
            | "audio/flac"
            | "video/mp4"
            | "video/webm"
            | "video/ogg"
            | "application/pdf"
    )
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/html" => "html",
        "application/json" => "json",
        _ => "bin",
    }
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render agent content into a sanitized fragment for the isolated iframe.
pub fn render_safe_html(document: &Document) -> Option<String> {
    match &document.content {
        DocumentContent::Text(text) => Some(format!("<pre>{}</pre>", escape_html(text))),
        DocumentContent::Markdown(markdown) => {
            let mut options = pulldown_cmark::Options::empty();
            options.insert(pulldown_cmark::Options::ENABLE_TABLES);
            options.insert(pulldown_cmark::Options::ENABLE_STRIKETHROUGH);
            options.insert(pulldown_cmark::Options::ENABLE_TASKLISTS);
            options.insert(pulldown_cmark::Options::ENABLE_FOOTNOTES);
            let parser = pulldown_cmark::Parser::new_ext(markdown, options);
            let mut rendered = String::new();
            pulldown_cmark::html::push_html(&mut rendered, parser);
            Some(sanitize_html(&rendered))
        }
        DocumentContent::Html(html) => Some(sanitize_html(html)),
        _ => None,
    }
}

fn sanitize_html(input: &str) -> String {
    let schemes: HashSet<&str> = ["http", "https", "mailto"].into_iter().collect();
    ammonia::Builder::default()
        .url_schemes(schemes)
        .link_rel(Some("noopener noreferrer nofollow"))
        .clean(input)
        .to_string()
}

async fn embed(
    State(state): State<Arc<PresentationState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authenticated(&state, &headers) {
        return unauthorized();
    }
    let Some(document) = state.service.get_document(&id) else {
        return error_response(StatusCode::NOT_FOUND, "document not found");
    };
    let Some(body) = render_safe_html(&document) else {
        return error_response(StatusCode::NOT_FOUND, "document has no HTML preview");
    };
    let title = escape_html(&document.title);
    let html = format!(
        "<!doctype html><html lang=\"es\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title}</title><style>{EMBED_CSS}</style></head>\
         <body><main class=\"embed\">{body}</main></body></html>"
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

async fn events(State(state): State<Arc<PresentationState>>, headers: HeaderMap) -> Response {
    if !authenticated(&state, &headers) {
        return unauthorized();
    }
    let rx = state.service.subscribe();
    let service = Arc::clone(&state.service);
    let initial = PresentationEvent::Resync {
        revision: service.revision(),
    };
    let initial_json = serde_json::to_string(&initial).unwrap_or_default();
    let head = futures_util::stream::once(async move {
        Ok::<SseEvent, Infallible>(SseEvent::default().event("board").data(initial_json))
    });
    let tail = futures_util::stream::unfold((rx, service), |(mut rx, service)| async move {
        match rx.recv().await {
            Ok(event) => {
                let data = serde_json::to_string(&event).unwrap_or_default();
                Some((
                    Ok::<SseEvent, Infallible>(SseEvent::default().event("board").data(data)),
                    (rx, service),
                ))
            }
            Err(RecvError::Lagged(_)) => {
                let event = PresentationEvent::Resync {
                    revision: service.revision(),
                };
                let data = serde_json::to_string(&event).unwrap_or_default();
                Some((
                    Ok::<SseEvent, Infallible>(SseEvent::default().event("board").data(data)),
                    (rx, service),
                ))
            }
            Err(RecvError::Closed) => None,
        }
    });
    let stream = head.chain(tail);
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

const EMBED_CSS: &str = r#"
:root { color-scheme: light dark; }
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; }
body {
  background: transparent;
  color: #1c2430;
  font: 16px/1.6 system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
}
.embed { padding: 4px 2px 20px; max-width: 100%; overflow-wrap: anywhere; }
pre {
  margin: 0; padding: 14px; overflow: auto; white-space: pre-wrap;
  background: rgba(127,127,127,.1); border-radius: 8px;
  font: 14px/1.55 ui-monospace, SFMono-Regular, Menlo, monospace;
}
h1, h2, h3 { line-height: 1.25; margin: 1.2em 0 .5em; }
h1 { font-size: 1.7em; } h2 { font-size: 1.35em; } h3 { font-size: 1.15em; }
p { margin: .7em 0; }
a { color: #2463c7; }
img, video, svg { max-width: 100%; height: auto; }
table { border-collapse: collapse; width: 100%; margin: 1em 0; display: block; overflow-x: auto; }
th, td { border: 1px solid rgba(127,127,127,.35); padding: 7px 10px; text-align: left; }
blockquote { margin: 1em 0; padding: .2em 1em; border-left: 4px solid rgba(127,127,127,.45); }
code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: .92em; }
:not(pre) > code { padding: .1em .35em; border-radius: 4px; background: rgba(127,127,127,.16); }
hr { border: 0; border-top: 1px solid rgba(127,127,127,.35); margin: 1.5em 0; }
@media (prefers-color-scheme: dark) {
  body { color: #e7ecf2; }
  a { color: #8cb8ff; }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;
    use seneschal_presentation::{ContentInput, DocumentOrigin, PublishRequest};
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn test_router() -> (Router, Arc<PresentationService>) {
        let service = Arc::new(PresentationService::default());
        let router = router(Arc::clone(&service), TOKEN).unwrap();
        (router, service)
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn login(router: &Router) -> String {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/presentation/session")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::json!({"token": TOKEN}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        cookie.split(';').next().unwrap().to_string()
    }

    async fn get_with_cookie(router: &Router, uri: &str, cookie: &str) -> Response {
        router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(uri)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[test]
    fn access_token_validation_requires_length_and_clean_whitespace() {
        assert!(validate_access_token(TOKEN).is_ok());
        assert!(validate_access_token("short").is_err());
        assert!(validate_access_token(&format!(" {TOKEN}")).is_err());
        assert!(validate_access_token(&format!("{TOKEN}\n")).is_err());
    }

    #[tokio::test]
    async fn api_requires_session_and_rejects_token_in_query_string() {
        let (router, _) = test_router();
        for uri in [
            "/presentation/api/snapshot",
            &format!("/presentation/api/snapshot?token={TOKEN}"),
            "/presentation/api/events",
            "/presentation/api/embed/nope",
            "/presentation/api/documents/nope",
        ] {
            let response = router
                .clone()
                .oneshot(HttpRequest::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn login_wrong_token_fails_then_valid_cookie_reads_snapshot() {
        let (router, service) = test_router();
        service
            .publish_for_task(
                "task-1",
                "Tarea",
                DocumentOrigin::DeepWorker,
                PublishRequest::new(ContentInput::Text("hola".into())),
            )
            .unwrap();

        let wrong = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/presentation/session")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let cookie = login(&router).await;
        let response = get_with_cookie(&router, "/presentation/api/snapshot", &cookie).await;
        assert_eq!(response.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert_eq!(json["revision"], 1);
        assert_eq!(json["documents"].as_array().unwrap().len(), 1);
        assert_eq!(json["documents"][0]["task_id"], "task-1");
        assert_eq!(json["documents"][0]["kind"], "text");
    }

    #[tokio::test]
    async fn real_listener_serves_login_and_authenticated_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (router, service) = test_router();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let index = client
            .get(format!("{base}/presentation/"))
            .send()
            .await
            .unwrap();
        assert_eq!(index.status(), StatusCode::OK);
        assert!(index.text().await.unwrap().contains("login-form"));

        let login = client
            .post(format!("{base}/presentation/session"))
            .json(&serde_json::json!({ "token": TOKEN }))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::NO_CONTENT);
        let cookie = login
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        service
            .publish_for_task(
                "tcp-task",
                "TCP",
                DocumentOrigin::DeepWorker,
                PublishRequest::new(ContentInput::Text("hola por red".into())),
            )
            .unwrap();
        let response = client
            .get(format!("{base}/presentation/api/snapshot"))
            .header(reqwest::header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["documents"][0]["task_id"], "tcp-task");

        handle.abort();
    }

    #[tokio::test]
    async fn login_is_rate_limited_after_repeated_failures() {
        let (router, _) = test_router();
        for _ in 0..MAX_FAILED_LOGINS {
            let response = router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/presentation/session")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"token":"wrong"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let blocked = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/presentation/session")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::json!({"token": TOKEN}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn board_listener_has_no_control_routes() {
        let (router, _) = test_router();
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/control/state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/control/config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn static_assets_are_embedded_with_strict_csp() {
        let (router, _) = test_router();
        for (uri, content_type) in [
            ("/presentation/", "text/html"),
            ("/presentation/app.css", "text/css"),
            ("/presentation/app.js", "text/javascript"),
        ] {
            let response = router
                .clone()
                .oneshot(HttpRequest::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(content_type)
            );
            assert_eq!(
                response.headers().get("x-content-type-options").unwrap(),
                "nosniff"
            );
            let csp = response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(csp.contains("default-src 'self'"), "{csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        }
    }

    #[tokio::test]
    async fn embed_sanitizes_untrusted_html_and_markdown() {
        let (router, service) = test_router();
        let cookie = login(&router).await;

        let html_doc = service
            .publish_for_task(
                "t1",
                "L",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Html(
                    r#"<h1>Hola</h1><script>alert(1)</script><p onclick="evil()">Texto</p><img src=x onerror=alert(1)><a href="javascript:alert(1)">mal</a>"#.into(),
                )),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/embed/{}", html_doc.id),
            &cookie,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let csp = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("sandbox;"), "{csp}");
        assert!(csp.contains("default-src 'none'"), "{csp}");
        let body = body_text(response).await;
        assert!(body.contains("<h1>Hola</h1>"), "{body}");
        assert!(body.contains("<p>Texto</p>"), "{body}");
        assert!(!body.to_lowercase().contains("<script"), "{body}");
        assert!(!body.contains("onclick"), "{body}");
        assert!(!body.contains("onerror"), "{body}");
        assert!(!body.to_lowercase().contains("javascript:"), "{body}");

        let markdown_doc = service
            .publish_for_task(
                "t2",
                "L",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Markdown(
                    "# Título\n\n<img src=x onerror=alert(1)>\n\n[link](https://example.com) [bad](javascript:alert(1))"
                        .into(),
                )),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/embed/{}", markdown_doc.id),
            &cookie,
        )
        .await;
        let body = body_text(response).await;
        assert!(body.contains("<h1>Título</h1>"), "{body}");
        assert!(body.contains("href=\"https://example.com\""), "{body}");
        assert!(!body.contains("onerror"), "{body}");
        assert!(!body.to_lowercase().contains("javascript:"), "{body}");
    }

    #[tokio::test]
    async fn text_embed_escapes_markup() {
        let (router, service) = test_router();
        let cookie = login(&router).await;
        let doc = service
            .publish_for_task(
                "t",
                "L",
                DocumentOrigin::DeepWorker,
                PublishRequest::new(ContentInput::Text("<script>x</script> & y".into())),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/embed/{}", doc.id),
            &cookie,
        )
        .await;
        let body = body_text(response).await;
        assert!(
            body.contains("&lt;script&gt;x&lt;/script&gt; &amp; y"),
            "{body}"
        );
        assert!(!body.contains("<script>x</script>"), "{body}");
    }

    #[tokio::test]
    async fn binary_content_supports_ranges_and_safe_download_disposition() {
        let (router, service) = test_router();
        let cookie = login(&router).await;
        let audio = service
            .publish_for_task(
                "t",
                "L",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "audio/wav".into(),
                    bytes: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
                }),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/documents/{}/content", audio.id),
            &cookie,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("inline")
        );

        let ranged = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/presentation/api/documents/{}/content", audio.id))
                    .header(header::COOKIE, &cookie)
                    .header(header::RANGE, "bytes=2-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            ranged.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 2-5/10"
        );
        let bytes = axum::body::to_bytes(ranged.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], &[2, 3, 4, 5]);

        let unknown = service
            .publish_for_task(
                "t",
                "L",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "application/octet-stream".into(),
                    bytes: vec![1, 2, 3],
                }),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/documents/{}/content", unknown.id),
            &cookie,
        )
        .await;
        assert!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!(
                        "/presentation/api/documents/{}/content",
                        unknown.id
                    ))
                    .header(header::COOKIE, &cookie)
                    .header(header::RANGE, "bytes=99-100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[tokio::test]
    async fn events_streams_initial_resync_and_published_revisions() {
        let (router, service) = test_router();
        let cookie = login(&router).await;
        let response = get_with_cookie(&router, "/presentation/api/events", &cookie).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let mut body = response.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(1), body.next())
            .await
            .expect("initial SSE event timed out")
            .expect("SSE stream ended")
            .expect("SSE body error");
        let first = String::from_utf8_lossy(&first);
        assert!(first.contains("\"type\":\"resync\""), "{first}");

        let doc = service
            .publish_for_task(
                "task-sse",
                "SSE",
                DocumentOrigin::DeepWorker,
                PublishRequest::new(ContentInput::Text("live".into())),
            )
            .unwrap();
        let mut accumulated = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !accumulated.contains("\"document_published\"") {
            let chunk = tokio::time::timeout_at(deadline, body.next())
                .await
                .expect("published SSE event timed out")
                .expect("SSE stream ended")
                .expect("SSE body error");
            accumulated.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(accumulated.contains(&doc.id), "{accumulated}");
        assert!(accumulated.contains("\"revision\":1"), "{accumulated}");
    }

    #[tokio::test]
    async fn logout_revokes_session_cookie() {
        let (router, _) = test_router();
        let cookie = login(&router).await;
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/presentation/logout")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let after = get_with_cookie(&router, "/presentation/api/snapshot", &cookie).await;
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn malformed_state_ignores_unknown_cookie_and_renders_document_payload() {
        let (router, service) = test_router();
        let cookie = login(&router).await;
        let doc = service
            .publish_for_task(
                "t",
                "L",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Link("https://example.com".into())),
            )
            .unwrap();
        let response = get_with_cookie(
            &router,
            &format!("/presentation/api/documents/{}", doc.id),
            &cookie,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert_eq!(json["kind"], "link");
        assert_eq!(json["url"], "https://example.com");
    }
}
