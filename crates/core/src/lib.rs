//! Transport-independent policy. Request and response bodies never enter this crate.
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use std::{borrow::Cow, collections::BTreeMap, fmt::Write, sync::LazyLock};
use url::Url;

const INDEX_HTML: &str = include_str!("docs/index.html");
const LLMS_TXT: &str = include_str!("docs/llms.txt");

pub const DEFAULT_UPSTREAM: &str = "https://api.openai.com";

struct Provider {
    name: &'static str,
    origin: Url,
    base_path: String,
    reference: &'static str,
}

static BUILTINS: LazyLock<BTreeMap<&str, Provider>> = LazyLock::new(|| {
    let mut providers = BTreeMap::new();
    for line in include_str!("../providers.tsv").lines().skip(1) {
        let mut fields = line.split('\t');
        let prefix = fields.next().expect("provider prefix");
        let name = fields.next().expect("provider name");
        let mut url =
            Url::parse(fields.next().expect("provider base URL")).expect("valid provider URL");
        let base_path = url.path().trim_end_matches('/').to_owned();
        url.set_path("/");
        let reference = fields.next().expect("provider documentation");
        assert!(
            providers
                .insert(
                    prefix,
                    Provider {
                        name,
                        origin: url,
                        base_path,
                        reference
                    }
                )
                .is_none()
        );
    }
    providers
});

#[derive(Clone)]
pub struct Config {
    overrides: BTreeMap<String, Url>,
}

fn origin(value: &str) -> Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "invalid upstream origin")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected an HTTP(S) origin without credentials, path, query or fragment");
    }
    Ok(url)
}

impl Config {
    pub fn new(openai: &str) -> Result<Self, &'static str> {
        Ok(Self {
            overrides: BTreeMap::from([("openai".into(), origin(openai)?)]),
        })
    }

    /// Operator-defined prefixes. Both OpenAI paths always use RILL_UPSTREAM.
    pub fn with_routes(mut self, routes: &str) -> Result<Self, &'static str> {
        if !routes.trim().is_empty() {
            for entry in routes.split(',') {
                let (name, value) = entry
                    .trim()
                    .split_once('=')
                    .ok_or("expected name=origin in RILL_ROUTES")?;
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    || matches!(name, "v1" | "openai" | "health" | "providers")
                {
                    return Err("invalid or reserved RILL_ROUTES prefix");
                }
                self.overrides
                    .insert(name.to_owned(), origin(value.trim())?);
            }
        }
        Ok(self)
    }

    fn directory(&self, public: &str) -> LocalResponse {
        let mut body = String::from("Provider | Client Base URL | Official reference\n\n");
        for (prefix, provider) in BUILTINS.iter() {
            writeln!(
                body,
                "{} | {public}/{prefix}{} | {}",
                provider.name, provider.base_path, provider.reference
            )
            .unwrap();
        }
        for prefix in self
            .overrides
            .keys()
            .filter(|k| !BUILTINS.contains_key(k.as_str()))
        {
            writeln!(body, "{prefix} | {public}/{prefix} | operator configured").unwrap();
        }
        typed(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            Cow::Owned(body),
        )
    }

    pub fn target(&self, uri: &Uri) -> Option<Url> {
        let incoming = uri.path().strip_prefix('/')?;
        let (name, rest) = incoming.split_once('/').unwrap_or((incoming, ""));
        let (provider, path) = if name == "v1" && uri.path().starts_with("/v1/") {
            ("openai", uri.path())
        } else {
            (name, rest)
        };
        let mut target = self
            .overrides
            .get(provider)
            .or_else(|| BUILTINS.get(provider).map(|p| &p.origin))?
            .clone();
        if path.contains('\\') || rest.starts_with('/') {
            return None;
        }
        target.set_path(path);
        // Reject URL normalization (including encoded dot segments) before forwarding.
        if target.path().strip_prefix('/') != Some(path.strip_prefix('/').unwrap_or(path)) {
            return None;
        }
        target.set_query(uri.query());
        Some(target)
    }
}

pub struct LocalResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Cow<'static, str>,
}

pub enum Decision {
    Local(LocalResponse),
    Forward { target: Url, headers: HeaderMap },
}

