//! Focused unit tests for the bridge mapping. Nothing here builds a Tauri
//! application, opens a socket, or performs a live sign-in.

use super::*;

use std::num::NonZeroU16;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::local_transport::LocalTransport;

fn dummy_transport() -> LocalTransport {
    LocalTransport::new(
        NonZeroU16::new(9).expect("nonzero port"),
        "owner-token-0123456789abcdef",
        "csrf-token-0123456789abcdef",
    )
    .expect("valid transport")
}

#[test]
fn local_redirects_are_refused_without_parsing_the_body() {
    let marker = "http://127.0.0.1:9/leak";
    let body = format!(r#"{{"url":"{marker}","error":{{"code":"not_found"}}}}"#);
    let error = local_error(302, body.as_bytes());
    assert_eq!(error.status, 502);
    assert_eq!(error.code, "unexpected_redirect");
    assert!(!error.retryable);
    assert!(!error.message.contains(marker));
    assert!(!error.message.contains("127.0.0.1"));
}

#[test]
fn local_auth_failure_is_fixed_non_401() {
    let error = local_error(
        401,
        br#"{"ok":false,"error":{"code":"unauthorized","message":"The local owner credential is required."}}"#,
    );
    assert_eq!(error.status, 500);
    assert_ne!(error.status, 401);
    assert_eq!(error.code, "local_auth_failed");
    assert!(!error.retryable);
    assert!(!error.message.contains("127.0.0.1"));
    assert!(!error.message.contains("Bearer"));
    assert!(!error.message.contains("owner-token"));

    let not_found = local_error(
        404,
        br#"{"ok":false,"error":{"code":"not_found","message":"Unknown endpoint."}}"#,
    );
    assert_eq!(not_found.status, 404);
    assert_eq!(not_found.code, "not_found");

    let malformed = local_error(500, b"not json");
    assert_eq!(malformed.status, 500);
    assert_eq!(malformed.code, "request_failed");
    assert!(!malformed.message.contains("127.0.0.1"));
}

#[test]
fn local_approval_decisions_are_detected_but_not_forwarded() {
    assert!(is_local_approval_decision(
        &reqwest::Method::POST,
        "/api/approvals/approval_1/decision"
    ));
    assert!(!is_local_approval_decision(
        &reqwest::Method::GET,
        "/api/approvals/approval_1/decision"
    ));
    assert!(!is_local_approval_decision(
        &reqwest::Method::POST,
        "/api/approvals/approval.1/decision"
    ));
    assert!(!is_local_approval_decision(
        &reqwest::Method::POST,
        "/api/approvals/approval_1"
    ));
    assert_eq!(
        ApiError::local_approvals_unavailable().code,
        "local_approvals_unavailable"
    );
    assert!(!ApiError::local_approvals_unavailable().retryable);
}

#[test]
fn local_metadata_exposes_no_endpoint_or_credential() {
    let bridge = Bridge::local(dummy_transport(), Arc::new(AtomicBool::new(false)));
    assert!(bridge.is_local());
    assert_eq!(bridge.backend_name(), "local");
    assert_eq!(bridge.server_label(), "local");
    assert!(!bridge.server_label().contains("http"));
    assert!(!bridge.server_label().contains(':'));
    assert!(bridge.hosted().is_none());
}

#[tokio::test]
async fn a_closed_local_child_is_refused_before_any_request() {
    let bridge = Bridge::local(dummy_transport(), Arc::new(AtomicBool::new(true)));
    assert!(bridge.local_closed());
    let error = bridge
        .local_request(reqwest::Method::GET, "/api/threads", None)
        .await
        .expect_err("closed child must be refused");
    assert_eq!(error.code, "local_unavailable");
    assert_eq!(error.status, 0);
    assert!(!error.retryable);
    assert!(!error.message.contains("127.0.0.1"));
}

#[test]
fn local_stream_replacement_suppresses_stale_emissions() {
    let streams = StreamRegistry::new();
    let closed = AtomicBool::new(false);
    let (first, first_rx) = streams
        .start("t1", Some(&closed))
        .expect("first registration");
    let (second, _second_rx) = streams.start("t1", Some(&closed)).expect("replacement");

    assert_ne!(first, second);
    assert!(*first_rx.borrow(), "replacement must cancel the old stream");
    assert!(!streams.is_current("t1", first));
    assert!(streams.is_current("t1", second));

    let emitted = AtomicUsize::new(0);
    assert!(!streams.emit_if_current("t1", first, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(streams.emit_if_current("t1", second, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(emitted.load(Ordering::SeqCst), 1);

    let closed_emits = AtomicUsize::new(0);
    assert!(!streams.finish_if_current("t1", first, || {
        closed_emits.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(closed_emits.load(Ordering::SeqCst), 0);
    assert!(
        streams.is_current("t1", second),
        "stale finish removed the current registration"
    );

    assert!(streams.finish_if_current("t1", second, || {
        closed_emits.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(closed_emits.load(Ordering::SeqCst), 1);
    assert!(!streams.is_current("t1", second));
}

#[test]
fn local_explicit_close_signals_without_removing_the_registration() {
    let streams = StreamRegistry::new();
    let closed = AtomicBool::new(false);
    let (generation, receiver) = streams.start("t1", Some(&closed)).expect("registration");

    streams.cancel_current("t1");
    assert!(*receiver.borrow(), "cancel must be visible to the receiver");
    assert!(
        streams.is_current("t1", generation),
        "explicit close must leave cleanup to the task"
    );

    let mut closed_emits = 0;
    assert!(streams.finish_if_current("t1", generation, || closed_emits += 1));
    assert_eq!(closed_emits, 1);
    assert!(!streams.is_current("t1", generation));
}

#[test]
fn local_closed_flag_blocks_insertion_and_cancel_all_drains() {
    let streams = StreamRegistry::new();
    let closed = AtomicBool::new(false);
    let (generation, receiver) = streams.start("t1", Some(&closed)).expect("registration");

    closed.store(true, Ordering::SeqCst);
    assert!(streams.start("t2", Some(&closed)).is_none());

    streams.cancel_all();
    assert!(*receiver.borrow(), "cancel must be visible to the receiver");
    assert!(!streams.is_current("t1", generation));
}

#[test]
fn hosted_origin_accepts_only_canonical_https_spellings() {
    for (raw, canonical) in [
        ("https://kelp.example.com", "https://kelp.example.com"),
        ("https://kelp.example.com/", "https://kelp.example.com"),
        (
            "https://kelp.example.com:8443",
            "https://kelp.example.com:8443",
        ),
        ("https://a-b.example", "https://a-b.example"),
    ] {
        let origin = hosted::HostedOrigin::parse(raw).expect("canonical origin");
        assert_eq!(origin.as_str(), canonical);
    }

    for raw in [
        "HTTPS://kelp.example.com",
        "https://Kelp.Example.com",
        "https://user@kelp.example.com",
        "https://user:secret@kelp.example.com",
        "https://kelp.example.com/api",
        "https://kelp.example.com?token=secret",
        "https://kelp.example.com#fragment",
        "https://kelp.example.com:",
        "https://kelp.example.com:0",
        "https://kelp.example.com:0443",
        "https://kelp.example.com:65536",
        "https://kelp.example.com:443",
        "https://kelp.example.com//",
        " https://kelp.example.com",
        "https://kelp.example.com ",
        "https://kelp..example.com",
        "https://kelp.example.com.",
        "https://-kelp.example.com",
        "https://kelp.example.com:80x",
        "https://kelp.example.com\\api",
        "https://kelp.example.com%2Fapi",
        "ftp://kelp.example.com",
        "https://999.999.999.999",
        "kelp.example.com",
    ] {
        assert!(
            hosted::HostedOrigin::parse(raw).is_err(),
            "accepted non-canonical origin {raw:?}"
        );
    }
}

#[test]
fn hosted_cleartext_is_loopback_only() {
    for raw in [
        "http://127.0.0.1:8000",
        "http://localhost:8000",
        "http://[::1]:8000",
    ] {
        let origin = hosted::HostedOrigin::parse(raw).expect("loopback cleartext origin");
        assert_eq!(origin.as_str(), raw);
        assert!(origin.is_local_runtime(), "loopback must report Local: {raw:?}");
        assert!(
            origin.url_for("/api/healthz").is_some(),
            "loopback origin must build its own URL: {raw:?}"
        );
    }

    assert_eq!(
        hosted::HostedOrigin::parse_with_cleartext("http://127.0.0.1:8000", false),
        Err(hosted::HostedOriginError::CleartextDenied)
    );

    for raw in [
        "http://127.0.0.1",
        "http://127.0.0.2:8000",
        "http://0.0.0.0:8000",
        "http://127.0.0.1:80",
        "http://kelp.example.com:8000",
    ] {
        assert!(
            hosted::HostedOrigin::parse(raw).is_err(),
            "accepted non-loopback cleartext origin {raw:?}"
        );
    }

    let hosted = hosted::HostedOrigin::parse("https://kelp.example.com").expect("hosted origin");
    assert!(!hosted.is_local_runtime());

    // The compiled default must always parse under its own build policy.
    let default = hosted::HostedOrigin::parse(DEFAULT_SERVER).expect("build default origin");
    assert_eq!(default.as_str(), DEFAULT_SERVER);
}

#[test]
fn hosted_origin_builds_only_its_own_origin_form_urls() {
    let origin = hosted::HostedOrigin::parse("https://kelp.example.com").expect("origin");
    let url = origin
        .url_for("/api/threads?limit=5")
        .expect("origin-form path");
    assert_eq!(url.as_str(), "https://kelp.example.com/api/threads?limit=5");
    assert_eq!(url.host_str(), Some("kelp.example.com"));
    assert_eq!(url.port(), None);

    for path in [
        "https://evil.example/",
        "//evil.example/",
        "api/threads",
        "/api/threads#fragment",
        "/api/threads\\x",
        "/api/threads?limit= 5",
        "/api/threads?limit=5\t",
        "/api/threads\n",
        "/api/threads\x7f",
        "/api/threads/café",
    ] {
        assert!(
            origin.url_for(path).is_none(),
            "accepted non-origin-form path {path:?}"
        );
    }
}

#[test]
fn invalid_hosted_override_fails_closed_without_exposing_it() {
    let raw = "https://user:secret@evil.example/path?token=secret#fragment";
    let bridge = Bridge::hosted_with_server(Some(raw));

    assert!(!bridge.is_local());
    assert_eq!(bridge.backend_name(), "hosted");
    assert_eq!(bridge.server_label(), HOSTED_UNAVAILABLE_LABEL);
    assert!(!bridge.server_label().contains("evil"));
    assert!(!bridge.server_label().contains("secret"));

    let hosted = bridge.hosted().expect("hosted backend");
    let error = hosted
        .origin()
        .expect_err("invalid override must have no origin");
    assert_eq!(error.status, 0);
    assert_eq!(error.code, "hosted_unconfigured");
    assert!(!error.retryable);
    assert!(!error.message.contains("evil"));
    assert!(!error.message.contains("secret"));
    assert!(!error.message.contains("http"));
}

#[test]
fn hosted_override_selection_preserves_defaults_and_valid_values() {
    for configured in [None, Some(""), Some("   ")] {
        let bridge = Bridge::hosted_with_server(configured);
        assert_eq!(bridge.server_label(), DEFAULT_SERVER);
        assert!(bridge.hosted().expect("hosted").origin().is_ok());
    }

    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com:8443/"));
    assert_eq!(bridge.server_label(), "https://kelp.example.com:8443");
    assert!(bridge.hosted().expect("hosted").origin().is_ok());
}

#[test]
fn hosted_rest_body_cap_counts_actual_bytes() {
    let mut body = hosted::BoundedBody::new(4);
    body.push(b"ab").expect("within cap");
    body.push(b"cd").expect("exactly at cap");
    assert_eq!(body.len(), 4);
    assert_eq!(body.push(b"e"), Err(hosted::BodyError::TooLarge));
    assert_eq!(
        body.into_bytes(),
        b"abcd",
        "a refused chunk must not append a partial body"
    );

    let mut saturated = hosted::BoundedBody::new(usize::MAX);
    assert!(saturated.push(b"x").is_ok());
}

#[test]
fn hosted_sse_accepts_split_frames_and_split_unicode() {
    let mut frames = hosted::SseFrames::new(64);

    // The first chunk ends halfway through the two-byte `é` (0xC3 0xA9).
    assert!(frames
        .push(b"data: {\"text\":\"caf\xc3")
        .expect("partial frame")
        .is_empty());
    let first = frames
        .push(b"\xa9\"}\n\ndata: 1\n")
        .expect("completed frame");
    assert_eq!(first, vec!["data: {\"text\":\"café\"}".to_string()]);

    let event = frame_event("thread_1", &first[0]).expect("parsed event");
    assert_eq!(event["data"]["text"], "café");

    // The second frame's delimiter arrives in a later chunk.
    let second = frames.push(b"\n").expect("completed frame");
    assert_eq!(second, vec!["data: 1".to_string()]);
    let event = frame_event("thread_1", &second[0]).expect("parsed event");
    assert_eq!(event["data"], json!(1));
}

#[test]
fn hosted_redirects_and_http_errors_have_fixed_shapes() {
    let envelope = json!({ "error": { "code": "unauthorized", "message": "No." } });

    let redirect = hosted_status(302, &envelope).expect_err("redirect must be refused");
    assert_eq!(redirect.status, 502);
    assert_eq!(redirect.code, "unexpected_redirect");
    assert!(!redirect.retryable);
    assert!(!redirect.message.contains("http"));
    assert!(!redirect.message.contains("kelp"));
    assert!(!redirect.message.contains("No."));

    let unauthorized = hosted_status(401, &envelope).expect_err("401 is an error");
    assert_eq!(unauthorized.status, 401);
    assert_eq!(unauthorized.code, "unauthorized");

    assert!(hosted_status(200, &json!({ "ok": true })).is_ok());

    let invalid = ApiError::hosted_invalid_response();
    assert_eq!(invalid.status, 502);
    assert_eq!(invalid.code, "invalid_response");
    assert!(!invalid.retryable);

    for error in [
        ApiError::hosted_transport(),
        ApiError::hosted_timeout(),
        ApiError::hosted_response_too_large(),
    ] {
        assert!(!error.message.contains("http"));
        assert!(!error.message.contains("127.0.0.1"));
        assert!(!error.message.contains('/'));
    }
}

#[test]
fn hosted_sse_refuses_invalid_utf8_only_at_a_frame_boundary() {
    let mut frames = hosted::SseFrames::new(64);
    assert_eq!(
        frames.push(b"data: \xff\n\n"),
        Err(hosted::FrameError::InvalidUtf8)
    );
}

#[test]
fn hosted_sse_bounds_an_incomplete_frame_before_growth() {
    let mut frames = hosted::SseFrames::new(8);
    assert!(frames.push(b"12345678").expect("at cap").is_empty());
    assert_eq!(
        frames.push(b"\n\n").expect("completed at cap"),
        vec!["12345678".to_string()]
    );

    let mut exact = hosted::SseFrames::new(4);
    assert_eq!(
        exact.push(b"abcd\n\n").expect("delimited in one chunk"),
        vec!["abcd".to_string()]
    );
    assert!(exact.push(b"").expect("empty chunk").is_empty());

    let mut oversized = hosted::SseFrames::new(8);
    assert_eq!(
        oversized.push(b"123456789\n\n"),
        Err(hosted::FrameError::TooLarge)
    );

    // A large chunk of complete small frames is fine: only the leftover
    // incomplete frame is bounded.
    let mut many = hosted::SseFrames::new(8);
    assert_eq!(
        many.push(b"a\n\nb\n\n").expect("complete frames"),
        vec!["a".to_string(), "b".to_string()]
    );
}

fn jar_with(url: &reqwest::Url, cookies: &[&str]) -> reqwest::cookie::Jar {
    let jar = reqwest::cookie::Jar::default();
    let values: Vec<reqwest::header::HeaderValue> = cookies
        .iter()
        .map(|cookie| reqwest::header::HeaderValue::from_str(cookie).expect("test cookie"))
        .collect();
    reqwest::cookie::CookieStore::set_cookies(&jar, &mut values.iter(), url);
    jar
}

#[test]
fn hosted_credential_headers_are_bounded_visible_ascii_and_sensitive() {
    let header = credential_header("token-0123456789", 64).expect("valid token");
    assert!(header.is_sensitive(), "credential header must be sensitive");
    assert_eq!(header.to_str().expect("ascii"), "token-0123456789");

    for bad in [
        "",
        "with space",
        "tab\there",
        "line\nbreak",
        "nul\0",
        "café",
    ] {
        assert!(
            credential_header(bad, 64).is_none(),
            "accepted malformed credential {bad:?}"
        );
    }
    assert!(credential_header(&"a".repeat(65), 64).is_none());

    let bearer = bearer_authorization("bearer-0123456789").expect("valid bearer");
    assert!(bearer.is_sensitive());
    assert_eq!(bearer.to_str().expect("ascii"), "Bearer bearer-0123456789");
    assert!(bearer_authorization("").is_none());
    assert!(bearer_authorization("two parts").is_none());
    assert!(bearer_authorization("line\nbreak").is_none());
    assert!(bearer_authorization(&"a".repeat(MAX_BEARER_LEN + 1)).is_none());
    assert!(bearer_authorization(&"a".repeat(MAX_BEARER_LEN)).is_some());

    for error in [
        ApiError::hosted_invalid_credential(),
        ApiError::hosted_sign_in_superseded(),
    ] {
        assert!(!error.message.contains("Bearer"));
        assert!(!error.message.contains("token"));
        assert!(!error.message.contains("a".repeat(MAX_BEARER_LEN).as_str()));
    }
}

#[test]
fn hosted_sign_in_accepts_only_jar_backed_session_and_csrf() {
    let sign_in_url =
        reqwest::Url::parse("https://kelp.example.com/api/auth/session").expect("sign-in url");
    let app_url = reqwest::Url::parse("https://kelp.example.com/api/threads").expect("app url");

    let complete = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/; SameSite=Lax; HttpOnly",
            "csrf=csrf-0123456789; Path=/; SameSite=Lax",
        ],
    );
    let (session, csrf) =
        accepted_session_cookies(&complete, &sign_in_url, &app_url).expect("both cookies accepted");
    assert_eq!(session, "session-0123456789");
    assert_eq!(csrf, "csrf-0123456789");

    for missing in [
        vec!["session=session-0123456789; Path=/; SameSite=Lax; HttpOnly"],
        vec!["csrf=csrf-0123456789; Path=/; SameSite=Lax"],
        vec!["other=value; Path=/; SameSite=Lax"],
    ] {
        let jar = jar_with(&sign_in_url, &missing);
        let error =
            accepted_session_cookies(&jar, &sign_in_url, &app_url).expect_err("missing cookie");
        assert_eq!(error.status, 502);
        assert_eq!(error.code, "invalid_response");
        assert!(!error.retryable);
    }

    // A cookie whose path does not cover the sign-in endpoint is not in the
    // accepted jar for this URL, even though it was set by the response.
    let wrong_path = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/api/other; SameSite=Lax",
            "csrf=csrf-0123456789; Path=/api/other; SameSite=Lax",
        ],
    );
    assert!(accepted_session_cookies(&wrong_path, &sign_in_url, &app_url).is_err());

    // An expired cookie is likewise absent.
    let expired = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/; Max-Age=0",
            "csrf=csrf-0123456789; Path=/; Max-Age=0",
        ],
    );
    assert!(accepted_session_cookies(&expired, &sign_in_url, &app_url).is_err());

    // A malformed value never becomes a header.
    let malformed = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/; SameSite=Lax",
            "csrf=bad value; Path=/; SameSite=Lax",
        ],
    );
    let error =
        accepted_session_cookies(&malformed, &sign_in_url, &app_url).expect_err("malformed csrf");
    assert_eq!(error.code, "invalid_response");
}

#[test]
fn hosted_sign_in_acceptance_requires_2xx_ok_session_and_matching_csrf() {
    let good = json!({
        "ok": true,
        "session": {
            "expires_at": 1_800_000_000,
            "csrf_token": "csrf-0123456789",
            "device": { "id": "abc123", "label": "Kelp desktop" },
        },
    });
    assert!(validate_sign_in_response(201, &good, "csrf-0123456789").is_ok());
    assert!(validate_sign_in_response(200, &good, "csrf-0123456789").is_ok());

    for status in [199, 300, 400, 500] {
        assert_eq!(
            validate_sign_in_response(status, &good, "csrf-0123456789")
                .expect_err("non-2xx")
                .code,
            "invalid_response"
        );
    }

    for bad in [
        json!({ "ok": false, "session": { "csrf_token": "csrf-0123456789" } }),
        json!({ "ok": true }),
        json!({ "ok": true, "session": null }),
        json!({ "ok": true, "session": {} }),
        json!({ "ok": true, "session": { "csrf_token": 7 } }),
        json!({ "ok": true, "session": { "csrf_token": "other" } }),
    ] {
        assert_eq!(
            validate_sign_in_response(201, &bad, "csrf-0123456789")
                .expect_err("invalid envelope")
                .code,
            "invalid_response"
        );
    }
}

#[test]
fn hosted_generation_is_canonical_and_malformed_values_have_one_local_error() {
    let maximum = json!("18446744073709551615");
    assert_eq!(parse_expected_generation(Some(&maximum)).unwrap(), u64::MAX);
    assert_eq!(parse_expected_generation(Some(&json!("0"))).unwrap(), 0);

    for bad in [
        None,
        Some(json!(null)),
        Some(json!(0)),
        Some(json!(false)),
        Some(json!({"generation": "0"})),
        Some(json!(["0"])),
        Some(json!("")),
        Some(json!("00")),
        Some(json!("+0")),
        Some(json!("-0")),
        Some(json!(" 0")),
        Some(json!("0\n")),
        Some(json!("1e2")),
        Some(json!("１")),
        Some(json!("18446744073709551616")),
    ] {
        let error = parse_expected_generation(bad.as_ref()).expect_err("noncanonical generation");
        assert_eq!(error.code, "hosted_generation_required");
        assert_eq!(error.status, 400);
        assert!(!error.retryable);
    }
}

#[test]
fn hosted_transition_orders_rest_capture_registration_and_close_against_old_authority() {
    for clear in [false, true] {
        let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
        let hosted = bridge.hosted().unwrap();
        assert_eq!(
            bridge.hosted_session_generation().unwrap(),
            json!({"generation": "0"})
        );
        publish(hosted, &bridge.streams, "csrf-old");
        assert_eq!(
            bridge.hosted_session_generation().unwrap(),
            json!({"generation": "1"})
        );

        // Force old-first admission on all three command paths.
        let (old_client, old_csrf) = hosted.snapshot(1).unwrap();
        let old = hosted
            .register_stream(&bridge.streams, "thread_1", 0, 1)
            .unwrap();
        let old_closed = hosted
            .register_stream(&bridge.streams, "thread_2", 0, 1)
            .unwrap();
        hosted.close_stream(&bridge.streams, "thread_2", 1).unwrap();
        assert_eq!(old.session_generation, 1);
        assert!(!*old.cancel_rx.borrow());
        assert!(*old_closed.cancel_rx.borrow());

        if clear {
            let cleared = bridge.take_hosted_session_for_sign_out(hosted).unwrap();
            assert_eq!(cleared.generation, 2);
            assert_eq!(cleared.revocation.unwrap().1, "csrf-old");
        } else {
            publish(hosted, &bridge.streams, "csrf-new");
        }
        assert_eq!(old_csrf.as_deref(), Some("csrf-old"));
        assert!(old_client
            .get("https://kelp.example.com/api/threads")
            .build()
            .is_ok());
        assert!(*old.cancel_rx.borrow());
        assert!(!bridge.streams.is_current("thread_1", old.registration));
        assert_eq!(
            bridge.hosted_session_generation().unwrap(),
            json!({"generation": "2"})
        );

        // Force new-first admission: stale invokes cannot even replace or
        // cancel a later registration using the exact same thread id.
        let expected_csrf = if clear { None } else { Some("csrf-new") };
        assert_eq!(hosted.snapshot(2).unwrap().1.as_deref(), expected_csrf);
        let new = hosted
            .register_stream(&bridge.streams, "thread_1", 0, 2)
            .unwrap();
        assert_eq!(new.session_generation, 2);
        let next_token = bridge.streams.next_generation.load(Ordering::SeqCst);
        for error in [
            hosted
                .snapshot(1)
                .err()
                .expect("stale REST capture returned a client"),
            hosted
                .register_stream(&bridge.streams, "thread_1", 0, 1)
                .err()
                .expect("stale open admitted a stream"),
            hosted
                .close_stream(&bridge.streams, "thread_1", 1)
                .expect_err("stale close was admitted"),
        ] {
            assert_eq!(error.code, "hosted_session_changed");
            assert_eq!(error.status, 409);
            assert!(!error.retryable);
        }
        assert_eq!(
            bridge.streams.next_generation.load(Ordering::SeqCst),
            next_token
        );
        assert!(bridge.streams.is_current("thread_1", new.registration));
        assert!(!*new.cancel_rx.borrow());
        hosted.close_stream(&bridge.streams, "thread_1", 2).unwrap();
        assert!(*new.cancel_rx.borrow());
    }
}

#[test]
fn committed_generation_exhaustion_refuses_publish_and_clear_without_partial_mutation() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().unwrap();
    publish(hosted, &bridge.streams, "csrf-old");
    let attempt = begin_epoch(hosted);
    hosted.session.lock().unwrap().generation = u64::MAX;
    let old = hosted
        .register_stream(&bridge.streams, "thread_1", 0, u64::MAX)
        .unwrap();
    assert_eq!(
        bridge.hosted_session_generation().unwrap(),
        json!({"generation": "18446744073709551615"})
    );

    assert_eq!(
        hosted.begin_attempt().unwrap_err().code,
        "session_unavailable"
    );
    assert_eq!(
        hosted.commit_session(
            &bridge.streams,
            attempt,
            HostedBridge::client(),
            "csrf-new".into()
        ),
        Err(CommitError::Unavailable),
    );
    let error = bridge.take_hosted_session_for_sign_out(hosted).unwrap_err();
    assert_eq!(error.code, "session_unavailable");
    assert_eq!(guarded_epoch(hosted), attempt);
    assert_eq!(
        hosted.snapshot(u64::MAX).unwrap().1.as_deref(),
        Some("csrf-old")
    );
    assert!(bridge.streams.is_current("thread_1", old.registration));
    assert!(!*old.cancel_rx.borrow());
}

#[test]
fn unsigned_hosted_clear_advances_generation_and_drains_without_a_revocation_snapshot() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().unwrap();
    let old = hosted
        .register_stream(&bridge.streams, "thread_1", 0, 0)
        .unwrap();
    let cleared = bridge.take_hosted_session_for_sign_out(hosted).unwrap();
    assert!(cleared.revocation.is_none());
    assert_eq!(cleared.generation, 1);
    assert_eq!(
        bridge.hosted_session_generation().unwrap(),
        json!({"generation": "1"})
    );
    assert_eq!(
        hosted.snapshot(0).unwrap_err().code,
        "hosted_session_changed"
    );
    assert!(hosted.snapshot(1).unwrap().1.is_none());
    assert!(*old.cancel_rx.borrow());
}

#[test]
fn hosted_wire_metadata_is_exact_and_local_stream_shapes_are_unchanged() {
    assert_eq!(generation_payload(23), json!({"generation": "23"}));
    assert_eq!(sign_in_payload(23), json!({"ok": true, "generation": "23"}));

    let raw = frame_event(
        "t1",
        "id: 5\nevent: chunk\ndata: {\"sessionGeneration\":\"not authority\"}\n\n",
    )
    .unwrap();
    assert_eq!(
        stream_payload(raw.clone(), Some(23)),
        json!({"threadId": "t1", "id": "5", "event": "chunk", "data": {"sessionGeneration":"not authority"}, "sessionGeneration": "23"}),
    );
    assert_eq!(
        stream_payload(raw, None),
        json!({"threadId": "t1", "id": "5", "event": "chunk", "data": {"sessionGeneration":"not authority"}}),
    );
    for state in ["open", "error", "closed"] {
        assert_eq!(
            stream_payload(json!({"threadId": "t1", "state": state}), Some(23)),
            json!({"threadId": "t1", "state": state, "sessionGeneration": "23"}),
        );
        assert_eq!(
            stream_payload(json!({"threadId": "t1", "state": state}), None),
            json!({"threadId": "t1", "state": state}),
        );
    }
    let local = Bridge::local(dummy_transport(), Arc::new(AtomicBool::new(false)));
    let error = local.hosted_session_generation().unwrap_err();
    assert_eq!(error.code, "local_hosted_session_generation_unavailable");
    assert!(!error.retryable);
}

#[test]
fn exhausted_attempt_epoch_refuses_clear_without_draining_or_revoking() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().expect("hosted backend");
    publish(hosted, &bridge.streams, "csrf-old");
    let old = hosted
        .register_stream(&bridge.streams, "thread_1", 0, 1)
        .expect("registration");
    hosted.session.lock().expect("session lock").epoch = u64::MAX;

    let error = bridge
        .take_hosted_session_for_sign_out(hosted)
        .expect_err("an exhausted transition must not hand out a revocation snapshot");
    assert_eq!(error.code, "session_unavailable");
    assert_eq!(guarded_epoch(hosted), u64::MAX);
    assert_eq!(snapshot_csrf(hosted).as_deref(), Some("csrf-old"));
    assert!(bridge.streams.is_current("thread_1", old.registration));
    assert!(!*old.cancel_rx.borrow());
}

