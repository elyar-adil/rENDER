//! Exercise content negotiation through the real TLS, HPACK and DATA paths.

use std::io::Write as _;
use std::thread::JoinHandle;

use flate2::{Compression, write::GzEncoder};

use super::{
    CancelToken, FetchConfig, FetchError, FetchRequest, Frame, HeaderField, StreamId, TestH2Server,
    Url, field, spawn_tls_server, test_server_config, test_transport, test_transport_with_config,
};
use crate::transport::{ByteRange, header_text};

fn serve_h2(handler: impl FnOnce(&mut TestH2Server) + Send + 'static) -> (Url, JoinHandle<()>) {
    let (address, server) = spawn_tls_server(
        test_server_config(&["h2"]),
        vec![Box::new(move |stream, config| {
            let mut server = TestH2Server::new(stream, &config);
            assert_eq!(server.handshake().as_deref(), Some("h2"));
            handler(&mut server);
        })],
    );
    (Url::parse(&format!("https://{address}/")).unwrap(), server)
}

fn send_gzip(server: &mut TestH2Server, stream: StreamId, plain: &[u8]) {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(plain).unwrap();
    let wire = encoder.finish().unwrap();
    let block = server.encoder.encode(&[
        HeaderField::new(":status", "200"),
        HeaderField::new("content-type", "text/html; charset=utf-8"),
        HeaderField::new("content-encoding", "gzip"),
        HeaderField::new("content-length", wire.len().to_string()),
        HeaderField::new("etag", "\"v1\""),
    ]);
    server.write_frame(&Frame::headers(stream, false, true, None, block));
    server.write_frame(&Frame::data(stream, true, wire));
    server.drain_window_updates(1);
}

#[test]
fn h2_decodes_gzip_even_when_the_origin_ignores_identity() {
    const HTML: &[u8] = b"<!doctype html><title>Compressed document</title>";
    let (url, server) = serve_h2(|server| {
        let (first, headers) = server.read_request();
        assert_eq!(field(&headers, "accept-encoding"), Some(&b"identity"[..]));
        send_gzip(server, first, HTML);

        let (second, headers) = server.read_request();
        assert_ne!(first, second);
        let accepted = std::str::from_utf8(field(&headers, "accept-encoding").unwrap()).unwrap();
        assert!(accepted.split(',').any(|name| name.trim() == "gzip"));
        server.send_response(second, 200, b"next");
        server.drain_window_updates(1);
    });
    let transport = test_transport();
    let request = FetchRequest::get(url.clone())
        .for_document_navigation()
        .with_header("Accept-Encoding", "identity");
    let response = transport.fetch(&request, &CancelToken::default()).unwrap();
    assert_eq!(response.body, HTML);
    assert_eq!(response.content_type.unwrap().media_type, "text/html");
    assert_eq!(header_text(&response.headers, "etag"), Some("\"v1\""));
    assert_eq!(header_text(&response.headers, "content-encoding"), None);
    assert_eq!(header_text(&response.headers, "content-length"), None);

    let next = FetchRequest::get(url.join("next").unwrap());
    let response = transport.fetch(&next, &CancelToken::default()).unwrap();
    assert_eq!(response.body, b"next");
    server.join().expect("reused TLS connection");
}

#[test]
fn h2_enforces_decoded_size_after_a_small_gzip_transfer() {
    let (url, server) = serve_h2(|server| {
        let (stream, _) = server.read_request();
        send_gzip(server, stream, &[b'a'; 4096]);
    });
    let transport = test_transport_with_config(FetchConfig {
        max_body_bytes: 256,
        ..FetchConfig::default()
    });
    let error = transport
        .fetch(&FetchRequest::get(url), &CancelToken::default())
        .expect_err("the decoded document exceeds the transfer limit");
    assert_eq!(
        error.into_inner(),
        FetchError::BodyLimitExceeded { limit: 256 }
    );
    server.join().expect("TLS server");
}

#[test]
fn h2_media_range_requests_default_to_identity() {
    let (url, server) = serve_h2(|server| {
        let (stream, headers) = server.read_request();
        assert_eq!(field(&headers, "range"), Some(&b"bytes=10-13"[..]));
        assert_eq!(field(&headers, "accept-encoding"), Some(&b"identity"[..]));
        let block = server.encoder.encode(&[
            HeaderField::new(":status", "206"),
            HeaderField::new("content-range", "bytes 10-13/32"),
            HeaderField::new("content-length", "4"),
        ]);
        server.write_frame(&Frame::headers(stream, false, true, None, block));
        server.write_frame(&Frame::data(stream, true, b"abcd".to_vec()));
        server.drain_window_updates(1);
    });
    let request = FetchRequest::get(url).with_byte_range(ByteRange::inclusive(10, 13).unwrap());
    let response = test_transport()
        .fetch(&request, &CancelToken::default())
        .unwrap();
    assert_eq!(response.status.as_u16(), 206);
    assert_eq!(response.body, b"abcd");
    assert_eq!(
        header_text(&response.headers, "content-range"),
        Some("bytes 10-13/32")
    );
    assert_eq!(header_text(&response.headers, "content-length"), Some("4"));
    server.join().expect("TLS server");
}

#[test]
fn h2_head_and_not_modified_keep_the_encoded_representation_metadata() {
    let (url, server) = serve_h2(|server| {
        for (method, status) in [("HEAD", "200"), ("GET", "304")] {
            let (stream, headers) = server.read_request();
            assert_eq!(field(&headers, ":method"), Some(method.as_bytes()));
            let block = server.encoder.encode(&[
                HeaderField::new(":status", status),
                HeaderField::new("content-encoding", "gzip"),
                HeaderField::new("content-length", "123"),
                HeaderField::new("etag", "\"v1\""),
            ]);
            server.write_frame(&Frame::headers(stream, true, true, None, block));
        }
    });
    let transport = test_transport();
    for (request, status) in [
        (FetchRequest::head(url.clone()), 200),
        (FetchRequest::get(url).with_etag("\"v1\""), 304),
    ] {
        let response = transport.fetch(&request, &CancelToken::default()).unwrap();
        assert_eq!(response.status.as_u16(), status);
        assert_eq!(response.body, [] as [u8; 0]);
        assert_eq!(
            header_text(&response.headers, "content-encoding"),
            Some("gzip")
        );
        assert_eq!(
            header_text(&response.headers, "content-length"),
            Some("123")
        );
    }
    server.join().expect("TLS server");
}