pub fn prepare(config: &Config, method: &Method, uri: &Uri, headers: &HeaderMap) -> Decision {
    if matches!(*method, Method::GET | Method::HEAD) {
        match uri.path() {
            "/providers" => return Decision::Local(config.directory(&public_origin(uri, headers))),
            "/health" => {
                return Decision::Local(local(
                    StatusCode::OK,
                    "{\"status\":\"ok\",\"service\":\"rill\"}",
                ));
            }
            // Self-describing deployment: people get a page, agents get plain text.
            "/" if wants_text(headers) => return Decision::Local(docs(LLMS_TXT, uri, headers)),
            "/" | "/index.html" => return Decision::Local(docs(INDEX_HTML, uri, headers)),
            "/llms.txt" => return Decision::Local(docs(LLMS_TXT, uri, headers)),
            _ => {}
        }
    }
    let Some(target) = config.target(uri) else {
        return Decision::Local(local(
            StatusCode::NOT_FOUND,
            "{\"error\":{\"message\":\"Unknown API route. Usage: GET /llms.txt\",\"type\":\"invalid_request_error\"}}",
        ));
    };
    if method == Method::OPTIONS {
        let mut response = local(StatusCode::NO_CONTENT, "");
        response.headers.insert(
            "access-control-allow-methods",
            HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        // No cookies / credentialed CORS: clients explicitly supply their API key.
        if let Some(value) = headers.get("access-control-request-headers") {
            response
                .headers
                .insert("access-control-allow-headers", value.clone());
        }
        response
            .headers
            .insert("access-control-max-age", HeaderValue::from_static("600"));
        return Decision::Local(response);
    }
    if !matches!(
        *method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return Decision::Local(local(
            StatusCode::METHOD_NOT_ALLOWED,
            "{\"error\":{\"message\":\"Method not allowed.\",\"type\":\"invalid_request_error\"}}",
        ));
    }
    // Only WebSocket is refused. Other Upgrade offers (such as curl's h2c) are
    // hop-by-hop, so they are stripped and the request is served as plain HTTP.
    let websocket = headers
        .get_all("upgrade")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if websocket {
        return Decision::Local(local(
            StatusCode::NOT_IMPLEMENTED,
            "{\"error\":{\"message\":\"Use HTTP/SSE; WebSocket forwarding is not supported.\",\"type\":\"unsupported_transport\"}}",
        ));
    }
    // Keep the original /v1 contract. Namespaced routes use native upstream authentication.
    if uri.path().starts_with("/v1/") {
        let authorized = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .is_some_and(|(scheme, key)| {
                scheme.eq_ignore_ascii_case("bearer")
                    && !key.is_empty()
                    && !key.contains(char::is_whitespace)
            });
        if !authorized {
            return Decision::Local(local(
                StatusCode::UNAUTHORIZED,
                "{\"error\":{\"message\":\"Supply your OpenAI API key as Authorization: Bearer <key>.\",\"type\":\"authentication_error\"}}",
            ));
        }
    }
    Decision::Forward {
        target,
        headers: upstream_headers(headers, uri.path().starts_with("/cloudflare/")),
    }
}

pub fn local(status: StatusCode, body: &'static str) -> LocalResponse {
    typed(
        status,
        "application/json; charset=utf-8",
        Cow::Borrowed(body),
    )
}

fn typed(status: StatusCode, content_type: &'static str, body: Cow<'static, str>) -> LocalResponse {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static(content_type));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response_headers_in_place(&mut headers);
    LocalResponse {
        status,
        headers,
        body,
    }
}

/// `curl`/agents asking for text (and not HTML) get llms.txt at `/`.
fn wants_text(headers: &HeaderMap) -> bool {
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    !accept.contains("text/html")
        && (accept.contains("text/markdown") || accept.contains("text/plain"))
}

fn docs(template: &'static str, uri: &Uri, headers: &HeaderMap) -> LocalResponse {
    let html = template.starts_with("<!doctype");
    let body = template.replace("{{ORIGIN}}", &public_origin(uri, headers));
    let mut response = typed(
        StatusCode::OK,
        if html {
            "text/html; charset=utf-8"
        } else {
            "text/plain; charset=utf-8"
        },
        Cow::Owned(body),
    );
    if html {
        // Only the page's own inline style/script; nothing loads from elsewhere.
        response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        );
    }
    response
}