#[test]
fn hosted_sign_in_epochs_prevent_late_resurrection() {
    let bridge = HostedBridge::from_configured(Some("https://kelp.example.com".to_string()));
    let streams = StreamRegistry::new();
    assert!(
        snapshot_csrf(&bridge).is_none(),
        "the initial committed state is unsigned"
    );

    // A newer attempt supersedes an older completion.
    let first = begin_epoch(&bridge);
    let second = begin_epoch(&bridge);
    let client = HostedBridge::client();
    assert_eq!(
        bridge.commit_session(&streams, first, client.clone(), "old".into()),
        Err(CommitError::Stale)
    );
    assert_eq!(
        bridge.commit_session(&streams, second, client.clone(), "new".into()),
        Ok(1)
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("new"));
    assert!(
        snapshot_csrf(&bridge).as_deref() != Some("old"),
        "stale success replaced the newer session"
    );

    // Sign-out captures the committed snapshot, leaves the bridge unsigned,
    // and a completion that started before the sign-out cannot resurrect it.
    let stale = begin_epoch(&bridge);
    let (old_client, old_csrf) = bridge
        .take_session_for_sign_out(&streams)
        .expect("sign-out")
        .revocation
        .expect("signed-in snapshot");
    assert_eq!(old_csrf, "new");
    assert!(snapshot_csrf(&bridge).is_none());
    assert_eq!(
        bridge.commit_session(&streams, stale, client, "late".into()),
        Err(CommitError::Stale)
    );
    assert!(
        snapshot_csrf(&bridge).is_none(),
        "a late sign-in succeeded after sign-out"
    );

    // The captured client is usable for the remote revoke without touching the
    // live slot; a newer sign-in published afterwards stays current.
    let newer = begin_epoch(&bridge);
    assert_eq!(
        bridge.commit_session(&streams, newer, old_client, "newer".into()),
        Ok(3)
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("newer"));
}

