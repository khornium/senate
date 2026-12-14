//! Standard HTTP gzip on the API: compressed pages for clients that accept
//! it, never on event streams, and gzip request bodies decoded under a cap.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use std::io::{Read as _, Write as _};
use std::sync::Arc;

use common::*;
use eventsource_stream::Eventsource as _;
use futures::StreamExt as _;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, VARY};
use reqwest::{Method, StatusCode};
use senate_core::api::{AppendResponse, EventsPage};
use senate_core::trigger;
use senate_log::MemoryStore;

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut plain)
        .unwrap();
    plain
}

fn varies_on_encoding(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get_all(VARY)
        .iter()
        .any(|v| v.to_str().unwrap().eq_ignore_ascii_case("accept-encoding"))
}

/// A page of events well past the gzip threshold.
async fn big_log(server: &TestServer) {
    for i in 0..20 {
        server
            .append(&format!("event {i}: {}", "the quick brown fox ".repeat(20)))
            .await;
    }
}

async fn events(server: &TestServer, accept: Option<&str>) -> reqwest::Response {
    let mut request = server.request(
        Method::GET,
        &senate_core::api::events_path(&committee()),
        ALICE,
    );
    if let Some(accept) = accept {
        request = request.header(ACCEPT_ENCODING, accept);
    }
    request.send().await.unwrap()
}

