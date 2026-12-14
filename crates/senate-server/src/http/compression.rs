//! Standard HTTP `gzip` for the API (RFC 9110 §8.4, §12.5.3).
//!
//! Responses: a client whose `Accept-Encoding` takes `gzip` gets a body of
//! known length between [`MIN_GZIP_BYTES`] and [`MAX_GZIP_RESPONSE_BYTES`]
//! compressed, when that makes it smaller. Event streams, `HEAD`, bodiless
//! statuses, bodies already encoded and bodies of unknown length (streams)
//! pass untouched, so nothing that streams is ever buffered.
//!
//! Requests: a `Content-Encoding: gzip` body is decoded before the handler
//! sees it, read under [`MAX_COMPRESSED_REQUEST_BYTES`] and expanded under
//! [`MAX_DECOMPRESSED_REQUEST_BYTES`], so a decompression bomb costs at most
//! that much. Webhook bodies are left as they came: their HMAC signs the
//! bytes on the wire.

use std::io::{Read as _, Write as _};

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use senate_core::api::code;

use super::ApiFailure;

/// Smaller bodies go plain: gzip's framing would eat the saving.
pub(crate) const MIN_GZIP_BYTES: usize = 512;
/// Larger bodies go plain rather than be held in memory to compress.
pub(crate) const MAX_GZIP_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// The most a gzip request body may be on the wire.
pub(crate) const MAX_COMPRESSED_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// The most a gzip request body may expand to: axum's default body limit,
/// which a JSON handler applies to a plain body anyway.
pub(crate) const MAX_DECOMPRESSED_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Compressed off the async workers above this size.
const INLINE_GZIP_BYTES: usize = 1024 * 1024;
/// Signed over the raw wire bytes: never decoded here.
const WEBHOOKS_PREFIX: &str = "/v1/webhooks/";

/// The middleware: decode the request, run the handler, encode the response.
pub(crate) async fn gzip(request: Request, next: Next) -> Response {
    let accepts = request.method() != Method::HEAD && accepts_gzip(request.headers());
    let response = match gunzip_request(request).await {
        Ok(request) => next.run(request).await,
        Err(failure) => failure.into_response(),
    };
    gzip_response(response, accepts).await
}

/// Whether `Accept-Encoding` takes `gzip` (RFC 9110 §12.5.3): an explicit
/// `gzip` (or its alias `x-gzip`) decides by its own weight; otherwise `*`
/// does; with neither, no.
pub(crate) fn accepts_gzip(headers: &HeaderMap) -> bool {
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
        if coding.is_empty() {
            continue;
        }
        let mut weight = Some(1000);
        for param in params {
            if let Some((name, value)) = param.split_once('=')
                && name.trim().eq_ignore_ascii_case("q")
            {
                weight = qvalue(value.trim());
            }
        }
        // A weight that does not parse says nothing.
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

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim_start()
                .get(..17)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("text/event-stream"))
        })
}

/// `Vary: accept-encoding`, unless the response already varies on it.
fn vary_on_encoding(headers: &mut HeaderMap) {
    let varies = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|name| name == "*" || name.eq_ignore_ascii_case("accept-encoding"));
    if !varies {
        headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
}

fn may_encode(response: &Response) -> bool {
    let status = response.status();
    let headers = response.headers();
    !status.is_informational()
        && status != StatusCode::NO_CONTENT
        && status != StatusCode::NOT_MODIFIED
        && !headers.contains_key(header::CONTENT_ENCODING)
        && !headers.contains_key(header::CONTENT_RANGE)
        && !headers
            .get_all(header::CACHE_CONTROL)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
}