#[test]
fn hosted_sign_in_publication_preserves_the_previous_session_on_failure() {
    let bridge = HostedBridge::from_configured(Some("https://kelp.example.com".to_string()));
    let streams = StreamRegistry::new();
    let url = reqwest::Url::parse("https://kelp.example.com/api/auth/session").expect("url");
    let app_url = reqwest::Url::parse("https://kelp.example.com/api/threads").expect("url");

    let first = begin_epoch(&bridge);
    assert_eq!(
        bridge.commit_session(&streams, first, HostedBridge::client(), "old".into()),
        Ok(1)
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("old"));
    let old = bridge.register_stream(&streams, "thread_1", 0, 1).unwrap();

    // A candidate jar can hold perfectly good cookies while the body disagrees.
    // The publication step must reject it and leave the old session in place.
    let jar = jar_with(
        &url,
        &[
            "session=session-0123456789; Path=/; SameSite=Lax; HttpOnly",
            "csrf=csrf-0123456789; Path=/; SameSite=Lax",
        ],
    );
    let mismatched = json!({
        "ok": true,
        "session": { "csrf_token": "a-different-value" },
    });
    let attempt = begin_epoch(&bridge);
    let error = bridge
        .publish_sign_in(
            &streams,
            attempt,
            HostedBridge::client(),
            &jar,
            &url,
            &app_url,
            201,
            &mismatched,
        )
        .expect_err("mismatched body must not publish");
    assert_eq!(error.code, "invalid_response");
    assert_eq!(
        snapshot_csrf(&bridge).as_deref(),
        Some("old"),
        "a failed publication replaced the committed session"
    );

    // A missing cookie is also a failure even with an otherwise valid body.
    let empty_jar = jar_with(
        &url,
        &["session=session-0123456789; Path=/; SameSite=Lax; HttpOnly"],
    );
    let body = json!({
        "ok": true,
        "session": { "csrf_token": "csrf-0123456789" },
    });
    let attempt = begin_epoch(&bridge);
    assert_eq!(
        bridge
            .publish_sign_in(
                &streams,
                attempt,
                HostedBridge::client(),
                &empty_jar,
                &url,
                &app_url,
                201,
                &body
            )
            .expect_err("missing csrf cookie")
            .code,
        "invalid_response"
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("old"));

    // A valid response publishes only on the current epoch.
    let stale = begin_epoch(&bridge);
    let _newer = begin_epoch(&bridge);
    assert_eq!(
        bridge
            .publish_sign_in(
                &streams,
                stale,
                HostedBridge::client(),
                &jar,
                &url,
                &app_url,
                201,
                &body
            )
            .expect_err("stale publication")
            .code,
        "sign_in_superseded"
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("old"));

    // The current epoch publishes the same candidate.
    assert_eq!(bridge.generation().unwrap(), 1);
    assert!(streams.is_current("thread_1", old.registration));
    assert!(!*old.cancel_rx.borrow());
    let current = begin_epoch(&bridge);
    let generation = bridge
        .publish_sign_in(
            &streams,
            current,
            HostedBridge::client(),
            &jar,
            &url,
            &app_url,
            201,
            &body,
        )
        .unwrap();
    assert_eq!(
        sign_in_payload(generation),
        json!({"ok": true, "generation": "2"})
    );
    assert_eq!(snapshot_csrf(&bridge).as_deref(), Some("csrf-0123456789"));
    assert!(*old.cancel_rx.borrow());
}

