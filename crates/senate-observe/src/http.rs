use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::HttpBody;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use senate_observe_protocol::{Cursor, EVENTS_PATH, ErrorBody, ErrorResponse, STATE_PATH};

use crate::grants::AuthError;
use crate::{ProjectionError, Registry};

const MAX_HEADERS_BYTES: usize = 8 * 1024;
const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

pub fn router(registry: Arc<Registry>) -> Router {
    Router::new()
        .route(STATE_PATH, any(observe))
        .route(EVENTS_PATH, any(observe))
        .with_state(registry)
}

async fn observe(State(registry): State<Arc<Registry>>, request: Request) -> Response {
    let headers = request.headers();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip())
        .filter(|ip| ip.is_loopback() && valid_authority(&request, registry.address()));
    let Some(peer) = peer else {
        registry.audit.denied();
        return failure(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Observe requires its bound loopback authority",
        );
    };
    if request.uri().query().is_some()
        || headers.contains_key(header::COOKIE)
        || headers.contains_key(header::TRANSFER_ENCODING)
        || !request.body().is_end_stream()
        || headers
            .iter()
            .map(|(key, value)| key.as_str().len() + value.len() + 4)
            .sum::<usize>()
            > MAX_HEADERS_BYTES
    {
        registry.audit.denied();
        return bad_request();
    }
    let Ok(origin) = single(headers, &header::ORIGIN) else {
        registry.audit.denied();
        return bad_request();
    };

    if request.method() == Method::OPTIONS {
        return preflight(&registry, headers, origin, peer);
    }
    if request.method() != Method::GET {
        let mut response = failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Observe accepts GET and OPTIONS",
        );
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, OPTIONS"));
        return response;
    }
    let stream = request.uri().path() == EVENTS_PATH;
    let credential = match single(headers, &header::AUTHORIZATION) {
        Ok(Some(value)) => value.strip_prefix("Bearer ").unwrap_or_default(),
        Ok(None) => "",
        Err(()) => return bad_request(),
    };
    let grant = match registry.authenticate(credential, origin, stream) {
        Ok(grant) => grant,
        Err(error) => {
            registry.audit.denied();
            let response = auth_failure(error);
            return if matches!(error, AuthError::AuthenticatedRate) {
                cors(response, origin, false)
            } else {
                response
            };
        }
    };
    if !grant.is_live() {
        return auth_failure(AuthError::Unauthorized);
    }
    let cursor = match single(headers, &LAST_EVENT_ID) {
        Ok(None) => None,
        Ok(Some(value)) if stream => match value.parse::<Cursor>() {
            Ok(cursor) => Some(cursor),
            Err(_) => return cors(bad_request(), origin, false),
        },
        _ => return cors(bad_request(), origin, false),
    };
    let id = grant.info.id.clone();
    let gzip = accepts_gzip(headers);
    let result = if stream {
        registry
            .projections
            .events(grant, cursor, registry.audit.clone())
            .await
    } else {
        match registry.projections.snapshot(&grant).await {
            Ok(_) if !grant.is_live() => Err(ProjectionError::Unauthorized),
            Ok(json) => Ok(state_response(json.to_string(), gzip).await),
            Err(error) => Err(error),
        }
    };
    let response = match result {
        Ok(response) => {
            registry.audit.record(
                if stream { "events" } else { "state" },
                if stream { "opened" } else { "read" },
                Some(&id),
            );
            response
        }
        Err(error) => {
            if matches!(error, ProjectionError::Reset) {
                registry.audit.record("events", "reset", Some(&id));
            }
            projection_failure(error)
        }
    };
    let mut response = cors(response, origin, false);
    if !stream {
        // The state may come gzipped; the event stream never does.
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    response
}

/// Smaller states go plain: gzip's framing would eat the saving.
const MIN_GZIP_BYTES: usize = 512;
/// Compressed off the async workers above this size.
const INLINE_GZIP_BYTES: usize = 1024 * 1024;

/// The snapshot, gzipped when the client takes it and that makes it smaller.
async fn state_response(json: String, gzip: bool) -> Response {
    let plain = json.into_bytes();
    let packed = if !gzip || plain.len() < MIN_GZIP_BYTES {
        None
    } else if plain.len() > INLINE_GZIP_BYTES {
        let copy = plain.clone();
        tokio::task::spawn_blocking(move || gzip_bytes(&copy))
            .await
            .ok()
            .flatten()
    } else {
        gzip_bytes(&plain)
    };
    match packed.filter(|packed| packed.len() < plain.len()) {
        Some(packed) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CONTENT_ENCODING, "gzip"),
            ],
            packed,
        )
            .into_response(),
        None => ([(header::CONTENT_TYPE, "application/json")], plain).into_response(),
    }
}