/// The origin clients should use, as seen by this request. The host is reflected
/// into the docs, so anything outside a plain hostname[:port] is rejected.
pub fn public_origin(uri: &Uri, headers: &HeaderMap) -> String {
    let host = uri
        .authority()
        .map(|a| a.as_str().to_owned())
        .or_else(|| {
            headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if !valid {
        return "https://YOUR-RILL-HOST".into();
    }
    let forwarded = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    let scheme = match (uri.scheme_str(), forwarded.as_deref()) {
        (Some(s @ ("http" | "https")), _) => s,
        (_, Some(s @ ("http" | "https"))) => s,
        _ if host.starts_with("localhost")
            || host.starts_with("127.")
            || host.starts_with("[::1]") =>
        {
            "http"
        }
        _ => "https",
    };
    format!("{scheme}://{host}")
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let nominated: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(',').map(|s| s.trim().to_owned()))
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

pub fn request_headers(original: &HeaderMap) -> HeaderMap {
    upstream_headers(original, false)
}

fn upstream_headers(original: &HeaderMap, cloudflare_gateway: bool) -> HeaderMap {
    let mut headers = original.clone();
    strip_hop_headers(&mut headers);
    let remove: Vec<_> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            (name.starts_with("cf-") && !(cloudflare_gateway && name.starts_with("cf-aig-")))
                || name.starts_with("x-forwarded-")
                || matches!(
                    name,
                    "host" | "cookie" | "origin" | "referer" | "forwarded" | "x-real-ip"
                )
        })
        .cloned()
        .collect();
    for name in remove {
        headers.remove(name);
    }
    // Native and Worker transports both forward bytes without decompressing/re-encoding.
    headers.insert("accept-encoding", HeaderValue::from_static("identity"));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers
}