#[test]
fn hosted_stream_registry_without_a_closed_flag_replaces_and_suppresses() {
    let streams = StreamRegistry::new();
    let (first, first_rx) = streams.start("t1", None).expect("first registration");
    let (second, _second_rx) = streams.start("t1", None).expect("replacement");

    assert_ne!(first, second);
    assert!(*first_rx.borrow(), "replacement must cancel the old stream");
    assert!(!streams.is_current("t1", first));
    assert!(streams.is_current("t1", second));

    let emitted = AtomicUsize::new(0);
    assert!(!streams.emit_if_current("t1", first, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(streams.emit_if_current("t1", second, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(emitted.load(Ordering::SeqCst), 1);

    assert!(!streams.finish_if_current("t1", first, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(
        streams.is_current("t1", second),
        "stale finish removed the current registration"
    );
    assert!(streams.finish_if_current("t1", second, || {
        emitted.fetch_add(1, Ordering::SeqCst);
    }));
}

#[tokio::test]
async fn hosted_stream_header_wait_is_cancellable_and_bounded() {
    // A request that never produces headers is released by the deadline.
    let (_expired_tx, mut expired_rx) = tokio::sync::watch::channel(false);
    let deadline = Instant::now() + std::time::Duration::from_millis(10);
    let outcome =
        race_stream_headers(&mut expired_rx, deadline, std::future::pending::<()>()).await;
    assert!(matches!(outcome, StreamHeaders::TimedOut));

    // An already-signalled cancellation wins over a long deadline.
    let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
    cancel_tx.send(true).expect("signal");
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let outcome = race_stream_headers(&mut cancel_rx, deadline, std::future::pending::<()>()).await;
    assert!(matches!(outcome, StreamHeaders::Cancelled));

    // A dropped sender is also a cancellation, not a hang.
    let (dropped_tx, mut dropped_rx) = tokio::sync::watch::channel(false);
    drop(dropped_tx);
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let outcome =
        race_stream_headers(&mut dropped_rx, deadline, std::future::pending::<()>()).await;
    assert!(matches!(outcome, StreamHeaders::Cancelled));
}

/// One Hosted bridge plus the stream registry it shares, matching how
/// `Bridge::from_backend` pairs them.
fn hosted_bridge_with_streams() -> (HostedBridge, StreamRegistry) {
    (
        HostedBridge::from_configured(Some("https://kelp.example.com".to_string())),
        StreamRegistry::new(),
    )
}

/// Claim one auth epoch the way `bridge_sign_in` does.
fn begin_epoch(bridge: &HostedBridge) -> u64 {
    bridge.begin_attempt().expect("session epoch")
}

/// Publish one session on the current epoch. Used for setup steps that are not
/// themselves under test.
fn publish(bridge: &HostedBridge, streams: &StreamRegistry, csrf: &str) {
    let attempt = begin_epoch(bridge);
    bridge
        .commit_session(streams, attempt, HostedBridge::client(), csrf.to_string())
        .expect("the current epoch publishes");
}

/// The committed CSRF half on a healthy lock. Every unaffected test reads the
/// committed identity through this, so the snapshot's local refusal has one
/// explicit escape hatch in tests only.
fn snapshot_csrf(bridge: &HostedBridge) -> Option<String> {
    let generation = bridge.generation().expect("healthy session lock");
    bridge.snapshot(generation).expect("committed identity").1
}

/// The epoch stored inside the guarded session, read under the same lock every
/// transition uses. A test-only view; production code only compares it inside
/// `commit_session`.
fn guarded_epoch(bridge: &HostedBridge) -> u64 {
    bridge.session.lock().expect("session lock").epoch
}

#[test]
fn hosted_sign_out_drains_old_streams_before_a_fresh_registration() {
    let (bridge, streams) = hosted_bridge_with_streams();
    publish(&bridge, &streams, "csrf-old");

    let old = bridge
        .register_stream(&streams, "thread_1", 0, 1)
        .expect("registration");
    assert_eq!(old.session_generation, 1);
    assert!(streams.is_current("thread_1", old.registration));

    let snapshot = bridge
        .take_session_for_sign_out(&streams)
        .expect("sign-out")
        .revocation
        .expect("committed session");
    assert_eq!(snapshot.1, "csrf-old");
    assert!(
        *old.cancel_rx.borrow(),
        "sign-out must cancel the stream registered under the old session"
    );
    assert!(
        !streams.is_current("thread_1", old.registration),
        "the old session's registration survived the sign-out drain"
    );

    // A stream opened after the transition binds to the fresh unsigned client
    // and must not be cancelled by the drain that already happened.
    let fresh = bridge
        .register_stream(&streams, "thread_1", 0, 2)
        .expect("registration");
    assert_eq!(fresh.session_generation, 2);
    assert!(streams.is_current("thread_1", fresh.registration));
    assert!(
        !*fresh.cancel_rx.borrow(),
        "a stream opened after the sign-out was cancelled by it"
    );
}

#[test]
fn hosted_sign_in_commit_drains_streams_from_the_previous_session() {
    let (bridge, streams) = hosted_bridge_with_streams();
    publish(&bridge, &streams, "csrf-old");

    let old = bridge
        .register_stream(&streams, "thread_1", 0, 1)
        .expect("registration");
    assert_eq!(old.session_generation, 1);

    publish(&bridge, &streams, "csrf-new");
    assert!(
        *old.cancel_rx.borrow(),
        "a new sign-in must cancel streams opened with the old session"
    );
    assert!(!streams.is_current("thread_1", old.registration));

    let fresh = bridge
        .register_stream(&streams, "thread_1", 0, 2)
        .expect("registration");
    assert_eq!(fresh.session_generation, 2);
    assert!(streams.is_current("thread_1", fresh.registration));
    assert!(!*fresh.cancel_rx.borrow());
}

#[test]
fn hosted_sign_out_and_registration_are_serialized() {
    use std::sync::Barrier;

    for round in 0..32u64 {
        let (bridge, streams) = hosted_bridge_with_streams();
        let bridge = Arc::new(bridge);
        let streams = Arc::new(streams);
        publish(&bridge, &streams, "csrf-old");
        let id = format!("thread_{round}");
        let barrier = Arc::new(Barrier::new(2));

        let sign_out = {
            let (bridge, streams, barrier) = (
                Arc::clone(&bridge),
                Arc::clone(&streams),
                Arc::clone(&barrier),
            );
            std::thread::spawn(move || {
                barrier.wait();
                bridge
                    .take_session_for_sign_out(&streams)
                    .expect("sign-out")
            })
        };
        let register = {
            let (bridge, streams, barrier, id) = (
                Arc::clone(&bridge),
                Arc::clone(&streams),
                Arc::clone(&barrier),
                id.clone(),
            );
            std::thread::spawn(move || {
                barrier.wait();
                bridge.register_stream(&streams, &id, 0, 1)
            })
        };

        sign_out.join().expect("sign-out thread");
        match register.join().expect("registration thread") {
            Ok(old) => {
                assert_eq!(old.session_generation, 1);
                assert!(!streams.is_current(&id, old.registration), "round {round}");
                assert!(*old.cancel_rx.borrow(), "round {round}");
            }
            Err(error) => assert_eq!(error.code, "hosted_session_changed", "round {round}"),
        }
    }
}

#[test]
fn hosted_sign_in_and_registration_are_serialized() {
    use std::sync::Barrier;

    for round in 0..32u64 {
        let (bridge, streams) = hosted_bridge_with_streams();
        let bridge = Arc::new(bridge);
        let streams = Arc::new(streams);
        publish(&bridge, &streams, "csrf-old");
        let id = format!("thread_{round}");
        let barrier = Arc::new(Barrier::new(2));

        let sign_in = {
            let (bridge, streams, barrier) = (
                Arc::clone(&bridge),
                Arc::clone(&streams),
                Arc::clone(&barrier),
            );
            std::thread::spawn(move || {
                barrier.wait();
                let attempt = begin_epoch(&bridge);
                bridge.commit_session(&streams, attempt, HostedBridge::client(), "csrf-new".into())
            })
        };
        let register = {
            let (bridge, streams, barrier, id) = (
                Arc::clone(&bridge),
                Arc::clone(&streams),
                Arc::clone(&barrier),
                id.clone(),
            );
            std::thread::spawn(move || {
                barrier.wait();
                bridge.register_stream(&streams, &id, 0, 1)
            })
        };

        assert_eq!(
            sign_in.join().expect("sign-in thread"),
            Ok(2),
            "round {round}: the only attempt in this test must publish"
        );
        match register.join().expect("registration thread") {
            Ok(old) => {
                assert_eq!(old.session_generation, 1);
                assert!(!streams.is_current(&id, old.registration), "round {round}");
                assert!(*old.cancel_rx.borrow(), "round {round}");
            }
            Err(error) => assert_eq!(error.code, "hosted_session_changed", "round {round}"),
        }
    }
}

#[test]
fn hosted_sign_out_never_claims_revocation_without_a_bounded_acknowledgement() {
    use super::RevocationOutcome::{Confirmed, NotNeeded, Unconfirmed};

    let acknowledged = json!({ "ok": true, "revoked": 1 });
    assert_eq!(
        revocation_outcome(true, Some((200, &acknowledged))),
        Confirmed(1)
    );
    let zero = json!({ "ok": true, "revoked": 0 });
    assert_eq!(revocation_outcome(true, Some((204, &zero))), Confirmed(0));

    // No committed session: nothing to revoke, and no claim either way.
    assert_eq!(revocation_outcome(false, None), NotNeeded);
    assert_eq!(
        revocation_outcome(false, Some((200, &acknowledged))),
        NotNeeded
    );

    // A committed session with no successful acknowledgement is unconfirmed.
    assert_eq!(revocation_outcome(true, None), Unconfirmed);

    for status in [100, 199, 300, 302, 400, 401, 500] {
        assert_eq!(
            revocation_outcome(true, Some((status, &acknowledged))),
            Unconfirmed,
            "status {status} was treated as a confirmed revocation"
        );
    }

    for body in [
        json!({ "ok": false, "revoked": 1 }),
        json!({ "revoked": 1 }),
        json!({ "ok": true }),
        json!({ "ok": true, "revoked": null }),
        json!({ "ok": true, "revoked": -1 }),
        json!({ "ok": true, "revoked": 2 }),
        json!({ "ok": true, "revoked": 1.0 }),
        json!({ "ok": true, "revoked": "1" }),
        json!({ "ok": "true", "revoked": 1 }),
        json!([{ "ok": true, "revoked": 1 }]),
        json!(true),
        Value::Null,
    ] {
        assert_eq!(
            revocation_outcome(true, Some((200, &body))),
            Unconfirmed,
            "malformed acknowledgement {body} was treated as confirmed"
        );
    }
}

#[test]
fn hosted_sign_out_payload_keeps_compat_keys_and_reports_the_outcome() {
    let confirmed = sign_out_payload(RevocationOutcome::Confirmed(1));
    assert_eq!(confirmed["ok"], json!(true));
    assert_eq!(confirmed["revoked"], json!(1));
    assert_eq!(confirmed["revocation"], json!("confirmed"));

    let unconfirmed = sign_out_payload(RevocationOutcome::Unconfirmed);
    assert_eq!(unconfirmed["ok"], json!(true));
    assert_eq!(unconfirmed["revoked"], json!(0));
    assert_eq!(unconfirmed["revocation"], json!("unconfirmed"));

    let not_needed = sign_out_payload(RevocationOutcome::NotNeeded);
    assert_eq!(not_needed["ok"], json!(true));
    assert_eq!(not_needed["revoked"], json!(0));
    assert_eq!(not_needed["revocation"], json!("not_needed"));

    for payload in [confirmed, unconfirmed, not_needed] {
        let object = payload.as_object().expect("object payload");
        assert_eq!(
            object.len(),
            3,
            "the sign-out payload must not grow extra keys"
        );
        let text = payload.to_string();
        assert!(!text.contains("http"));
        assert!(!text.contains("kelp.example.com"));
    }
}

/// Poison the guarded session mutex exactly as a panic inside a transition
/// would: take the lock, then unwind while still holding it. Entirely
/// synthetic — no credential, request, or network is involved.
fn poison_session_lock(bridge: &HostedBridge) {
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = bridge.session.lock().expect("unpoisoned session lock");
        panic!("synthetic hosted session-lock poison");
    }));
    assert!(
        poisoned.is_err(),
        "the probe must have panicked while holding the session lock"
    );
    assert!(
        bridge.session.lock().is_err(),
        "the session lock must now be poisoned"
    );
}

#[test]
fn a_poisoned_session_lock_refuses_sign_out_and_still_stops_the_streams() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().expect("hosted backend");
    publish(hosted, &bridge.streams, "csrf-old");
    let old = hosted
        .register_stream(&bridge.streams, "thread_1", 0, 1)
        .expect("registration");

    poison_session_lock(hosted);

    // The sign-out cannot clear the native session, so it is refused before a
    // receipt is built: no `ok:true`, no `not_needed`, no remote call. Before
    // the fix this path collapsed to `None` and answered `not_needed`.
    let error = bridge
        .take_hosted_session_for_sign_out(hosted)
        .expect_err("an unclearable session must not be reported as a sign-out");
    assert_eq!(error.code, "session_unavailable");
    assert_eq!(error.status, 500);
    assert!(!error.retryable);
    assert!(!error.message.to_lowercase().contains("poison"));
    assert!(!error.message.contains("https"));

    // A new attempt cannot be claimed either: the same lock owns the epoch.
    assert_eq!(
        hosted.begin_attempt().expect_err("epoch").code,
        "session_unavailable"
    );

    // Best effort: streams bound to the un-clearable session are still stopped,
    // even though the identity itself could not be swapped.
    assert!(
        *old.cancel_rx.borrow(),
        "the failed sign-out left the old stream running"
    );
    assert!(!bridge.streams.is_current("thread_1", old.registration));
}

#[test]
fn a_stale_completion_is_distinct_from_a_poisoned_session_lock() {
    let (bridge, streams) = hosted_bridge_with_streams();
    let stale = begin_epoch(&bridge);
    let _newer = begin_epoch(&bridge);
    assert_eq!(
        bridge.commit_session(&streams, stale, HostedBridge::client(), "late".into()),
        Err(CommitError::Stale)
    );
    assert!(snapshot_csrf(&bridge).is_none());

    poison_session_lock(&bridge);
    assert_eq!(
        bridge.commit_session(&streams, stale, HostedBridge::client(), "late".into()),
        Err(CommitError::Unavailable)
    );
}

#[test]
fn a_poisoned_commit_is_reported_as_a_session_failure_not_a_supersession() {
    let (bridge, streams) = hosted_bridge_with_streams();
    let url = reqwest::Url::parse("https://kelp.example.com/api/auth/session").expect("url");
    let app_url = reqwest::Url::parse("https://kelp.example.com/api/threads").expect("url");
    let jar = jar_with(
        &url,
        &[
            "session=session-0123456789; Path=/; SameSite=Lax; HttpOnly",
            "csrf=csrf-0123456789; Path=/; SameSite=Lax",
        ],
    );
    let body = json!({
        "ok": true,
        "session": { "csrf_token": "csrf-0123456789" },
    });

    let attempt = begin_epoch(&bridge);
    poison_session_lock(&bridge);
    let error = bridge
        .publish_sign_in(
            &streams,
            attempt,
            HostedBridge::client(),
            &jar,
            &url,
            &app_url,
            201,
            &body,
        )
        .expect_err("a poisoned session lock cannot publish");
    assert_eq!(error.code, "session_unavailable");
    assert_ne!(error.code, "sign_in_superseded");
}

#[test]
fn hosted_sign_out_and_a_newer_attempt_are_ordered_by_the_session_lock() {
    // Order 1: the sign-out transition completes first. A newer attempt then
    // claims its epoch from the post-sign-out session and publishes into the
    // fresh slot; the earlier sign-out can no longer drop it, because its epoch
    // bump and its swap are one critical section.
    let (bridge, streams) = hosted_bridge_with_streams();
    publish(&bridge, &streams, "csrf-old");
    let before = guarded_epoch(&bridge);
    let (captured_client, captured_csrf) = bridge
        .take_session_for_sign_out(&streams)
        .expect("sign-out")
        .revocation
        .expect("committed session");
    assert_eq!(captured_csrf, "csrf-old");
    assert!(snapshot_csrf(&bridge).is_none());
    // The replacement client was built before the critical section and is a
    // real, usable unsigned identity, not a placeholder.
    let (fresh_client, fresh_csrf) = bridge.snapshot(2).expect("healthy session");
    assert!(fresh_csrf.is_none());
    assert!(fresh_client
        .get("https://kelp.example.com/api/threads")
        .build()
        .is_ok());
    assert_eq!(
        guarded_epoch(&bridge),
        before + 1,
        "the sign-out must advance the epoch inside the guarded session"
    );

    // A second sign-out clears again but has no session to revoke.
    let cleared = bridge
        .take_session_for_sign_out(&streams)
        .expect("second sign-out");
    assert_eq!(cleared.generation, 3);
    assert!(cleared.revocation.is_none());

    let newer = begin_epoch(&bridge);
    assert_eq!(guarded_epoch(&bridge), newer);
    assert_eq!(
        bridge.commit_session(&streams, newer, captured_client, "csrf-new".into()),
        Ok(4)
    );
    assert_eq!(
        snapshot_csrf(&bridge).as_deref(),
        Some("csrf-new"),
        "a sign-in begun after the sign-out was clobbered by it"
    );

    // Order 2: the publication happens first. The sign-out then captures
    // exactly that session, leaves the slot unsigned, and invalidates the
    // attempt so it cannot publish again.
    let (bridge, streams) = hosted_bridge_with_streams();
    let published = begin_epoch(&bridge);
    assert_eq!(
        bridge.commit_session(
            &streams,
            published,
            HostedBridge::client(),
            "csrf-new".into()
        ),
        Ok(1)
    );
    let (_client, csrf) = bridge
        .take_session_for_sign_out(&streams)
        .expect("sign-out")
        .revocation
        .expect("committed session");
    assert_eq!(csrf, "csrf-new");
    assert!(snapshot_csrf(&bridge).is_none());
    assert_eq!(
        bridge.commit_session(&streams, published, HostedBridge::client(), "late".into()),
        Err(CommitError::Stale)
    );
}

/// Poison the stream registry mutex the same way: hold the guard and unwind.
/// Used to prove the drain/refusal behaviour when the registry itself is the
/// poisoned lock.
fn poison_registry_lock(streams: &StreamRegistry) {
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = streams.current.lock().expect("unpoisoned registry lock");
        panic!("synthetic hosted stream-registry poison");
    }));
    assert!(
        poisoned.is_err(),
        "the probe must have panicked while holding the registry lock"
    );
    assert!(
        streams.current.lock().is_err(),
        "the registry lock must now be poisoned"
    );
}