fn gzip_bytes(plain: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(plain.len() / 4),
        flate2::Compression::fast(),
    );
    encoder.write_all(plain).ok()?;
    encoder.finish().ok()
}

/// Whether `Accept-Encoding` takes `gzip` (RFC 9110 §12.5.3): an explicit
/// `gzip` (or `x-gzip`) decides by its own weight; otherwise `*` does.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut gzip: Option<u16> = None;
    let mut any: Option<u16> = None;
    let items = headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    for item in items {
        let mut params = item.split(';');
        let coding = params.next().unwrap_or_default().trim();
        let mut weight = Some(1000);
        for param in params {
            if let Some((name, value)) = param.split_once('=')
                && name.trim().eq_ignore_ascii_case("q")
            {
                weight = qvalue(value.trim());
            }
        }
        let Some(weight) = weight else {
            continue;
        };
        let slot = if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            &mut gzip
        } else if coding == "*" {
            &mut any
        } else {
            continue;
        };
        *slot = Some(slot.map_or(weight, |seen| seen.max(weight)));
    }
    gzip.or(any).is_some_and(|weight| weight > 0)
}

/// An RFC 9110 `qvalue` in thousandths: `0[.ddd]` or `1[.000]`.
fn qvalue(text: &str) -> Option<u16> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let thousandths = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(3)
        .fold(0u16, |n, digit| n * 10 + u16::from(digit - b'0'));
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

fn preflight(
    registry: &Registry,
    headers: &HeaderMap,
    origin: Option<&str>,
    peer: std::net::IpAddr,
) -> Response {
    let Some(origin) = origin else {
        return bad_request();
    };
    let allowed_headers = single(headers, &header::ACCESS_CONTROL_REQUEST_HEADERS);
    if !matches!(
        single(headers, &header::ACCESS_CONTROL_REQUEST_METHOD),
        Ok(Some("GET"))
    ) || headers.contains_key(header::AUTHORIZATION)
        || !allowed_headers.is_ok_and(|value| {
            value.is_none_or(|value| {
                value.split(',').all(|name| {
                    name.trim().eq_ignore_ascii_case("authorization")
                        || name.trim().eq_ignore_ascii_case("last-event-id")
                })
            })
        })
    {
        registry.audit.denied();
        return bad_request();
    }
    match registry.preflight(origin, peer) {
        Ok(()) => cors(StatusCode::NO_CONTENT.into_response(), Some(origin), true),
        Err(error) => {
            registry.audit.denied();
            auth_failure(error)
        }
    }
}

pub fn valid_authority(request: &Request, bound: SocketAddr) -> bool {
    let Ok(host) = single(request.headers(), &header::HOST) else {
        return false;
    };
    let authority = request
        .uri()
        .authority()
        .map(|authority| authority.as_str());
    (host.is_some() || authority.is_some())
        && [host, authority].into_iter().flatten().all(|value| {
            value.parse::<SocketAddr>() == Ok(bound)
                || (bound.port() == 80
                    && value
                        == if bound.is_ipv4() {
                            bound.ip().to_string()
                        } else {
                            format!("[{}]", bound.ip())
                        })
        })
}

fn single<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a str>, ()> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values
        .next()
        .map(HeaderValue::to_str)
        .transpose()
        .map_err(|_| ())?;
    if values.next().is_some() {
        return Err(());
    }
    Ok(value)
}

fn cors(mut response: Response, origin: Option<&str>, preflight: bool) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::VARY,
        HeaderValue::from_static(if preflight {
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
        } else {
            "Origin"
        }),
    );
    if let Some(origin) = origin.and_then(|value| HeaderValue::from_str(value).ok()) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        if !preflight && headers.contains_key(header::RETRY_AFTER) {
            headers.insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                HeaderValue::from_static("Retry-After"),
            );
        }
    }
    if preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Last-Event-ID"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("60"),
        );
    }
    response
}

