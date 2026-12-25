use http::{Request, Response, StatusCode, Version};

use crate::CloseReason;
use crate::client::test::scenario::write_response;

use super::scenario::Scenario;

#[test]
fn reuse_without_send_body() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(Response::new(()))
        .recv_body("hello", false)
        .build();

    let call = scenario.to_cleanup();

    assert!(!call.must_close_connection());
}

#[test]
fn reuse_with_send_body() {
    let scenario = Scenario::builder()
        .post("https://a.test")
        .send_body("hi", false)
        .response(Response::new(()))
        .recv_body("hello", false)
        .build();

    let call = scenario.to_cleanup();

    assert!(!call.must_close_connection());
}

#[test]
fn reuse_without_recv_body() {
    let scenario = Scenario::builder()
        .head("https://a.test")
        .response(Response::new(()))
        .build();

    let call = scenario.to_cleanup();

    assert!(!call.must_close_connection());
}

#[test]
fn reuse_after_redirect() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .redirect(StatusCode::FOUND, "https://b.test")
        .build();

    let call = scenario.to_cleanup();

    assert!(!call.must_close_connection());
}

#[test]
fn close_due_to_http10() {
    let scenario = Scenario::builder()
        .request(
            Request::get("https://a.test")
                .version(Version::HTTP_10)
                .body(())
                .unwrap(),
        )
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert_eq!(
        *inner.close_reason.first().unwrap(),
        CloseReason::CloseDelimitedBody
    );

    assert!(call.must_close_connection());
}

#[test]
fn close_due_to_client_connection_close() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .header("connection", "close")
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert_eq!(
        *inner.close_reason.first().unwrap(),
        CloseReason::ClientConnectionClose
    );

    assert!(call.must_close_connection());
}

#[test]
fn close_due_to_server_connection_close() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(
            Response::builder()
                .header("connection", "close")
                .body(())
                .unwrap(),
        )
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert_eq!(
        *inner.close_reason.first().unwrap(),
        CloseReason::ServerConnectionClose
    );

    assert!(call.must_close_connection());
}

#[test]
fn close_due_to_not_100_continue() {
    let scenario = Scenario::builder()
        .post("https://q.test")
        .header("expect", "100-continue")
        .send_body("hi", false)
        .build();

    let mut call = scenario.to_await_100();

    let input = write_response(
        &Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(())
            .unwrap(),
    );
    call.try_read_100(&input).unwrap();

    let inner = call.inner();
    assert_eq!(
        *inner.close_reason.first().unwrap(),
        CloseReason::Not100Continue
    );
}

#[test]
fn close_due_to_close_delimited_body() {
    // no content-length or transfer-encoding
    let scenario = Scenario::builder().get("https://a.test").build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert_eq!(
        *inner.close_reason.first().unwrap(),
        CloseReason::CloseDelimitedBody
    );

    assert!(call.must_close_connection());
}

// Connection options are comma-separated tokens compared case-insensitively.
// https://www.rfc-editor.org/rfc/rfc9110#section-7.6.1

#[test]
fn close_due_to_server_connection_close_capitalized() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(
            Response::builder()
                .header("connection", "Close")
                .body(())
                .unwrap(),
        )
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert!(
        inner
            .close_reason
            .contains(&CloseReason::ServerConnectionClose)
    );

    assert!(call.must_close_connection());
}

#[test]
fn close_due_to_server_connection_close_in_list() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(
            Response::builder()
                .header("connection", "keep-alive, close")
                .body(())
                .unwrap(),
        )
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert!(
        inner
            .close_reason
            .contains(&CloseReason::ServerConnectionClose)
    );

    assert!(call.must_close_connection());
}

#[test]
fn close_due_to_client_connection_close_capitalized() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .header("connection", "Close")
        .build();

    let call = scenario.to_cleanup();
    let inner = call.inner();
    assert!(
        inner
            .close_reason
            .contains(&CloseReason::ClientConnectionClose)
    );

    assert!(call.must_close_connection());
}