#[test]
fn a_healthy_unsigned_snapshot_still_uses_the_committed_client() {
    let (bridge, _streams) = hosted_bridge_with_streams();
    let (client, csrf) = bridge.snapshot(0).expect("healthy session lock");

    // Genuinely unsigned: no CSRF half, but a usable client. The ordinary REST
    // path is unchanged — the request reaches the server and gets its 401
    // rather than being refused locally.
    assert!(csrf.is_none());
    assert!(
        client
            .get("https://kelp.example.com/api/threads")
            .build()
            .is_ok(),
        "the healthy unsigned snapshot must still carry a usable client"
    );
}

#[test]
fn a_poisoned_snapshot_is_a_local_refusal_not_an_unsigned_request() {
    let (bridge, streams) = hosted_bridge_with_streams();
    publish(&bridge, &streams, "csrf-old");
    poison_session_lock(&bridge);

    // Before the fix this yielded a fresh unsigned client, so an ordinary REST
    // call was sent unauthenticated instead of refused. The refusal must be
    // local, fixed, and non-retryable — never a transport error and never a
    // request.
    let error = bridge
        .snapshot(1)
        .expect_err("a poisoned session lock must not yield an unsigned client");
    assert_eq!(error.code, "session_unavailable");
    assert_eq!(error.status, 500);
    assert!(!error.retryable);
    assert_ne!(error.code, "transport");
}