async fn gzip_response(mut response: Response, accepts: bool) -> Response {
    // An event stream is neither buffered nor marked: it goes as it is.
    if is_event_stream(response.headers()) {
        return response;
    }
    vary_on_encoding(response.headers_mut());
    if !accepts || !may_encode(&response) {
        return response;
    }
    // Only a body of known length: a stream is never held back.
    let Some(length) = response
        .body()
        .size_hint()
        .exact()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (MIN_GZIP_BYTES..=MAX_GZIP_RESPONSE_BYTES).contains(n))
    else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let plain = match axum::body::to_bytes(body, length).await {
        Ok(plain) => plain,
        Err(error) => {
            tracing::error!(%error, "reading a response body to compress");
            return ApiFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                code::INTERNAL,
                "internal error",
            )
            .into_response();
        }
    };
    let packed = if plain.len() > INLINE_GZIP_BYTES {
        let plain = plain.clone();
        tokio::task::spawn_blocking(move || gzip_bytes(&plain))
            .await
            .ok()
            .flatten()
    } else {
        gzip_bytes(&plain)
    };
    let body = match packed.filter(|packed| packed.len() < plain.len()) {
        Some(packed) => {
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(packed.len()));
            Bytes::from(packed)
        }
        None => plain,
    };
    Response::from_parts(parts, Body::from(body))
}

/// `plain` gzipped at the fast level; `None` only if the encoder failed.
pub(crate) fn gzip_bytes(plain: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::fast());
    encoder.write_all(plain).ok()?;
    encoder.finish().ok()
}

/// What a request's `Content-Encoding` asks of the server.
#[derive(Debug, PartialEq)]
enum Coding {
    Identity,
    Gzip,
}

fn request_coding(headers: &HeaderMap) -> Result<Coding, ApiFailure> {
    let mut codings = Vec::new();
    for value in headers.get_all(header::CONTENT_ENCODING) {
        let value = value
            .to_str()
            .map_err(|_| ApiFailure::bad_request("Content-Encoding is not readable text"))?;
        codings.extend(
            value
                .split(',')
                .map(str::trim)
                .filter(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("identity")),
        );
    }
    match codings.as_slice() {
        [] => Ok(Coding::Identity),
        [coding]
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") =>
        {
            Ok(Coding::Gzip)
        }
        _ => Err(unsupported_coding()),
    }
}

/// 415, naming the one coding taken (RFC 9110 §15.5.16).
fn unsupported_coding() -> ApiFailure {
    ApiFailure::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        code::BAD_REQUEST,
        "unsupported Content-Encoding: send the body plain or as gzip",
    )
}

fn too_large(message: String) -> ApiFailure {
    ApiFailure::new(StatusCode::PAYLOAD_TOO_LARGE, code::BAD_REQUEST, message)
}

async fn gunzip_request(request: Request) -> Result<Request, ApiFailure> {
    if request.uri().path().starts_with(WEBHOOKS_PREFIX)
        || request_coding(request.headers())? == Coding::Identity
    {
        return Ok(request);
    }
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_COMPRESSED_REQUEST_BYTES as u64) {
        return Err(too_large(format!(
            "a gzip request body may be at most {MAX_COMPRESSED_REQUEST_BYTES} bytes"
        )));
    }
    let (mut parts, body) = request.into_parts();
    let packed = axum::body::to_bytes(body, MAX_COMPRESSED_REQUEST_BYTES)
        .await
        .map_err(|_| {
            too_large(format!(
                "a gzip request body may be at most {MAX_COMPRESSED_REQUEST_BYTES} bytes"
            ))
        })?;
    let plain = if packed.is_empty() {
        Vec::new()
    } else {
        gunzip_capped(&packed, MAX_DECOMPRESSED_REQUEST_BYTES)?
    };
    parts.headers.remove(header::CONTENT_ENCODING);
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(plain.len()));
    Ok(Request::from_parts(parts, Body::from(plain)))
}