#[tokio::test]
async fn pages_are_gzipped_for_clients_that_accept_it() {
    let server = TestServer::start().await;
    big_log(&server).await;

    let plain = events(&server, None).await;
    assert_eq!(plain.status(), StatusCode::OK);
    assert!(plain.headers().get(CONTENT_ENCODING).is_none());
    assert!(varies_on_encoding(&plain));
    let plain = plain.bytes().await.unwrap();
    assert!(plain.len() > 4096, "{}", plain.len());

    let packed = events(&server, Some("br;q=1, gzip;q=0.8")).await;
    assert_eq!(packed.status(), StatusCode::OK);
    assert_eq!(packed.headers()[CONTENT_ENCODING], "gzip");
    assert!(varies_on_encoding(&packed));
    assert!(
        packed
            .headers()
            .contains_key(senate_core::api::EPOCH_HEADER)
    );
    let length: usize = packed.headers()[CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let packed = packed.bytes().await.unwrap();
    assert_eq!(packed.len(), length);
    assert!(packed.len() < plain.len() / 2);
    assert_eq!(gunzip(&packed), plain);
    let page: EventsPage = serde_json::from_slice(&gunzip(&packed)).unwrap();
    assert_eq!(page.events.len(), 20);

    // Search results take it too.
    let found = server
        .request(
            Method::GET,
            &format!("/v1/committees/{}/search?q=fox", committee()),
            ALICE,
        )
        .header(ACCEPT_ENCODING, "*")
        .send()
        .await
        .unwrap();
    assert_eq!(found.status(), StatusCode::OK);
    assert_eq!(found.headers()[CONTENT_ENCODING], "gzip");
    let packed = found.bytes().await.unwrap();
    serde_json::from_slice::<senate_core::api::SearchResults>(&gunzip(&packed)).unwrap();
}

#[tokio::test]
async fn refused_small_or_head_responses_go_plain() {
    let server = TestServer::start().await;
    big_log(&server).await;
    for refused in ["gzip;q=0", "*;q=0", "gzip;q=0, *", "identity", "br"] {
        let response = events(&server, Some(refused)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers().get(CONTENT_ENCODING).is_none(),
            "{refused}"
        );
        assert!(varies_on_encoding(&response));
        serde_json::from_slice::<EventsPage>(&response.bytes().await.unwrap()).unwrap();
    }
    for accepted in ["*", "*;q=0, gzip", "GZIP", "x-gzip;q=0.1"] {
        let response = events(&server, Some(accepted)).await;
        assert_eq!(response.headers()[CONTENT_ENCODING], "gzip", "{accepted}");
    }

    // Under 512 bytes: not worth it.
    let small = server
        .client
        .get(server.url("/healthz"))
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert!(small.headers().get(CONTENT_ENCODING).is_none());
    assert!(varies_on_encoding(&small));
    assert_eq!(small.text().await.unwrap(), "ok");

    // An error is an ordinary response.
    let missing = server
        .request(Method::GET, "/v1/no-such-route", ALICE)
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(missing.headers().get(CONTENT_ENCODING).is_none());

    let head = server
        .request(
            Method::HEAD,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert!(head.headers().get(CONTENT_ENCODING).is_none());
}

#[tokio::test]
async fn the_event_stream_is_never_gzipped_or_held_back() {
    let server = TestServer::start().await;
    big_log(&server).await;
    let response = server
        .request(
            Method::GET,
            &format!("{}?after=20", senate_core::api::stream_path(&committee())),
            ALICE,
        )
        .header("Accept", "text/event-stream")
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert!(response.headers().get(CONTENT_ENCODING).is_none());
    assert!(!varies_on_encoding(&response));
    let mut frames = Box::pin(response.bytes_stream().eventsource());

    // Live: an event appended now arrives at once, readable as sent.
    let appended = server.append("live after the stream opened").await;
    let event = tokio::time::timeout(WAIT, async {
        loop {
            let frame = frames.next().await.unwrap().unwrap();
            if frame.event == senate_core::api::SSE_EVENT {
                return frame;
            }
        }
    })
    .await
    .expect("the live event arrives without waiting for more");
    let event: senate_core::Event = serde_json::from_str(&event.data).unwrap();
    assert_eq!(event.seq, appended.seq);
}

fn gzip_append(server: &TestServer, body: Vec<u8>, coding: &str) -> reqwest::RequestBuilder {
    server
        .request(
            Method::POST,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header("content-type", "application/json")
        .header(CONTENT_ENCODING, coding)
        .body(body)
}

#[tokio::test]
async fn gzip_request_bodies_are_decoded_under_a_cap() {
    let server = TestServer::start().await;
    let event = serde_json::to_vec(&note("sent compressed")).unwrap();
    let response = gzip_append(&server, gzip(&event), "GZip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let appended: AppendResponse = response.json().await.unwrap();
    assert_eq!(appended.event.body, "sent compressed");

    // A bomb: 64 MiB of zeros in some 64 KiB of gzip. Refused at 2 MiB.
    let bomb = gzip(&vec![0u8; 64 * 1024 * 1024]);
    assert!(bomb.len() < 128 * 1024);
    let refused = gzip_append(&server, bomb, "gzip").send().await.unwrap();
    let error = api_error(refused, StatusCode::PAYLOAD_TOO_LARGE, "bad_request").await;
    assert!(error.message.contains("expand"), "{}", error.message);

    // Valid JSON, just over the limit once expanded.
    let mut big = serde_json::to_vec(&note(&"x".repeat(2 * 1024 * 1024))).unwrap();
    big.truncate(2 * 1024 * 1024 + 1);
    let refused = gzip_append(&server, gzip(&big), "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Too big on the wire, before any of it is inflated.
    let noise: Vec<u8> = (0..5 * 1024 * 1024u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    // The server answers before reading it all, so the client may instead
    // see its upload cut off; either way nothing is appended.
    match gzip_append(&server, noise, "gzip").send().await {
        Ok(refused) => assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE),
        Err(cut) => assert!(cut.is_request(), "{cut}"),
    }

    let invalid = gzip_append(&server, b"not gzip at all".to_vec(), "gzip")
        .send()
        .await
        .unwrap();
    api_error(invalid, StatusCode::BAD_REQUEST, "bad_request").await;

    let unsupported = gzip_append(&server, event.clone(), "br")
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Nothing refused was appended.
    let page: EventsPage = events(&server, None).await.json().await.unwrap();
    assert_eq!(page.events.len(), 1);
}

#[tokio::test]
async fn webhook_hmac_still_signs_the_bytes_on_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let keyfile = dir.path().join("key");
    std::fs::write(&keyfile, "test-hook-key\n").unwrap();
    let text = format!(
        r#"
[[webhooks]]
name = "build"
committee = "refund-v2"
template = "{{{{title}}}}"
secret_file = {keyfile:?}
"#
    );
    let triggers: trigger::Config = toml::from_str(&text).unwrap();
    let server =
        TestServer::start_configured(Arc::new(MemoryStore::new()), |c| c.triggers = triggers).await;
    let sign = |bytes: &[u8]| {
        format!(
            "sha256={}",
            hex::encode(
                ring::hmac::sign(
                    &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"test-hook-key"),
                    bytes
                )
                .as_ref()
            )
        )
    };
    let plain = br#"{"title":"Build report"}"#;
    let packed = gzip(plain);
    let post = |signature: String, delivery: &str| {
        server
            .client
            .post(server.url("/v1/webhooks/build"))
            .header(CONTENT_ENCODING, "gzip")
            .header("X-Hub-Signature-256", signature)
            .header("X-GitHub-Delivery", delivery)
            .body(packed.clone())
    };
    // Signed over the plain JSON but sent gzipped: the server must not
    // have decoded the body before checking the signature.
    let decoded_first = post(sign(plain), "one").send().await.unwrap();
    assert_eq!(decoded_first.status(), StatusCode::UNAUTHORIZED);
    // Signed over the wire bytes: the signature holds.
    // Signed over the wire bytes: the signature holds, and the handler gets
    // those bytes as they came (gzip, so not the JSON it takes).
    let raw = post(sign(&packed), "two").send().await.unwrap();
    let error = api_error(raw, StatusCode::BAD_REQUEST, "bad_request").await;
    assert_eq!(error.message, "invalid JSON");
}