#[test]
fn hosted_metadata_and_close_fail_closed_on_poison() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().unwrap();
    let live = hosted
        .register_stream(&bridge.streams, "thread_1", 0, 0)
        .unwrap();
    poison_session_lock(hosted);
    assert_eq!(
        bridge.hosted_session_generation().unwrap_err().code,
        "session_unavailable",
    );
    assert_eq!(
        hosted
            .close_stream(&bridge.streams, "thread_1", 0)
            .unwrap_err()
            .code,
        "session_unavailable",
    );
    assert!(!*live.cancel_rx.borrow());

    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().unwrap();
    poison_registry_lock(&bridge.streams);
    let error = hosted
        .close_stream(&bridge.streams, "thread_1", 0)
        .unwrap_err();
    assert_eq!(error.code, "stream_registry_unavailable");
    assert!(!error.retryable);
    assert_eq!(
        hosted
            .close_stream(&bridge.streams, "thread_1", 1)
            .unwrap_err()
            .code,
        "hosted_session_changed",
    );
}

#[test]
fn stream_registration_is_refused_locally_and_never_as_transport() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().expect("hosted backend");
    publish(hosted, &bridge.streams, "csrf-old");

    // Healthy: accepted, and bound to the committed session.
    let live = hosted
        .register_stream(&bridge.streams, "thread_1", 17, 1)
        .expect("registration");
    assert_eq!(live.session_generation, 1);
    assert_eq!(
        live.url.as_str(),
        "https://kelp.example.com/api/threads/thread_1/stream?after=17",
    );
    assert!(bridge.streams.is_current("thread_1", live.registration));

    // Poisoned session lock: the stream open is refused before any task is
    // spawned, with the same fixed session refusal as every other path.
    poison_session_lock(hosted);
    let error = hosted
        .register_stream(&bridge.streams, "thread_2", 0, 1)
        .expect_err("a poisoned session lock must refuse the stream");
    assert_eq!(error.code, "session_unavailable");
    assert!(!error.retryable);
    assert_ne!(error.code, "transport");
}