/// `packed` gunzipped, refused past `limit` bytes without inflating more
/// than one byte beyond it.
pub(crate) fn gunzip_capped(packed: &[u8], limit: usize) -> Result<Vec<u8>, ApiFailure> {
    let mut plain = Vec::with_capacity(packed.len().saturating_mul(4).min(limit));
    MultiGzDecoder::new(packed)
        .take(limit as u64 + 1)
        .read_to_end(&mut plain)
        .map_err(|error| {
            ApiFailure::bad_request(format!("the gzip request body is invalid: {error}"))
        })?;
    if plain.len() > limit {
        return Err(too_large(format!(
            "a gzip request body may expand to at most {limit} bytes"
        )));
    }
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept(values: &[&str]) -> bool {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
        }
        accepts_gzip(&headers)
    }

    #[test]
    fn accept_encoding_follows_rfc_9110() {
        for (values, expected) in [
            (&[][..], false),
            (&["gzip"][..], true),
            (&["GZip"][..], true),
            (&["x-gzip"][..], true),
            (&["br, gzip;q=0.5"][..], true),
            (&["deflate", "gzip ; q=0.001"][..], true),
            (&["gzip;q=0"][..], false),
            (&["gzip;q=0.000"][..], false),
            (&["*"][..], true),
            (&["*;q=0"][..], false),
            (&["*;q=0, gzip"][..], true),
            (&["gzip;q=0, *"][..], false),
            (&["gzip;q=0", "*;q=1"][..], false),
            (&["identity"][..], false),
            (&["br, deflate"][..], false),
            (&["gzip;q=1.5"][..], false),
            (&["gzip;q=0.1234"][..], false),
            (&["gzip;q=abc, *"][..], true),
            (&["gzip;level=9"][..], true),
            (&[" , ,gzip"][..], true),
        ] {
            assert_eq!(accept(values), expected, "{values:?}");
        }
    }

    #[test]
    fn qvalues_parse_in_thousandths() {
        assert_eq!(qvalue("1"), Some(1000));
        assert_eq!(qvalue("1.000"), Some(1000));
        assert_eq!(qvalue("1.001"), None);
        assert_eq!(qvalue("0.5"), Some(500));
        assert_eq!(qvalue("0.05"), Some(50));
        assert_eq!(qvalue("0."), Some(0));
        assert_eq!(qvalue(""), None);
        assert_eq!(qvalue("2"), None);
        assert_eq!(qvalue("0.-1"), None);
    }

    #[test]
    fn vary_is_added_once() {
        let mut headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        vary_on_encoding(&mut headers);
        vary_on_encoding(&mut headers);
        let vary: Vec<_> = headers.get_all(header::VARY).iter().collect();
        assert_eq!(vary, ["Origin", "accept-encoding"]);
        let mut star = HeaderMap::new();
        star.insert(header::VARY, HeaderValue::from_static("*"));
        vary_on_encoding(&mut star);
        assert_eq!(star.get_all(header::VARY).iter().count(), 1);
    }

    #[test]
    fn content_encoding_takes_gzip_or_identity_only() {
        let coding = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            request_coding(&headers).map_err(|e| e.into_response().status())
        };
        assert_eq!(coding("gzip"), Ok(Coding::Gzip));
        assert_eq!(coding("GZIP"), Ok(Coding::Gzip));
        assert_eq!(coding("identity, x-gzip"), Ok(Coding::Gzip));
        assert_eq!(coding("identity"), Ok(Coding::Identity));
        assert_eq!(coding("br"), Err(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        assert_eq!(
            coding("gzip, gzip"),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(
            request_coding(&HeaderMap::new()).ok(),
            Some(Coding::Identity)
        );
    }

    #[test]
    fn gunzip_is_capped_and_strict() {
        let plain = vec![b'a'; 10_000];
        let packed = gzip_bytes(&plain).unwrap();
        assert_eq!(gunzip_capped(&packed, 10_000).unwrap(), plain);
        let status = |r: Result<Vec<u8>, ApiFailure>| r.unwrap_err().into_response().status();
        assert_eq!(
            status(gunzip_capped(&packed, 9_999)),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            status(gunzip_capped(b"not gzip", 100)),
            StatusCode::BAD_REQUEST
        );
        let mut trailing = packed.clone();
        trailing.extend_from_slice(b"junk");
        assert_eq!(
            status(gunzip_capped(&trailing, 20_000)),
            StatusCode::BAD_REQUEST
        );
        let mut truncated = packed;
        truncated.truncate(truncated.len() - 4);
        assert_eq!(
            status(gunzip_capped(&truncated, 20_000)),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn event_streams_are_recognised_with_parameters() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("Text/Event-Stream; charset=utf-8"),
        );
        assert!(is_event_stream(&headers));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event"));
        assert!(!is_event_stream(&headers));
    }
}
