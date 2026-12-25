//! Actual neutral loopback response persistence regression.
//! A server deliberately leaves the first HTTP/1.0 socket open after a
//! length-delimited response *without* Connection: keep-alive, solely to
//! observe whether the client attempts another request on a connection that
//! should not be persistent by default. The second test uses a normal server
//! that actually closes every HTTP/1.0 response.
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use render_net::{BatchOptions, CancelToken, FetchConfig, FetchRequest, HttpTransport, Url};

fn read_request(stream: &mut TcpStream) -> String {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
        assert!(bytes.len() < 65_536);
    }
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

fn transport() -> HttpTransport {
    HttpTransport::with_proxy(
        FetchConfig {
            timeout: Duration::from_secs(3),
            ..FetchConfig::default()
        },
        None,
    )
}

fn observe_persistence(version: &str, fields: &[&str]) -> bool {
    let version = version.to_owned();
    let fields: Vec<String> = fields.iter().map(|field| (*field).to_owned()).collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!(
        "http://{}/resource",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut first), "GET /resource HTTP/1.1");
        write!(first, "{version} 200 OK\r\nContent-Length: 2\r\n").unwrap();
        for field in fields {
            write!(first, "Connection: {field}\r\n").unwrap();
        }
        first.write_all(b"\r\nok").unwrap();
        first.set_nonblocking(true).unwrap();
        listener.set_nonblocking(true).unwrap();
        let started = Instant::now();
        let mut observed = false;
        let mut old_closed = false;
        let mut probe = [0];
        let mut second = loop {
            if !old_closed {
                match first.peek(&mut probe) {
                    Ok(0) => old_closed = true,
                    Ok(_) => {
                        observed = true;
                        break first;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                        old_closed = true;
                    }
                    Err(error) => panic!("old socket peek: {error}"),
                }
            }
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("accept: {error}"),
            }
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(read_request(&mut second), "GET /resource HTTP/1.1");
        second
            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
        observed
    });
    let transport = transport();
    for _ in 0..2 {
        assert_eq!(
            transport
                .fetch(&FetchRequest::get(url.clone()), &CancelToken::default())
                .unwrap()
                .body,
            b"ok"
        );
    }
    server.join().unwrap()
}

#[test]
fn actual_http10_default_close_and_explicit_keepalive() {
    for (version, fields, expected) in [
        ("HTTP/1.0", &[][..], false),
        ("HTTP/1.0", &["Keep-Alive"][..], true),
        ("HTTP/1.0", &["other, KEEP-ALIVE"][..], true),
        ("HTTP/1.0", &["keep-alive", "CLOSE"][..], false),
        ("HTTP/1.0", &["Close, keep-alive"][..], false),
        ("HTTP/1.0", &["close"][..], false),
        ("HTTP/1.1", &[][..], true),
        ("HTTP/1.1", &["keep-alive"][..], true),
        ("HTTP/1.1", &["keep-alive, Close"][..], false),
    ] {
        assert_eq!(
            observe_persistence(version, fields),
            expected,
            "{version} {fields:?}"
        );
    }
}

#[test]
fn ordinary_http10_close_without_explicit_connection_header_batch() {
    const COUNT: usize = 80;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let (done, finished) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        let mut last = Instant::now();
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    last = Instant::now();
                    let request = read_request(&mut stream);
                    let path = request.split_ascii_whitespace().nth(1).unwrap();
                    // Real default-close behavior: HTTP/1.0 response contains
                    // Content-Length, no Connection header, then socket closes.
                    write!(
                        stream,
                        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                        path.len()
                    )
                    .unwrap();
                    stream.write_all(path.as_bytes()).unwrap();
                    seen.push(request);
                    drop(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if finished.try_recv().is_ok() {
                        return seen;
                    }
                    assert!(last.elapsed() < Duration::from_secs(8));
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("accept: {error}"),
            }
        }
    });
    let requests = (0..COUNT)
        .map(|i| FetchRequest::get(base.join(&format!("asset-{i}")).unwrap()))
        .collect();
    let results =
        transport().fetch_batch(requests, &BatchOptions::default(), &CancelToken::default());
    done.send(()).unwrap();
    let seen = server.join().unwrap();
    let mut failures = 0;
    for (i, response) in results.into_iter().enumerate() {
        match response {
            Ok(response) => assert_eq!(response.body, format!("/asset-{i}").as_bytes()),
            Err(error) => {
                failures += 1;
                eprintln!("HTTP10_DEFAULT_CLOSE_BATCH failure index={i}: {error}");
            }
        }
    }
    eprintln!(
        "HTTP10_DEFAULT_CLOSE_BATCH expected={COUNT} connections={} failures={failures}",
        seen.len()
    );
    assert_eq!(seen.len(), COUNT, "exactly one request per resource");
    assert_eq!(failures, 0);
}

#[test]
fn persistence_fix_does_not_replay_post_or_partial_response_body() {
    for post in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "http://{}/resource",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (done, finished) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let line = read_request(&mut first);
            if post {
                assert_eq!(line, "POST /resource HTTP/1.1");
                // Body fully consumed before the peer disconnects.
                let mut body = [0; 8];
                first.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"mutation");
            } else {
                assert_eq!(line, "GET /resource HTTP/1.1");
                first
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 8\r\n\r\nabc")
                    .unwrap();
            }
            drop(first);
            listener.set_nonblocking(true).unwrap();
            let start = Instant::now();
            loop {
                match listener.accept() {
                    Ok((mut extra, _)) => {
                        let _ = read_request(&mut extra);
                        extra.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
                        return true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("accept: {error}"),
                }
                if finished.try_recv().is_ok() {
                    return false;
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(2));
            }
        });
        let request = if post {
            FetchRequest::post(url).with_body(b"mutation".to_vec())
        } else {
            FetchRequest::get(url)
        };
        let result = transport().fetch(&request, &CancelToken::default());
        done.send(()).unwrap();
        assert!(!server.join().unwrap(), "unexpected replay");
        let error = result.unwrap_err();
        if !post {
            assert_eq!(error.phase(), Some(render_net::FetchPhase::BodyTransfer));
        }
    }
}