// Backport the upstream HTTP/1.0 response-persistence tests, extended to
// repeated fields, contradictory token order, and HTTP/1.1 controls.
#[test]
fn http10_and_http11_response_connection_persistence() {
    for (version, connections, expected_close) in [
        (Version::HTTP_10, &[][..], true),
        (Version::HTTP_10, &["Keep-Alive"][..], false),
        (Version::HTTP_10, &["other, KEEP-ALIVE"][..], false),
        (Version::HTTP_10, &["keep-alive, close"][..], true),
        (Version::HTTP_10, &["CLOSE", "keep-alive"][..], true),
        (Version::HTTP_10, &["keep-alive", "Close"][..], true),
        (Version::HTTP_10, &["other"][..], true),
        (Version::HTTP_11, &[][..], false),
        (Version::HTTP_11, &["Keep-Alive"][..], false),
        (Version::HTTP_11, &["other, CLOSE"][..], true),
        (Version::HTTP_11, &["keep-alive", "close"][..], true),
    ] {
        let mut response = Response::builder().version(version);
        for field in connections {
            response = response.header("connection", *field);
        }
        let scenario = Scenario::builder()
            .get("https://a.test")
            .response(response.body(()).unwrap())
            .recv_body("ok", false)
            .build();
        assert_eq!(
            scenario.to_cleanup().must_close_connection(),
            expected_close,
            "{version:?} {connections:?}"
        );
    }
}

#[test]
fn http10_response_without_body_must_close() {
    for method in [http::Method::HEAD, http::Method::GET] {
        let status = if method == http::Method::HEAD {
            StatusCode::OK
        } else {
            StatusCode::NO_CONTENT
        };
        let scenario = Scenario::builder()
            .request(
                Request::builder()
                    .method(method)
                    .uri("https://a.test")
                    .body(())
                    .unwrap(),
            )
            .response(
                Response::builder()
                    .version(Version::HTTP_10)
                    .status(status)
                    .body(())
                    .unwrap(),
            )
            .build();
        let call = scenario.to_cleanup();
        assert!(call.must_close_connection());
        assert_eq!(
            call.close_reason(),
            Some("server sent HTTP/1.0 without keep-alive")
        );
    }
}

#[test]
fn http10_zero_length_redirect_must_not_reuse_connection() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(
            Response::builder()
                .version(Version::HTTP_10)
                .status(StatusCode::FOUND)
                .header("location", "https://a.test/next")
                .header("content-length", "0")
                .body(())
                .unwrap(),
        )
        .build();
    assert!(scenario.to_cleanup().must_close_connection());
}

#[test]
fn http10_keepalive_does_not_override_close_delimited_body() {
    let scenario = Scenario::builder()
        .get("https://a.test")
        .response(
            Response::builder()
                .version(Version::HTTP_10)
                .header("connection", "keep-alive")
                .body(())
                .unwrap(),
        )
        .build();
    assert!(scenario.to_cleanup().must_close_connection());
}

#[test]
fn informational_response_does_not_set_the_final_persistence_disposition() {
    let scenario = Scenario::builder().get("https://a.test").build();
    let mut call = scenario.to_recv_response();
    let early = write_response(
        &Response::builder()
            .status(StatusCode::EARLY_HINTS)
            .header("connection", "close")
            .body(())
            .unwrap(),
    );
    let (_, response) = call.try_response(&early, false).unwrap();
    assert!(response.is_none());
    assert!(call.inner().close_reason.is_empty());
    let final_response = write_response(
        &Response::builder()
            .version(Version::HTTP_10)
            .header("content-length", "0")
            .body(())
            .unwrap(),
    );
    let (_, response) = call.try_response(&final_response, false).unwrap();
    assert!(response.is_some());
    assert!(
        call.inner()
            .close_reason
            .contains(&CloseReason::Http10DefaultClose)
    );
}