#[test]
fn a_poisoned_registry_refuses_stream_open_with_a_fixed_error() {
    let bridge = Bridge::hosted_with_server(Some("https://kelp.example.com"));
    let hosted = bridge.hosted().expect("hosted backend");
    let live = hosted
        .register_stream(&bridge.streams, "thread_1", 0, 0)
        .expect("registration");
    poison_registry_lock(&bridge.streams);

    let error = hosted
        .register_stream(&bridge.streams, "thread_2", 0, 0)
        .expect_err("a poisoned registry must refuse the stream");
    assert_eq!(error.code, "stream_registry_unavailable");
    assert_eq!(error.status, 500);
    assert!(!error.retryable);
    assert_ne!(error.code, "transport");

    // The registration from before the poison owns its slot but can no longer
    // emit: a poisoned registry is never used for ownership checks.
    let emitted = AtomicUsize::new(0);
    assert!(!bridge
        .streams
        .emit_if_current("thread_1", live.registration, || {
            emitted.fetch_add(1, Ordering::SeqCst);
        }));
    assert_eq!(emitted.load(Ordering::SeqCst), 0);
}

#[test]
fn a_poisoned_registry_still_drains_cancellation_without_accepting_new_streams() {
    let streams = StreamRegistry::new();
    let (_first, first_rx) = streams.start("t1", None).expect("first registration");
    let (_second, second_rx) = streams.start("t2", None).expect("second registration");
    poison_registry_lock(&streams);

    // Taking the poisoned guard is safe here because the drain only sends
    // cancellation and empties the map: `start` keeps refusing and
    // `emit_if_current` keeps suppressing, so the registry is never used for
    // accepting or emitting after the poison.
    streams.cancel_all();
    assert!(
        *first_rx.borrow(),
        "the poisoned drain left the first stream running"
    );
    assert!(
        *second_rx.borrow(),
        "the poisoned drain left the second stream running"
    );
    assert!(
        streams.start("t3", None).is_none(),
        "a poisoned registry accepted a new stream"
    );
    let drained = match streams.current.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    assert!(
        drained.is_empty(),
        "the poisoned drain left registrations behind"
    );
}