fn auth_failure(error: AuthError) -> Response {
    match error {
        AuthError::Unauthorized => {
            let mut response = failure(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "A valid observer bearer is required",
            );
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            response
        }
        AuthError::Origin => failure(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This origin is outside the observer grant",
        ),
        AuthError::Rate | AuthError::AuthenticatedRate => {
            let mut response = failure(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Observe request limit reached",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
            response
        }
    }
}

fn projection_failure(error: ProjectionError) -> Response {
    match error {
        ProjectionError::NotReady => {
            let mut response = failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "not_ready",
                "Observe projection is not ready",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
            response
        }
        ProjectionError::TooLarge => failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "view_too_large",
            "Use an observer grant with fewer committees",
        ),
        ProjectionError::Reset => failure(
            StatusCode::CONFLICT,
            "resync_required",
            "Fetch a new Observe snapshot",
        ),
        ProjectionError::RateLimited => auth_failure(AuthError::AuthenticatedRate),
        ProjectionError::Unauthorized => auth_failure(AuthError::Unauthorized),
    }
}

fn bad_request() -> Response {
    failure(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid Observe request",
    )
}

fn failure(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response = (
        status,
        Json(ErrorResponse {
            error: ErrorBody {
                code: code.into(),
                message: message.into(),
            },
        }),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use tower::ServiceExt;

    use super::*;
    use crate::{CreateGrant, IssuedGrant, Scope};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn issue(registry: &Registry, origin: &str) -> Result<IssuedGrant, Box<dyn std::error::Error>> {
        Ok(registry.create(
            CreateGrant {
                name: "Scene test".into(),
                committees: None,
                all_committees: true,
                scope: Scope::Metadata,
                origins: vec![origin.into()],
                topology: false,
                expires_in_days: None,
                lines: None,
            },
            Default::default(),
        )?)
    }

    fn request(path: &str) -> axum::http::request::Builder {
        axum::http::Request::builder()
            .uri(path)
            .header(header::HOST, "127.0.0.1:42567")
    }

    #[tokio::test]
    async fn browser_origin_is_checked_against_each_authenticated_grant() -> TestResult {
        let home = tempfile::tempdir()?;
        let address = "127.0.0.1:42567".parse()?;
        let registry = Registry::open(home.path(), address)?;
        let first = issue(&registry, "https://scene.example")?;
        let _second = issue(&registry, "https://other.example")?;
        let app = router(registry).layer(axum::Extension(ConnectInfo(address)));
        let options = app
            .clone()
            .oneshot(
                request(EVENTS_PATH)
                    .method(Method::OPTIONS)
                    .header(header::ORIGIN, "https://other.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization,last-event-id",
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(options.status(), 204);
        assert_eq!(
            options.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://other.example"
        );
        assert!(
            !options
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
        for (origin, expected) in [
            ("https://scene.example", 503),
            ("https://other.example", 403),
            ("null", 403),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(EVENTS_PATH)
                        .header(header::ORIGIN, origin)
                        .header(header::AUTHORIZATION, format!("Bearer {}", first.token))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            assert_eq!(
                response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                expected == 503
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn refuses_ambiguous_authority_non_loopback_head_body_query_and_cookies() -> TestResult {
        let home = tempfile::tempdir()?;
        let address = "127.0.0.1:42567".parse()?;
        let registry = Registry::open(home.path(), address)?;
        let app = router(registry.clone()).layer(axum::Extension(ConnectInfo(address)));
        let base = || request(STATE_PATH);
        let cases = [
            (
                base()
                    .header(header::HOST, "rebinding.example:42567")
                    .body(Body::empty())?,
                403,
            ),
            (
                axum::http::Request::builder()
                    .uri(STATE_PATH)
                    .header(header::HOST, "rebinding.example:42567")
                    .body(Body::empty())?,
                403,
            ),
            (base().method(Method::HEAD).body(Body::empty())?, 405),
            (base().method(Method::POST).body(Body::empty())?, 405),
            (base().body(Body::from("a payload"))?, 400),
            (
                base()
                    .header(header::COOKIE, "auth=untrusted")
                    .body(Body::empty())?,
                400,
            ),
            (
                request("/v1/observe/state?token=query-bearer").body(Body::empty())?,
                400,
            ),
            (
                base()
                    .header(header::AUTHORIZATION, "Bearer x")
                    .header(header::AUTHORIZATION, "Bearer y")
                    .body(Body::empty())?,
                400,
            ),
        ];
        for (request, status) in cases {
            assert_eq!(app.clone().oneshot(request).await?.status(), status);
        }
        let remote: SocketAddr = "192.0.2.2:12345".parse()?;
        let remote = router(registry).layer(axum::Extension(ConnectInfo(remote)));
        assert_eq!(
            remote.oneshot(base().body(Body::empty())?).await?.status(),
            403
        );
        Ok(())
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read as _;
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut plain)
            .unwrap();
        plain
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[test]
    fn accept_encoding_follows_rfc_9110() {
        for (value, expected) in [
            (None, false),
            (Some("gzip, deflate, br, zstd"), true),
            (Some("GZIP;q=0.5"), true),
            (Some("gzip;q=0"), false),
            (Some("*"), true),
            (Some("*;q=0"), false),
            (Some("gzip;q=0, *"), false),
            (Some("*;q=0, x-gzip"), true),
            (Some("br"), false),
            (Some("gzip;q=2"), false),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            }
            assert_eq!(accepts_gzip(&headers), expected, "{value:?}");
        }
    }

    #[tokio::test]
    async fn a_large_state_is_gzipped_only_when_taken() -> TestResult {
        let state = serde_json::json!({
            "threads": (0..200).map(|n| format!("thread {n}")).collect::<Vec<_>>()
        })
        .to_string();
        assert!(state.len() > MIN_GZIP_BYTES);
        let packed = state_response(state.clone(), true).await;
        assert_eq!(packed.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(packed.headers()[header::CONTENT_TYPE], "application/json");
        // Hyper writes Content-Length from the exact size.
        let length = packed.body().size_hint().exact();
        let bytes = body(packed).await;
        assert_eq!(Some(bytes.len() as u64), length);
        assert!(bytes.len() < state.len());
        assert_eq!(gunzip(&bytes), state.as_bytes());

        let plain = state_response(state.clone(), false).await;
        assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(body(plain).await, state.as_bytes());

        let small = state_response("{}".into(), true).await;
        assert!(!small.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(body(small).await, b"{}");
        Ok(())
    }

    #[tokio::test]
    async fn only_the_state_varies_on_accept_encoding() -> TestResult {
        let home = tempfile::tempdir()?;
        let address = "127.0.0.1:42567".parse()?;
        let registry = Registry::open(home.path(), address)?;
        let grant = issue(&registry, "https://scene.example")?;
        let app = router(registry).layer(axum::Extension(ConnectInfo(address)));
        for (path, varies) in [(STATE_PATH, true), (EVENTS_PATH, false)] {
            let response = app
                .clone()
                .oneshot(
                    request(path)
                        .header(header::ORIGIN, "https://scene.example")
                        .header(header::AUTHORIZATION, format!("Bearer {}", grant.token))
                        .header(header::ACCEPT_ENCODING, "gzip")
                        .body(Body::empty())?,
                )
                .await?;
            let vary: Vec<_> = response
                .headers()
                .get_all(header::VARY)
                .iter()
                .map(|v| v.to_str().unwrap_or_default().to_owned())
                .collect();
            assert!(vary.iter().any(|v| v == "Origin"), "{path} {vary:?}");
            assert_eq!(
                vary.iter()
                    .any(|v| v.eq_ignore_ascii_case("accept-encoding")),
                varies,
                "{path} {vary:?}"
            );
            assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://scene.example"
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_requests_are_limited_per_grant() -> TestResult {
        let home = tempfile::tempdir()?;
        let address = "127.0.0.1:42567".parse()?;
        let registry = Registry::open(home.path(), address)?;
        let grant = issue(&registry, "https://scene.example")?;
        let app = router(registry).layer(axum::Extension(ConnectInfo(address)));
        for expected in [503, 503, 503, 503, 429] {
            let response = app
                .clone()
                .oneshot(
                    request(STATE_PATH)
                        .header(header::ORIGIN, "https://scene.example")
                        .header(header::AUTHORIZATION, format!("Bearer {}", grant.token))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            if expected == 429 {
                assert_eq!(
                    response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
                    "Retry-After"
                );
            }
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "https://scene.example"
            );
        }
        Ok(())
    }
    #[tokio::test]
    async fn http_cannot_issue_a_line_grant_even_when_bootstrap_has_an_issuer() -> TestResult {
        let home = tempfile::tempdir()?;
        let address = "127.0.0.1:42567".parse()?;
        let (registry, _issuer) = Registry::open_for_app_confirmation(home.path(), address)?;
        let bearer = issue(&registry, "https://scene.example")?;
        let app = router(registry.clone()).layer(axum::Extension(ConnectInfo(address)));
        let response = app
            .oneshot(
                request(STATE_PATH)
                    .method(Method::POST)
                    .header(header::AUTHORIZATION, format!("Bearer {}", bearer.token))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), 405);
        assert_eq!(registry.list().len(), 1);
        Ok(())
    }
}