pub fn response_headers_in_place(headers: &mut HeaderMap) {
    strip_hop_headers(headers);
    if headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.starts_with("text/html")
                || v.starts_with("application/xhtml+xml")
                || v.starts_with("image/svg+xml")
        })
    {
        headers.append(
            "content-security-policy",
            HeaderValue::from_static("sandbox"),
        );
    }
    for name in [
        "set-cookie",
        "access-control-allow-credentials",
        "content-length",
    ] {
        headers.remove(name);
    }
    headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    headers.insert("access-control-expose-headers", HeaderValue::from_static("request-id, x-request-id, openai-processing-ms, openai-version, retry-after, x-ratelimit-limit-requests, x-ratelimit-remaining-requests, x-ratelimit-reset-requests, x-ratelimit-limit-tokens, x-ratelimit-remaining-tokens, x-ratelimit-reset-tokens"));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_cannot_be_changed_by_request() {
        let config = Config::new(DEFAULT_UPSTREAM).unwrap();
        for path in [
            "//evil.example/v1/models",
            "/v1/../admin",
            "/v1/%2e%2e/admin",
            "/other",
        ] {
            assert!(config.target(&path.parse().unwrap()).is_none(), "{path}");
        }
        let url = config
            .target(&"/v1/responses/r_1?after=4&stream=true".parse().unwrap())
            .unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.openai.com/v1/responses/r_1?after=4&stream=true"
        );
        assert!(Config::new("https://secret@example.com").is_err());
        assert!(Config::new("https://api.openai.com/v1").is_err());
    }

    #[test]
    fn named_routes_use_operator_origins() {
        let config = Config::new(DEFAULT_UPSTREAM)
            .unwrap()
            .with_routes("custom=https://example.org")
            .unwrap();
        for (prefix, provider) in BUILTINS.iter() {
            let path = format!("/{prefix}{}/test", provider.base_path);
            let url = config.target(&path.parse().unwrap()).unwrap();
            assert_eq!(url.origin(), provider.origin.origin(), "{prefix}");
            assert_eq!(url.path(), format!("{}/test", provider.base_path));
        }
        for (path, expected) in [
            ("/openai", "https://api.openai.com/"),
            (
                "/anthropic/v1/messages",
                "https://api.anthropic.com/v1/messages",
            ),
            (
                "/gemini/upload/v1beta/files",
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
            ),
            ("/custom/api/raw", "https://example.org/api/raw"),
        ] {
            assert_eq!(
                config.target(&path.parse().unwrap()).unwrap().as_str(),
                expected
            );
        }
        for path in [
            "/unknown/v1/models",
            "/gemini//example.org",
            "/openai/%2e%2e/private",
        ] {
            assert!(config.target(&path.parse().unwrap()).is_none(), "{path}");
        }
        for routes in [
            "v1=https://example.org",
            "openai=https://example.org",
            "bad",
            "a=file:///etc",
            "a=https://example.org/x",
        ] {
            assert!(config.clone().with_routes(routes).is_err());
        }
    }

    #[test]
    fn keeps_api_headers_and_removes_transport_credentials() {
        let mut h = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer test"),
            ("openai-project", "proj_test"),
            ("openai-beta", "test=v1"),
            ("connection", "x-private"),
            ("x-private", "secret"),
            ("cookie", "private"),
            ("proxy-authorization", "private"),
            ("cf-connecting-ip", "1.2.3.4"),
        ] {
            h.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        let result = request_headers(&h);
        assert_eq!(result["authorization"], "Bearer test");
        assert_eq!(result["openai-project"], "proj_test");
        assert_eq!(result["openai-beta"], "test=v1");
        assert!(!result.contains_key("connection"));
        for name in [
            "x-private",
            "cookie",
            "proxy-authorization",
            "cf-connecting-ip",
        ] {
            assert!(!result.contains_key(name));
        }
    }

    fn decide(method: Method, path: &str, pairs: &[(&'static str, &'static str)]) -> Decision {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.append(*name, HeaderValue::from_static(value));
        }
        prepare(
            &Config::new(DEFAULT_UPSTREAM).unwrap(),
            &method,
            &path.parse().unwrap(),
            &h,
        )
    }

    fn status(decision: Decision) -> Option<StatusCode> {
        match decision {
            Decision::Local(r) => Some(r.status),
            Decision::Forward { .. } => None,
        }
    }

    #[test]
    fn local_decisions() {
        let auth = ("authorization", "Bearer sk-test");
        assert_eq!(
            status(decide(Method::GET, "/health", &[])),
            Some(StatusCode::OK)
        );
        assert_eq!(
            status(decide(Method::HEAD, "/health", &[])),
            Some(StatusCode::OK)
        );
        assert_eq!(
            status(decide(Method::GET, "/other", &[auth])),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            status(decide(Method::TRACE, "/v1/models", &[auth])),
            Some(StatusCode::METHOD_NOT_ALLOWED)
        );
        for bad in ["Bearer", "Bearer ", "Basic abc", "Bearer a b"] {
            assert_eq!(
                status(decide(Method::GET, "/v1/models", &[("authorization", bad)])),
                Some(StatusCode::UNAUTHORIZED),
                "{bad}"
            );
        }
        assert_eq!(
            status(decide(
                Method::GET,
                "/v1/realtime",
                &[auth, ("upgrade", "websocket")]
            )),
            Some(StatusCode::NOT_IMPLEMENTED)
        );
        // curl --http2 over cleartext offers h2c; that must not break plain HTTP.
        assert_eq!(
            status(decide(
                Method::GET,
                "/v1/models",
                &[auth, ("upgrade", "h2c")]
            )),
            None
        );
    }

    fn body(decision: Decision) -> (String, String) {
        match decision {
            Decision::Local(r) => (
                r.headers["content-type"].to_str().unwrap().to_owned(),
                r.body.into_owned(),
            ),
            Decision::Forward { .. } => panic!("expected a local response"),
        }
    }

    #[test]
    fn docs_describe_this_deployment() {
        let config = Config::new(DEFAULT_UPSTREAM).unwrap();
        let get = |uri: &str, pairs: &[(&'static str, &'static str)]| {
            let mut h = HeaderMap::new();
            for (name, value) in pairs {
                h.append(*name, HeaderValue::from_static(value));
            }
            body(prepare(&config, &Method::GET, &uri.parse().unwrap(), &h))
        };
        // Worker: absolute URI. Server: Host header, scheme from the reverse proxy.
        let (ct, page) = get("https://api.example.com/", &[]);
        assert!(ct.starts_with("text/html"));
        assert!(page.contains("https://api.example.com/v1") && !page.contains("{{ORIGIN}}"));
        let (ct, text) = get("/llms.txt", &[("host", "rill.example.org")]);
        assert!(ct.starts_with("text/plain"));
        assert!(text.contains("Base URL: https://rill.example.org/v1"));
        let (_, text) = get("/llms.txt", &[("host", "localhost:8787")]);
        assert!(text.contains("http://localhost:8787/v1"));
        let (_, text) = get(
            "/llms.txt",
            &[("host", "a.example"), ("x-forwarded-proto", "http")],
        );
        assert!(text.contains("http://a.example/v1"));
        // Agents asking for text at the root get llms.txt.
        let (ct, _) = get("/", &[("host", "a.example"), ("accept", "text/markdown")]);
        assert!(ct.starts_with("text/plain"));
        let (ct, _) = get("/", &[("host", "a.example"), ("accept", "text/html,*/*")]);
        assert!(ct.starts_with("text/html"));
        // A forged Host cannot inject markup into the page.
        let (_, page) = get("/", &[("host", "x\"><script>alert(1)</script>")]);
        assert!(page.contains("https://YOUR-RILL-HOST/v1") && !page.contains("alert(1)"));
    }
}