#[test]
fn hosted_unsigned_requests_omit_the_csrf_header() {
    assert!(csrf_header(None).is_none());

    let header = csrf_header(Some("csrf-0123456789")).expect("signed request header");
    assert!(header.is_sensitive());
    assert_eq!(header.to_str().expect("ascii"), "csrf-0123456789");

    for bad in ["", "bad value", "line\nbreak"] {
        assert!(
            csrf_header(Some(bad)).is_none(),
            "accepted malformed csrf {bad:?}"
        );
    }
}

#[test]
fn hosted_sign_in_requires_the_cookies_on_app_routes_too() {
    let sign_in_url =
        reqwest::Url::parse("https://kelp.example.com/api/auth/session").expect("sign-in url");
    let app_url = reqwest::Url::parse("https://kelp.example.com/api/threads").expect("app url");

    // Scoped to the auth subtree: readable for the sign-in route itself, but
    // absent for `/api/threads`, so publication must fail closed.
    let scoped = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/api/auth; SameSite=Lax; HttpOnly",
            "csrf=csrf-0123456789; Path=/api/auth; SameSite=Lax",
        ],
    );
    assert!(accepted_cookies_for_url(&scoped, &sign_in_url).is_ok());
    let error = accepted_session_cookies(&scoped, &sign_in_url, &app_url)
        .expect_err("auth-scoped cookies must not publish");
    assert_eq!(error.status, 502);
    assert_eq!(error.code, "invalid_response");

    // `/api` covers both routes; this is the ordinary server shape.
    let api_scoped = jar_with(
        &sign_in_url,
        &[
            "session=session-0123456789; Path=/api; SameSite=Lax; HttpOnly",
            "csrf=csrf-0123456789; Path=/api; SameSite=Lax",
        ],
    );
    assert!(accepted_session_cookies(&api_scoped, &sign_in_url, &app_url).is_ok());
}

#[test]
fn local_stream_feed_bounds_an_incomplete_frame() {
    let mut buffer = String::new();
    let chunk = vec![b'x'; LOCAL_STREAM_FRAME_LIMIT + 4096];
    let mut frames = 0;
    assert!(feed_local_stream(
        &mut buffer,
        &chunk,
        LOCAL_STREAM_FRAME_LIMIT,
        |_| frames += 1,
    ));
    assert_eq!(frames, 0);
    assert!(
        buffer.len() <= LOCAL_STREAM_FRAME_LIMIT + 1,
        "retained {} bytes",
        buffer.len()
    );
}

#[test]
fn local_stream_feed_drains_complete_frames() {
    let mut buffer = String::new();
    let mut frames = Vec::new();
    assert!(!feed_local_stream(
        &mut buffer,
        b"data: one\n\ndata: two\n\n",
        LOCAL_STREAM_FRAME_LIMIT,
        |frame| frames.push(frame.to_string()),
    ));
    assert_eq!(frames, vec!["data: one\n\n", "data: two\n\n"]);
    assert!(buffer.is_empty());
}

#[test]
fn local_stream_feed_completes_a_frame_split_across_chunks() {
    let mut buffer = String::new();
    let mut frames = 0;
    assert!(!feed_local_stream(&mut buffer, b"data: split\n", 16, |_| {
        frames += 1
    }));
    assert!(!feed_local_stream(&mut buffer, b"\n", 16, |_| frames += 1));
    assert_eq!(frames, 1);
    assert!(buffer.is_empty());
}
