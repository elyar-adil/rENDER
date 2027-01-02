//! End-to-end test for the offscreen page runner.
//!
//! The fixture is served by a loopback HTTP server, so the same run proves
//! navigation, external CSS, an external classic script, a script-issued
//! `fetch()`, and an external image. The runner is executed as a process; the
//! assertions read the PNG header and the dumped DOM, so nothing inspects an
//! internal shortcut instead of the delivered artifact.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PAGE: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>headless fixture</title>
<link rel="stylesheet" href="/style.css">
</head>
<body>
<h1 id="title">headless fixture</h1>
<p id="status">no-js</p>
<img id="dot" src="/dot.svg" width="8" height="8">
<div id="box"></div>
<script src="/app.js"></script>
</body>
</html>"#;

const STYLE: &str = r"
@font-face { font-family: MissingFace; src: url('/missing.woff2'); }
html, body { margin: 0; padding: 0; }
#box { position: absolute; left: 10px; top: 100px; width: 40px; height: 20px; background-color: #123456; }
#title { color: #aa0000; font-size: 20px; font-family: MissingFace; }
";

const SCRIPT: &str = r"
document.getElementById('status').textContent = 'js-start';
fetch('/data.json').then(function (response) { return response.text(); }).then(function (text) {
  var value = JSON.parse(text).value;
  document.getElementById('status').textContent = 'js-' + value;
});
";

const DATA: &str = r#"{"value":"ok"}"#;

const IMAGE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect x="0" y="0" width="8" height="8" fill="#00aa00"/></svg>"##;

const LOCATION_FIRST: &str = r#"<!doctype html>
<html><head><title>first</title></head>
<body><p id="doc">first document</p>
<script>location.href = '/next';</script>
</body></html>"#;

const LOCATION_NEXT: &str = r#"<!doctype html>
<html><head><title>next</title></head>
<body><p id="doc">next document</p>
<script>document.getElementById('doc').textContent = 'second-script-ran';</script>
</body></html>"#;

const META_FIRST: &str = r#"<!doctype html>
<html><head><meta http-equiv="refresh" content="0; url=/next-meta"></head>
<body><p id="doc">meta refresh source</p></body></html>"#;

const META_NEXT: &str = r#"<!doctype html>
<html><head><title>meta target</title></head>
<body><p id="doc">meta target</p></body></html>"#;

const DOMCONTENTLOADED_FIRST: &str = r#"<!doctype html>
<html><body><p id="doc">loading</p>
<script>
document.addEventListener('DOMContentLoaded', function () {
  location.assign('/next-dcl');
});
</script></body></html>"#;

const DOMCONTENTLOADED_NEXT: &str = r#"<!doctype html>
<html><body><p id="doc">dcl target</p></body></html>"#;

const TIMER_NAV_FIRST: &str = r#"<!doctype html>
<html><body><p id="doc">timer source</p>
<script>setTimeout(function () { location.replace('/next-timer'); }, 0);</script>
</body></html>"#;

const TIMER_NAV_NEXT: &str = r#"<!doctype html>
<html><body><p id="doc">timer target</p></body></html>"#;

const FORM_FIRST: &str = r#"<!doctype html>
<html><body>
<form id="search" action="/next-form" method="get">
  <input name="q" value="rust">
</form>
<script>document.getElementById('search').submit();</script>
</body></html>"#;

const FORM_NEXT: &str = r#"<!doctype html>
<html><body><p id="doc">form target</p></body></html>"#;

const OPEN_FIRST: &str = r#"<!doctype html>
<html><body><p id="doc">open source</p>
<script>window.open('/next-open', '_self');</script>
</body></html>"#;

const OPEN_NEXT: &str = r#"<!doctype html>
<html><body><p id="doc">open target</p></body></html>"#;

const META_LOOP: &str = r#"<!doctype html>
<html><head><meta http-equiv="refresh" content="0; url=/loop"></head>
<body><p id="doc">loop</p></body></html>"#;

const SLOW_TIMER: &str = r#"<!doctype html>
<html><body><p id="out">before</p>
<script>
setTimeout(function () {
  document.getElementById('out').textContent = 'after-two-seconds';
}, 2000);
</script></body></html>"#;

const IMAGE_AFTER_DEADLINE: &str = r#"<!doctype html>
<html><body style="margin:0">
<img id="dot" src="/dot.svg" width="16" height="16">
<script>
var start = Date.now();
while (Date.now() - start < 300) {}
</script>
</body></html>"#;

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: &'static [u8],
}

impl Response {
    const fn ok(content_type: &'static str, body: &'static [u8]) -> Self {
        Self {
            status: "200 OK",
            content_type,
            body,
        }
    }
}

struct TestServer {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(routes: HashMap<&'static str, Response>) -> Self {
        Self::with_handler(move |stream, path, _| serve(stream, &routes, path))
    }

    fn with_handler(mut handler: impl FnMut(TcpStream, &str, &str) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
        let address = listener.local_addr().expect("fixture address");
        listener
            .set_nonblocking(true)
            .expect("fixture listener non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let path = request.split_whitespace().nth(1).unwrap_or("/");
                        handler(stream, path, &request);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1_024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.extend_from_slice(&buffer[..count]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn serve(stream: TcpStream, routes: &HashMap<&'static str, Response>, path: &str) {
    let response = routes.get(path).unwrap_or(&Response {
        status: "404 Not Found",
        content_type: "text/plain",
        body: b"not found",
    });
    reply(
        stream,
        response.status,
        response.content_type,
        "",
        response.body,
    );
}

fn reply(mut stream: TcpStream, status: &str, mime: &str, extra: &str, body: &[u8]) {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(headers.as_bytes());
    let _ = stream.write_all(body);
}

fn fixture_routes() -> HashMap<&'static str, Response> {
    HashMap::from([
        (
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        ),
        ("/style.css", Response::ok("text/css", STYLE.as_bytes())),
        (
            "/app.js",
            Response::ok("text/javascript", SCRIPT.as_bytes()),
        ),
        (
            "/data.json",
            Response::ok("application/json", DATA.as_bytes()),
        ),
        ("/dot.svg", Response::ok("image/svg+xml", IMAGE.as_bytes())),
    ])
}

fn scratch_directory(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "render-headless-{name}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("scratch directory");
    path
}

fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert!(
        bytes.len() > 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "output is a PNG"
    );
    assert_eq!(&bytes[12..16], b"IHDR", "PNG starts with an IHDR chunk");
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width bytes"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height bytes"));
    (width, height)
}

fn png_pixel(bytes: &[u8], x: u32, y: u32) -> [u8; 4] {
    let image = image_codec::load_from_memory_with_format(bytes, image_codec::ImageFormat::Png)
        .expect("output decodes as PNG");
    let rgba = image.to_rgba8();
    rgba.get_pixel(x, y).0
}

fn health_number(json: &str, key: &str) -> Option<u64> {
    let marker = format!("\"{key}\":");
    json.split(&marker)
        .nth(1)?
        .split([',', '}'])
        .next()?
        .trim()
        .parse()
        .ok()
}

struct FixtureRun {
    stdout: String,
    stderr: String,
    dom: String,
    png: Vec<u8>,
    directory: PathBuf,
}

fn run_fixture(
    name: &str,
    routes: HashMap<&'static str, Response>,
    path: &str,
    wait_ms: u64,
) -> FixtureRun {
    let server = TestServer::start(routes);
    run_server_fixture(name, &server, path, wait_ms)
}

fn run_server_fixture(name: &str, server: &TestServer, path: &str, wait_ms: u64) -> FixtureRun {
    run_server_fixture_at_dpr(name, server, path, wait_ms, "1")
}

fn run_server_fixture_at_dpr(
    name: &str,
    server: &TestServer,
    path: &str,
    wait_ms: u64,
    dpr: &str,
) -> FixtureRun {
    let directory = scratch_directory(name);
    let png_path = directory.join("page.png");
    let dom_path = directory.join("page.html");
    let base = server.url();
    let url = if path == "/" {
        base
    } else {
        format!("{}{path}", base.trim_end_matches('/'))
    };
    let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .args([
            "--url",
            &url,
            "--out",
            png_path.to_str().expect("png path"),
            "--width",
            "400",
            "--height",
            "300",
            "--dpr",
            dpr,
            "--wait-ms",
            &wait_ms.to_string(),
            "--dump-dom",
            dom_path.to_str().expect("dom path"),
            "--print-health",
        ])
        .output()
        .expect("run render-headless");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "render-headless failed for {url}:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    FixtureRun {
        dom: fs::read_to_string(&dom_path).expect("read DOM dump"),
        png: fs::read(&png_path).expect("read PNG"),
        stdout,
        stderr,
        directory,
    }
}

impl FixtureRun {
    fn finish(self) {
        let _ = fs::remove_dir_all(self.directory);
    }
}

#[test]
fn external_script_with_promise_reactions_fires_load_once() {
    let run = run_fixture(
        "single_script_load",
        HashMap::from([
            ("/", Response::ok("text/html", br#"<p id="out"></p><script id="entry" src="/app.js"></script>"#)),
            ("/app.js", Response::ok("text/javascript", br"
                var out = document.getElementById('out');
                document.getElementById('entry').addEventListener('load',function(){out.textContent += 'L'});
                Promise.resolve().then(function(){out.textContent += 'A'}).then(function(){out.textContent += 'B'});
            ")),
        ]),
        "/",
        5000,
    );
    assert_eq!(health_number(&run.stdout, "scripts_executed"), Some(1));
    assert!(run.dom.contains("<p id=\"out\">ABL</p>"), "{}", run.dom);
    run.finish();
}

#[test]
fn headless_supports_reports_without_a_png_and_preserves_timeout_artifacts() {
    let directory = scratch_directory("report-only");
    let input = directory.join("input.html");
    let report = directory.join("health.json");
    let dom = directory.join("dom.html");
    fs::write(&input, "<!doctype html><p id='result'>report fixture</p>").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .arg(&input)
        .arg("--health")
        .arg(&report)
        .args(["--print-health", "--fail-on-timeout"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let json = fs::read_to_string(&report).unwrap();
    assert_eq!(json, String::from_utf8(output.stdout).unwrap().trim_end());
    assert!(json.contains("\"timed_out\":false"));
    assert!(json.contains("\"id\":\"result\""));

    let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .arg(&input)
        .arg("--health")
        .arg(&report)
        .arg("--dump-dom")
        .arg(&dom)
        .args(["--wait-ms", "0", "--fail-on-timeout"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("settlement timed out"));
    assert!(
        fs::read_to_string(&report)
            .unwrap()
            .contains("\"timed_out\":true")
    );
    assert!(fs::read_to_string(dom).unwrap().contains("report fixture"));
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn headless_client_geometry_matches_runtime_transformed_rect() {
    let directory = scratch_directory("client-geometry");
    let input = directory.join("input.html");
    let report = directory.join("health.json");
    let dom = directory.join("dom.html");
    fs::write(
        &input,
        r"<!doctype html><style>
html,body{margin:0}
#transformed{position:absolute;left:200px;top:100px;width:100px;height:60px;
             transform:translate(-50%,10px) scale(2);transform-origin:0 0}
</style><div id=transformed></div>
<script>
var r=document.getElementById('transformed').getBoundingClientRect();
document.body.setAttribute('data-client',[r.x,r.y,r.width,r.height].join(','));
</script>",
    )
    .unwrap();
    let execute = |client: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_render-headless"));
        command
            .arg(&input)
            .arg("--health")
            .arg(&report)
            .arg("--dump-dom")
            .arg(&dom);
        if client {
            command.arg("--client-geometry");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        fs::read_to_string(&report).unwrap()
    };
    let raw = execute(false);
    assert!(!raw.contains("\"geometry_space\""));
    assert!(!raw.contains("\"dom_path\""));
    assert!(raw.contains("\"id\":\"transformed\",\"class\":null,\"x\":200.000,\"y\":100.000,\"width\":100.000,\"height\":60.000"), "{raw}");
    let client = execute(true);
    assert!(client.contains("\"geometry_space\":\"client\""));
    assert!(client.contains("\"dom_path\":[0,1,0]"));
    assert!(client.contains("\"id\":\"transformed\",\"class\":null,\"x\":150.000,\"y\":110.000,\"width\":200.000,\"height\":120.000"), "{client}");
    assert!(
        fs::read_to_string(dom)
            .unwrap()
            .contains("data-client=\"150,110,200,120\"")
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn headless_rejects_missing_and_conflicting_outputs_before_loading() {
    for (args, diagnostic) in [
        (&[][..], "specify --out"),
        (
            &["--out", "same", "--health", "same"][..],
            "must be distinct",
        ),
        (&["--health"][..], "--health requires a value"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
            .arg("file:///missing-page.html")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
}

#[test]
fn headless_follows_script_location_navigation_and_resets_document_state() {
    let run = run_fixture(
        "location-nav",
        HashMap::from([
            (
                "/first",
                Response::ok("text/html; charset=utf-8", LOCATION_FIRST.as_bytes()),
            ),
            (
                "/next",
                Response::ok("text/html; charset=utf-8", LOCATION_NEXT.as_bytes()),
            ),
        ]),
        "/first",
        5_000,
    );
    assert!(
        run.dom.contains("<p id=\"doc\">second-script-ran</p>"),
        "the new document's own script must run after a navigation; DOM:\n{}",
        run.dom
    );
    assert!(
        !run.dom.contains("first document"),
        "the abandoned document must not remain in the frame; DOM:\n{}",
        run.dom
    );
    assert!(
        run.stdout.contains("\"navigations\":1"),
        "health: {}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\"final_url\":\"http://127.0.0.1:") && run.stdout.contains("/next\""),
        "final URL must be the navigated document: {}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\"timed_out\":false"),
        "health: {}",
        run.stdout
    );
    run.finish();
}

#[test]
fn headless_follows_meta_refresh_navigation() {
    let run = run_fixture(
        "meta-nav",
        HashMap::from([
            (
                "/meta",
                Response::ok("text/html; charset=utf-8", META_FIRST.as_bytes()),
            ),
            (
                "/next-meta",
                Response::ok("text/html; charset=utf-8", META_NEXT.as_bytes()),
            ),
        ]),
        "/meta",
        5_000,
    );
    assert!(
        run.dom.contains("meta target"),
        "meta refresh must load its target; DOM:\n{}",
        run.dom
    );
    assert!(
        run.stdout.contains("\"navigations\":1") && run.stdout.contains("/next-meta\""),
        "health: {}",
        run.stdout
    );
    run.finish();
}

#[test]
fn headless_follows_domcontentloaded_and_timer_navigation() {
    let dcl = run_fixture(
        "dcl-nav",
        HashMap::from([
            (
                "/dcl",
                Response::ok(
                    "text/html; charset=utf-8",
                    DOMCONTENTLOADED_FIRST.as_bytes(),
                ),
            ),
            (
                "/next-dcl",
                Response::ok("text/html; charset=utf-8", DOMCONTENTLOADED_NEXT.as_bytes()),
            ),
        ]),
        "/dcl",
        5_000,
    );
    assert!(
        dcl.dom.contains("dcl target") && dcl.stdout.contains("/next-dcl\""),
        "DOMContentLoaded navigation must commit:\nDOM:\n{}\nhealth:\n{}",
        dcl.dom,
        dcl.stdout
    );
    dcl.finish();

    let timer = run_fixture(
        "timer-nav",
        HashMap::from([
            (
                "/timer",
                Response::ok("text/html; charset=utf-8", TIMER_NAV_FIRST.as_bytes()),
            ),
            (
                "/next-timer",
                Response::ok("text/html; charset=utf-8", TIMER_NAV_NEXT.as_bytes()),
            ),
        ]),
        "/timer",
        5_000,
    );
    assert!(
        timer.dom.contains("timer target") && timer.stdout.contains("/next-timer\""),
        "timer navigation must commit:\nDOM:\n{}\nhealth:\n{}",
        timer.dom,
        timer.stdout
    );
    timer.finish();
}

#[test]
fn headless_follows_form_submit_and_same_tab_window_open() {
    let form = run_fixture(
        "form-nav",
        HashMap::from([
            (
                "/form",
                Response::ok("text/html; charset=utf-8", FORM_FIRST.as_bytes()),
            ),
            (
                "/next-form?q=rust",
                Response::ok("text/html; charset=utf-8", FORM_NEXT.as_bytes()),
            ),
        ]),
        "/form",
        5_000,
    );
    assert!(
        form.dom.contains("form target") && form.stdout.contains("/next-form?q=rust\""),
        "form.submit navigation must commit the encoded query:\nDOM:\n{}\nhealth:\n{}",
        form.dom,
        form.stdout
    );
    form.finish();

    let opened = run_fixture(
        "open-nav",
        HashMap::from([
            (
                "/open",
                Response::ok("text/html; charset=utf-8", OPEN_FIRST.as_bytes()),
            ),
            (
                "/next-open",
                Response::ok("text/html; charset=utf-8", OPEN_NEXT.as_bytes()),
            ),
        ]),
        "/open",
        5_000,
    );
    assert!(
        opened.dom.contains("open target") && opened.stdout.contains("/next-open\""),
        "same-tab window.open must navigate:\nDOM:\n{}\nhealth:\n{}",
        opened.dom,
        opened.stdout
    );
    opened.finish();
}

#[test]
fn headless_bounds_meta_refresh_redirects() {
    let run = run_fixture(
        "meta-loop",
        HashMap::from([(
            "/loop",
            Response::ok("text/html; charset=utf-8", META_LOOP.as_bytes()),
        )]),
        "/loop",
        5_000,
    );
    assert!(
        run.stdout.contains("\"navigations\":10"),
        "the runner must stop at ten followed redirects: {}",
        run.stdout
    );
    assert!(
        run.stderr.contains("navigation limit 10 reached"),
        "the limit must be reported: {}",
        run.stderr
    );
    run.finish();
}

#[test]
fn headless_fetches_overlap_and_commit_cookies_in_submission_order() {
    const HTML: &str = r#"<!doctype html><p id="out">pending</p><script>
document.cookie = 'seed=yes; path=/';
function text(response) { return response.text(); }
Promise.all([
    fetch('/one').then(text),
    fetch('/two').then(text),
    fetch('/omit', {credentials:'omit'}).then(text)
]).then(function(values) {
    document.cookie = 'js=ready; path=/';
    fetch('/check').then(text).then(function(result) {
        document.getElementById('out').textContent = values.join('-') + '-' + result;
    });
});
</script>"#;
    // No response is released before all three requests have arrived. Their
    // arrival order is unspecified, and we reply in reverse submission order.
    let mut held = HashMap::new();
    let server = TestServer::with_handler(move |stream, path, request| match path {
        "/" => reply(stream, "200 OK", "text/html", "", HTML.as_bytes()),
        "/check" => {
            let valid = request.contains("order=two") && request.contains("js=ready");
            reply(
                stream,
                "200 OK",
                "text/plain",
                "",
                if valid { b"ok" } else { b"bad" },
            );
        }
        _ => {
            let valid = request.contains("seed=yes") == (path != "/omit");
            held.insert(path.to_owned(), (stream, valid));
            if held.len() == 3 {
                for name in ["omit", "two", "one"] {
                    let (socket, valid) = held.remove(&format!("/{name}")).unwrap();
                    let header = format!("Set-Cookie: order={name}; Path=/\r\n");
                    let body = if valid { name } else { "bad" };
                    reply(socket, "200 OK", "text/plain", &header, body.as_bytes());
                }
            }
        }
    });
    let run = run_server_fixture("parallel", &server, "/", 3_000);
    assert!(
        run.dom.contains(">one-two-omit-ok</p>"),
        "{}\n{}\n{}",
        run.stdout,
        run.stderr,
        run.dom
    );
    assert_eq!(health_number(&run.stdout, "page_fetches"), Some(4));
    run.finish();
}

#[test]
fn headless_fetches_do_not_block_document_events_or_outlive_the_deadline() {
    const HTML: &str = r#"<!doctype html><p id="out">pending</p><p id="fast"></p><script>
var out = document.getElementById('out');
document.addEventListener('DOMContentLoaded', function() { out.textContent = 'ready'; });
setTimeout(function() { document.getElementById('fast').textContent += 'timer'; }, 150);
fetch('/slow').then(function() { out.textContent = 'late'; });
fetch('/fast').then(function() { document.getElementById('fast').textContent += 'fast'; });
</script>"#;
    let mut held = None;
    let server = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", HTML.as_bytes()),
        "/slow" => {
            held.replace(stream);
        }
        _ => reply(stream, "200 OK", "text/plain", "", b"ok"),
    });
    let run = run_server_fixture("slow-fetch", &server, "/", 1_500);
    assert!(run.stdout.contains("\"timed_out\":true"), "{}", run.stdout);
    assert!(
        run.stdout.contains("\"ready_state\":\"complete\""),
        "{}",
        run.stdout
    );
    assert!(run.dom.contains(">ready</p>"), "{}", run.dom);
    assert!(
        run.dom.contains(">timerfast</p>") || run.dom.contains(">fasttimer</p>"),
        "{}",
        run.dom
    );
    assert_eq!(health_number(&run.stdout, "page_fetches"), Some(1));
    run.finish();
}

#[test]
fn headless_fetches_do_not_cross_document_boundaries() {
    const SOURCE: &[u8] = b"<script>fetch('/old'); location.href='/new';</script>";
    const TARGET: &[u8] = br"<p>pending</p><script>
fetch('/data').then(function(r) {return r.text()}).then(function(t) {
    document.querySelector('p').textContent=t;
});
</script>";
    let mut held = None;
    let server = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", SOURCE),
        "/old" => {
            held.replace(stream);
        }
        "/new" => reply(stream, "200 OK", "text/html", "", TARGET),
        _ => reply(stream, "200 OK", "text/plain", "", b"new-document"),
    });
    let run = run_server_fixture("navigate-fetch", &server, "/", 3_000);
    assert!(run.dom.contains("<p>new-document</p>"), "{}", run.dom);
    assert!(run.stdout.contains("\"timed_out\":false"), "{}", run.stdout);
    assert_eq!(health_number(&run.stdout, "page_fetches"), Some(1));
    run.finish();
}

#[test]
fn headless_checks_preflight_before_dispatch_and_avoids_it_for_single_ranges() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let other = TestServer::with_handler(move |stream, path, request| {
        let method = request.split_whitespace().next().unwrap();
        log.lock().unwrap().push(format!("{method} {path}"));
        let headers = request.to_ascii_lowercase();
        let valid = match (method, path) {
            ("OPTIONS", _) => {
                headers.contains("access-control-request-headers: x-detail")
                    && headers.contains("access-control-request-method: get")
                    && !headers.contains("\r\ncookie:")
            }
            ("GET", "/range") => headers.contains("range: bytes=0-3"),
            ("GET", "/allowed") => headers.contains("x-detail: yes"),
            _ => false,
        };
        let grant = if !valid {
            ""
        } else if path == "/denied" {
            "Access-Control-Allow-Origin: *\r\n"
        } else {
            "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: X-Detail\r\n"
        };
        reply(stream, "200 OK", "text/plain", grant, b"read");
    });
    let html = format!(
        r#"<!doctype html><p id="out">pending</p><script>
const base = '{}';
function get(path, headers) {{
    return fetch(base + path, {{headers}}).then(r => r.text(), () => 'blocked');
}}
Promise.all([get('range', {{Range: 'bytes=0-3'}}), get('allowed', {{'X-Detail':'yes'}}),
             get('denied', {{'X-Detail':'yes'}})])
    .then(values => document.getElementById('out').textContent = values.join('-'));
</script>"#,
        other.url()
    );
    let server = TestServer::with_handler(move |stream, _, _| {
        reply(stream, "200 OK", "text/html", "", html.as_bytes());
    });
    let run = run_server_fixture("preflight", &server, "/", 4_000);
    let mut requests = seen.lock().unwrap().clone();
    requests.sort();
    assert_eq!(
        requests,
        [
            "GET /allowed",
            "GET /range",
            "OPTIONS /allowed",
            "OPTIONS /denied"
        ]
    );
    assert!(
        run.dom.contains(">read-read-blocked</p>"),
        "{}\n{}",
        run.stderr,
        run.dom
    );
    assert_eq!(health_number(&run.stdout, "page_fetches"), Some(3));
    run.finish();
}

#[test]
fn headless_fetches_enforce_cors_per_request() {
    let other = TestServer::with_handler(|stream, path, _| {
        let header = if path == "/denied" {
            ""
        } else {
            "Access-Control-Allow-Origin: *\r\n"
        };
        reply(stream, "200 OK", "text/plain", header, b"public");
    });
    let html = format!(
        r#"<!doctype html><p id="out">pending</p><script>
var base = '{}';
function read(response) {{ return response.text(); }}
function denied() {{ return 'denied'; }}
Promise.all([
    fetch(base+'denied').then(read, denied),
    fetch(base+'include', {{credentials:'include'}}).then(read, denied),
    fetch(base+'public').then(read, denied)
]).then(function(values) {{ document.getElementById('out').textContent = values.join('-'); }});
</script>"#,
        other.url()
    );
    let server = TestServer::with_handler(move |stream, _, _| {
        reply(stream, "200 OK", "text/html", "", html.as_bytes());
    });
    let run = run_server_fixture("cors", &server, "/", 3_000);
    assert!(
        run.dom.contains(">denied-denied-public</p>"),
        "{}\n{}",
        run.stderr,
        run.dom
    );
    run.finish();
}

#[test]
fn headless_runs_a_timer_that_is_due_before_the_wait_deadline() {
    let run = run_fixture(
        "slow-timer",
        HashMap::from([(
            "/timer",
            Response::ok("text/html; charset=utf-8", SLOW_TIMER.as_bytes()),
        )]),
        "/timer",
        5_000,
    );
    assert!(
        run.dom.contains("<p id=\"out\">after-two-seconds</p>"),
        "a 2s timer inside the 5s budget must run before the final frame; DOM:\n{}",
        run.dom
    );
    assert!(
        run.stdout.contains("\"timed_out\":false"),
        "health: {}",
        run.stdout
    );
    assert!(
        health_number(&run.stdout, "elapsed_ms").is_some_and(|millis| millis >= 1_900),
        "the runner must actually wait for the timer: {}",
        run.stdout
    );
    run.finish();
}

#[test]
fn headless_final_pass_paints_an_image_discovered_after_timeout() {
    let run = run_fixture(
        "image-final-pass",
        HashMap::from([
            (
                "/slow",
                Response::ok("text/html; charset=utf-8", IMAGE_AFTER_DEADLINE.as_bytes()),
            ),
            ("/dot.svg", Response::ok("image/svg+xml", IMAGE.as_bytes())),
        ]),
        "/slow",
        150,
    );
    assert!(
        run.stdout.contains("\"timed_out\":true"),
        "the fixture must exercise the timed-out finalization path: {}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\"images_loaded\":1"),
        "the final pass must load the image: {}",
        run.stdout
    );
    assert_eq!(
        png_pixel(&run.png, 2, 2),
        [0x00, 0xaa, 0x00, 0xff],
        "the final frame must paint the image fetched by the final apply pass"
    );
    run.finish();
}

#[test]
fn headless_rejects_malformed_cssom_insertions_and_paints_the_next_valid_rule() {
    const PAGE: &str = r#"<!doctype html>
<style id="sheet">body{margin:0;background:white}#ready{width:60px;height:60px;background:#c00}</style>
<div id="ready"></div><script>
var sheet = document.getElementById('sheet').sheet;
var invalid = ['b {color:green} i {color:black}', 'b{color:green} }',
               'b{color:green} junk', '} b{color:green}', '<!-- b{color:green}',
               'b'+String.fromCharCode(92)];
var rejected = 0;
for (var i=0; i<invalid.length; i++) {
  try { sheet.insertRule(invalid[i],sheet.cssRules.length); }
  catch(e) { if(e.name === 'SyntaxError') rejected++; }
}
if(rejected === invalid.length && sheet.cssRules.length === 2) {
  sheet.insertRule('#ready {background:#008000}',sheet.cssRules.length);
}
document.title='rejected='+rejected+';rules='+sheet.cssRules.length;
</script>"#;
    let directory = scratch_directory("cssom-recover-invalid-rule");
    let input = directory.join("input.html");
    let png = directory.join("frame.png");
    let dom = directory.join("dom.html");
    fs::write(&input, PAGE).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .arg(&input)
        .arg("--out")
        .arg(&png)
        .arg("--dump-dom")
        .arg(&dom)
        .args([
            "--width",
            "160",
            "--height",
            "100",
            "--print-health",
            "--fail-on-timeout",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let health = String::from_utf8(output.stdout).unwrap();
    assert!(health.contains("\"ready_state\":\"complete\""));
    assert_eq!(health_number(&health, "scripts_threw"), Some(0));
    assert!(
        fs::read_to_string(dom)
            .unwrap()
            .contains("<title>rejected=6;rules=3</title>")
    );
    let image = image_codec::load_from_memory_with_format(
        &fs::read(png).unwrap(),
        image_codec::ImageFormat::Png,
    )
    .unwrap()
    .to_rgba8();
    for y in 0..60 {
        for x in 0..60 {
            assert_eq!(image.get_pixel(x, y).0, [0, 128, 0, 255], "{x},{y}");
        }
    }
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn headless_centers_legacy_nested_table_without_centering_ordinary_css_blocks() {
    const PAGE: &str = r#"<!doctype html>
<style>body{margin:0;background:white}main{width:400px}form{margin:0}
#table{width:200px;height:40px;border-spacing:0;background:#008000}
td{padding:0} #css{width:100px;height:20px;background:#c00}</style>
<main><center><form><table id="table"><tr><td></td></tr></table></form></center>
<div style="text-align:center"><div id="css"></div></div></main>"#;
    let run = run_fixture(
        "legacy-centered-table",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5000,
    );
    assert!(run.stdout.contains("\"ready_state\":\"complete\""));
    assert_eq!(png_pixel(&run.png, 150, 20), [0, 128, 0, 255]);
    assert_eq!(png_pixel(&run.png, 50, 20), [255, 255, 255, 255]);
    assert_eq!(png_pixel(&run.png, 350, 20), [255, 255, 255, 255]);
    assert_eq!(png_pixel(&run.png, 25, 50), [204, 0, 0, 255]);
    assert_eq!(png_pixel(&run.png, 200, 50), [255, 255, 255, 255]);
    run.finish();
}

#[test]
fn headless_cssom_geometry_reflects_styles_before_first_paint_and_after_mutation() {
    const PAGE: &str = r#"<!doctype html><link rel="stylesheet" href="/geometry.css">
<div id="box" class="narrow">box</div><div id="scroller"><div id="child">scroll content</div></div>
<p id="result">not-run</p>
<script>
var box = document.getElementById('box'), scroller = document.getElementById('scroller');
function read() {
    return [box.getBoundingClientRect().width, box.offsetWidth, box.clientWidth,
        box.clientLeft, box.clientTop, scroller.scrollWidth, scroller.scrollHeight].join(',');
}
var initial = read();
box.className = 'wide';
var changed = read();
box.style.width = '220px';
var inline = read();
requestAnimationFrame(function() {
    var raf = read();
    box.style.display = 'none';
    var hidden = box.getBoundingClientRect().width + ',' + box.offsetWidth;
    var detached = document.createElement('div').getBoundingClientRect();
    document.getElementById('result').textContent = [initial, changed, inline, raf,
        hidden, detached.x + ',' + detached.width].join('|');
});
</script>"#;
    const CSS: &str = r"
html, body { margin: 0; }
#box { position:absolute; top:10px; height:64px; border:4px solid #123456;
    padding:8px; box-sizing:border-box; }
.narrow { width:120px; }
.wide { width:180px; }
#scroller { position:absolute; top:100px; width:200px; height:80px;
    box-sizing:border-box; border:2px solid black; overflow:auto; }
#child { width:350px; height:160px; }
";
    let run = run_fixture(
        "cssom-geometry",
        HashMap::from([
            (
                "/",
                Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
            ),
            ("/geometry.css", Response::ok("text/css", CSS.as_bytes())),
        ]),
        "/",
        5_000,
    );
    let expected = "120,120,112,4,4,350,160|180,180,172,4,4,350,160|220,220,212,4,4,350,160|220,220,212,4,4,350,160|0,0|0,0";
    assert!(
        run.dom.contains(expected),
        "actual browser geometry: {}\nhealth: {}\nerrors: {}",
        run.dom,
        run.stdout,
        run.stderr
    );
    assert!(run.stdout.contains("\"scripts_threw\":0"));
    run.finish();
}

/// Reachable border-box overflow cannot vanish merely because the
/// ordinary block's used end margin is negative.
#[test]
fn headless_cssom_empty_overwide_child_contributes_its_border_extent() {
    const PAGE: &str = r#"<!doctype html><style>
body { margin: 0; } #scroller { width:200px; height:80px; border:2px solid black;
box-sizing:border-box; overflow:auto; } #child { width:350px; height:160px; }
</style>
<div id="scroller"><div id="child"></div></div><p id="result">not-run</p>
<script>var e=document.getElementById('scroller');
document.getElementById('result').textContent=e.scrollWidth+','+e.scrollHeight;
</script>"#;
    let run = run_fixture(
        "cssom-empty-scroll-extent",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    assert!(
        run.dom.contains("<p id=\"result\">350,160</p>"),
        "overwide child must contribute its actual border extent: {}\nhealth: {}",
        run.dom,
        run.stdout
    );
    run.finish();
}

#[test]
fn headless_nested_flex_grid_reports_final_descendants_not_abandoned_sizing_boxes() {
    const PAGE: &str = r#"<!doctype html><style>
body { margin: 0; } .feed { display:flex; flex-direction:column; gap:8px; width:240px; height:180px; overflow:auto; }
.card { display:grid; grid-template-columns:70px 1fr; min-height:90px; padding:8px; border:1px solid black; }
.copy { height:120px; background:#acf; }
</style>
<section class="feed">
 <article class="card"><div></div><div class="copy"></div></article>
 <article class="card"><div></div><div class="copy"></div></article>
 <article class="card"><div></div><div class="copy"></div></article>
</section><p id="result">not-run</p>
<script>
var cards = document.querySelectorAll('.card'), copies = document.querySelectorAll('.copy');
var valid = true, previousY = -1, detail=[];
for (var i=0; i<cards.length; i++) {
  var card = cards[i].getBoundingClientRect(), copy = copies[i].getBoundingClientRect();
  detail.push(card.y+','+copy.y);
  valid = valid && card.y > previousY && copy.y === card.y + 9 &&
    copies[i].getClientRects().length === 1;
  previousY = card.y;
}
document.getElementById('result').textContent = (valid ? 'final-fragments-ok:' : 'wrong-fragments:')+detail.join('|');
</script>"#;
    let run = run_fixture(
        "cssom-final-fragments",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    assert!(
        run.dom.contains("final-fragments-ok:"),
        "actual nested geometry: {}\nhealth: {}",
        run.dom,
        run.stdout
    );
    assert!(run.stdout.contains("\"scripts_threw\":0"));
    run.finish();
}

#[test]
fn headless_fixture_loads_css_scripts_fetch_and_image_at_device_scale() {
    let server = TestServer::start(fixture_routes());
    let directory = scratch_directory("fixture");
    let png = directory.join("page.png");
    let dom = directory.join("page.html");

    let output = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .args([
            "--url",
            &server.url(),
            "--out",
            png.to_str().expect("png path"),
            "--width",
            "400",
            "--height",
            "300",
            "--dpr",
            "2",
            "--wait-ms",
            "5000",
            "--dump-dom",
            dom.to_str().expect("dom path"),
            "--print-health",
        ])
        .output()
        .expect("run render-headless");

    assert!(
        output.status.success(),
        "render-headless failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let png_bytes = fs::read(&png).expect("read PNG");
    assert_eq!(
        png_dimensions(&png_bytes),
        (800, 600),
        "CSS viewport 400x300 at dpr 2 is 800x600 device pixels"
    );

    let serialized = fs::read_to_string(&dom).expect("read DOM dump");
    assert!(
        serialized.contains("js-ok"),
        "the external script and its fetch() have run; DOM was:\n{serialized}"
    );

    let health = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "\"ready_state\":\"complete\"",
        "\"surface\":{\"width\":800,\"height\":600}",
        "\"css_errors\":0",
        "\"scripts_failed\":0",
        "\"scripts_threw\":0",
        "\"images_failed\":0",
        "\"images_loaded\":1",
        "\"stylesheets_loaded\":1",
        "\"fonts_loaded\":0",
        "\"font_failures\":1",
        "\"page_fetches\":1",
        "\"timed_out\":false",
        "\"id\":\"box\"",
        "\"x\":10.000",
        "\"y\":100.000",
        "\"width\":40.000",
        "\"height\":20.000",
    ] {
        assert!(
            health.contains(expected),
            "health JSON lacks {expected}:\n{health}"
        );
    }

    let _ = fs::remove_dir_all(directory);
}

#[test]
fn headless_bin_and_session_have_no_native_window_dependency() {
    let sources = [
        include_str!("../src/bin/render-headless.rs"),
        include_str!("../src/headless.rs"),
    ];
    for source in sources {
        let lower = source.to_ascii_lowercase();
        for forbidden in [
            "winit::",
            "softbuffer",
            "wgpu",
            "nswindow",
            "nsapplication",
            "appkit",
            "platform_presenter",
            "gpu_presenter",
            "arboard",
        ] {
            assert!(
                !lower.contains(forbidden),
                "headless source must not reference {forbidden}"
            );
        }
    }
}

#[test]
fn headless_paints_inline_svg_filter_tiles_in_the_delivered_png() {
    const TILE_PAGE: &str = r#"<!doctype html>
        <style>html,body{display:block;margin:0;background:white}svg{display:block}</style>
        <svg width="12" height="8">
          <defs><filter id="repeat" filterUnits="userSpaceOnUse" x="0" y="0" width="12" height="8">
            <feOffset dx="0" x="1" y="1" width="4" height="4"/>
            <feTile/>
          </filter></defs>
          <rect x="2" y="2" width="2" height="2" fill="red" filter="url(#repeat)"/>
        </svg>"#;
    let run = run_fixture(
        "svg-filter-tile",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", TILE_PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    assert!(
        run.stdout.contains("\"ready_state\":\"complete\""),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("\"timed_out\":false"), "{}", run.stdout);
    let image = image_codec::load_from_memory_with_format(&run.png, image_codec::ImageFormat::Png)
        .expect("output decodes as PNG")
        .to_rgba8();
    for y in 0..16 {
        for x in 0..24 {
            let expected = if x < 12 && y < 8 && x % 4 >= 2 && y % 4 >= 2 {
                [255, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            };
            assert_eq!(image.get_pixel(x, y).0, expected, "at {x},{y}");
        }
    }
    run.finish();
}

/// The root scroll range excludes inaccessible nested overflow. CSSOM reports
/// that same range in the very script turn which changes the clip, and the
/// delivered pixels use the accepted, clamped offset.
#[test]
fn headless_root_scroll_extent_matches_cssom_and_paint() {
    const PAGE: &str = r#"<!doctype html><style>
html,body {margin:0;padding:0} #outer {width:200px;height:140px;overflow:auto}
#child {width:160px;height:1820px;background:rgb(224,32,32)}
#marker {width:160px;height:20px;background:rgb(32,224,32)}
#result {position:fixed;top:0;left:240px;width:160px;margin:0;font:10px monospace}
</style>
<div id="outer"><div id="child"></div></div><div id="marker"></div><p id="result">not-run</p>
<script>
var root=document.documentElement, outer=document.getElementById('outer'), marker=document.getElementById('marker');
function check(mode) {
  outer.style.overflow=mode;
  window.scrollTo(0,2000);
  return [root.clientHeight,root.scrollHeight,window.scrollY,marker.getBoundingClientRect().y].join(',');
}
document.getElementById('result').textContent=[check('auto'),check('visible'),check('hidden'),check('clip')].join('|');
</script><script src="/end.js"></script>"#;
    let expected = "300,300,0,140|300,1820,1520,-1380|300,300,0,140|300,300,0,140";
    // The same behavior must survive CSS/device conversion. The visible
    // positive control is essential: simply disabling root scroll would
    // appear to fix the negative cases while breaking every long page.
    for (dpr, x, y) in [("1", 25, 150), ("1.5", 38, 225), ("2", 50, 300)] {
        for (name, script, pixel) in [
            ("clipped", b"".as_slice(), [32, 224, 32, 255]),
            (
                "visible",
                b"check('visible');".as_slice(),
                [224, 32, 32, 255],
            ),
        ] {
            let server = TestServer::start(HashMap::from([
                (
                    "/",
                    Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
                ),
                (
                    "/end.js",
                    Response::ok("text/javascript; charset=utf-8", script),
                ),
            ]));
            let run = run_server_fixture_at_dpr(
                &format!("root-scroll-{name}-{dpr}"),
                &server,
                "/",
                5_000,
                dpr,
            );
            assert!(
                run.dom.contains(expected),
                "{name} at DPR {dpr}: {}\nhealth: {}\nerrors: {}",
                run.dom,
                run.stdout,
                run.stderr
            );
            assert_eq!(png_pixel(&run.png, x, y), pixel, "{name} at DPR {dpr}");
            assert!(run.stdout.contains("\"scripts_threw\":0"));
            run.finish();
        }
    }
}

#[test]
fn headless_committed_root_scroll_clamp_is_published_after_layout_shrinks() {
    const PAGE: &str = r#"<!doctype html><style>
html,body {margin:0;padding:0} #outer {width:200px;height:140px;overflow:visible}
#child {width:160px;height:1820px;background:rgb(224,32,32)}
#marker {width:160px;height:20px;background:rgb(32,224,32)}
#result {position:fixed;top:0;left:240px;width:160px;margin:0;font:10px monospace}
</style>
<div id="outer"><div id="child"></div></div><div id="marker"></div><p id="result">not-run</p>
<script>
var result=document.getElementById('result');
window.scrollTo(0,1000);
result.textContent=String(window.scrollY);
document.addEventListener('DOMContentLoaded',function(){
  // No second scroll request. The next committed frame clamps the old
  // position to the newly shortened document. A later JS turn must see it.
  document.getElementById('outer').style.overflow='hidden';
  setTimeout(function(){result.textContent+='|'+[window.scrollY,document.documentElement.scrollHeight,document.getElementById('marker').getBoundingClientRect().y].join(',')},500);
});
</script>"#;
    let run = run_fixture(
        "root-shrink-accepted-scroll",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    assert!(
        run.dom.contains("1000|0,300,140"),
        "{}\n{}\n{}",
        run.dom,
        run.stdout,
        run.stderr
    );
    assert_eq!(png_pixel(&run.png, 25, 150), [32, 224, 32, 255]);
    run.finish();
}

#[test]
fn headless_root_scroll_events_bubble_only_for_the_document() {
    const PAGE: &str = r"<!doctype html><style>
    html,body {margin:0;padding:0} main {height:1800px}
    #nested {width:100px;height:100px;overflow:auto}
    #nested div {height:400px}
    #out {position:fixed;top:0}
    </style><main><div id=nested><div></div></div><p id=out></p></main>
    <script>
    var n=document.getElementById('nested'), out=document.getElementById('out'), log=[];
    function note(s,e) {
        log.push([s,e.target===document,e.bubbles,e.cancelable,e.isTrusted,scrollY].join(':'));
        out.textContent=log.join('|');
    }
    n.addEventListener('scroll',function(e){note('N',e)});
    document.addEventListener('scroll',function(e){note('D',e)});
    window.addEventListener('scroll',function(e){note('W',e)});
    document.addEventListener('DOMContentLoaded',function(){
        n.scrollTop=25;
        window.scrollTo(0,120);
    });
    </script>";
    let run = run_fixture(
        "root-scroll-event",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    assert!(
        run.dom.contains("N:false:false:false:true:120"),
        "{}",
        run.dom
    );
    assert!(
        run.dom
            .contains("D:true:true:false:true:120|W:true:true:false:true:120"),
        "{}",
        run.dom
    );
    assert_eq!(run.dom.matches("W:true:true:false:true:120").count(), 1);
    assert!(
        !run.dom.contains("W:false:false:false:true"),
        "nested event must not bubble"
    );
    run.finish();
}

#[test]
fn headless_element_scroll_moves_cssom_pixels_and_hit_target() {
    const PAGE: &str = r"<!doctype html><style>
html,body{margin:0;padding:0} #outer{width:160px;height:100px;overflow:MODE;scrollbar-width:none}
#red,#green,#blue{height:100px;width:240px} #red{background:rgb(224,32,32)} #green{background:rgb(32,224,32)} #blue{background:rgb(32,64,224)}
#result{position:fixed;left:260px;top:0;margin:0;font:10px monospace}
</style><div id=outer><div id=red></div><div id=green></div><div id=blue></div></div><p id=result></p>
<script>
var s=document.getElementById('outer'), green=document.getElementById('green'), log=document.getElementById('result');
var parts=[];
var d=Object.getOwnPropertyDescriptor(Element.prototype,'scrollTop');
parts.push([typeof d.get,typeof d.set,Element.prototype.scrollTo.length,!Node.prototype.hasOwnProperty('scrollTop')].join(','));
var method=Object.getOwnPropertyDescriptor(Element.prototype,'scrollTo');
parts.push([d.get.name,d.get.length,d.set.name,d.set.length,d.enumerable,d.configurable,method.value.name,method.value.length,method.enumerable,method.configurable,method.writable].join(','));
s.scrollTop=80; s.scrollLeft=50;
var p=s.scrollBy({top:20,left:20});
parts.push([s.clientHeight,s.scrollHeight,s.scrollTop,s.scrollLeft,green.getBoundingClientRect().y,green.getBoundingClientRect().x,document.elementFromPoint(20,20).id].join(','));
s.addEventListener('scroll',function(e){parts.push('event:'+e.isTrusted+':'+e.bubbles+':'+s.scrollTop);log.textContent=parts.join('|')});
p.then(function(v){parts.push('promise:'+v.interrupted);log.textContent=parts.join('|')});
log.textContent=parts.join('|');
</script>";
    for (mode, expected, color) in [
        ("auto", "100,300,100,70,0,-70,green", [32, 224, 32, 255]),
        ("hidden", "100,300,100,70,0,-70,green", [32, 224, 32, 255]),
        ("clip", "100,300,0,0,100,0,red", [224, 32, 32, 255]),
    ] {
        let page = PAGE.replace("MODE", mode);
        let server = TestServer::with_handler(move |stream, path, _| {
            if path == "/" {
                reply(
                    stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    page.as_bytes(),
                );
            } else {
                reply(stream, "404 Not Found", "text/plain", "", b"");
            }
        });
        for (dpr, x, y) in [("1", 20, 20), ("1.5", 30, 30), ("2", 40, 40)] {
            let run = run_server_fixture_at_dpr(
                &format!("nested-scroll-{mode}-{dpr}"),
                &server,
                "/",
                5_000,
                dpr,
            );
            assert!(
                run.dom.contains("function,function,0,true"),
                "descriptor: {}",
                run.dom
            );
            assert!(
                run.dom.contains(
                    "get scrollTop,0,set scrollTop,1,true,true,scrollTo,0,true,true,true"
                ),
                "{}",
                run.dom
            );
            assert!(
                run.dom.contains(expected),
                "{mode} {dpr}: {}\nhealth:{}\nerrors:{}",
                run.dom,
                run.stdout,
                run.stderr
            );
            assert!(run.dom.contains("promise:false"), "{}", run.dom);
            if mode == "clip" {
                assert!(!run.dom.contains("event:true"), "{}", run.dom);
            } else {
                assert_eq!(
                    run.dom.matches("event:true:false:100").count(),
                    1,
                    "{}",
                    run.dom
                );
            }
            assert_eq!(png_pixel(&run.png, x, y), color, "{mode} at DPR {dpr}");
            assert!(run.stdout.contains("\"scripts_threw\":0"));
            run.finish();
        }
    }
}

#[test]
fn headless_element_scroll_reclamps_and_validates_promise_overloads() {
    const PAGE: &str = r"<!doctype html><style>html,body{margin:0} #s{width:120px;height:100px;overflow:hidden} #c{width:240px;height:300px;background:rgb(32,64,224)} #log{position:fixed;left:200px;top:0}</style><div id=s><div id=c></div></div><p id=log></p><script>
var s=document.getElementById('s'),c=document.getElementById('c'),log=document.getElementById('log'), out=[];
var order=[];
s.scrollTo(0,150);s.scrollBy({top:NaN});s.scroll({left:30});
out.push([s.scrollTop,s.scrollLeft,c.getBoundingClientRect().y,c.getBoundingClientRect().x].join(','));
s.scrollTo({get behavior(){order.push('behavior');return 'instant'},get left(){order.push('left');return 40},get top(){order.push('top');return 200}});
out.push(order.join(','));out.push([s.scrollTop,s.scrollLeft].join(','));
var detached=document.createElement('div');detached.scrollTop=100;out.push('detached:'+detached.scrollTop);
c.style.height='120px';out.push([s.scrollTop,s.scrollLeft,c.getBoundingClientRect().y].join(','));
var failures=[s.scrollTo(1),s.scrollTo({behavior:'bogus'}),Element.prototype.scrollTo.call(document.createTextNode('x'))];
Promise.all(failures.map(function(p){return p.then(function(){return 'resolved'},function(e){return e instanceof TypeError})})).then(function(v){out.push('bad:'+v.join(','));log.textContent=out.join('|')});
log.textContent=out.join('|');
</script>";
    let run = run_fixture(
        "nested-scroll-overloads-shrink",
        HashMap::from([(
            "/",
            Response::ok("text/html; charset=utf-8", PAGE.as_bytes()),
        )]),
        "/",
        5_000,
    );
    let expected =
        "150,30,-150,-30|behavior,left,top|200,40|detached:0|20,40,-20|bad:true,true,true";
    assert!(
        run.dom.contains(expected),
        "{}\nhealth:{}\nerrors:{}",
        run.dom,
        run.stdout,
        run.stderr
    );
    assert!(run.stdout.contains("\"scripts_threw\":0"));
    run.finish();
}

// Original, silent 160x90 green AVC. Pixel classification tolerates codec
// color conversion; Chrome's curved-edge antialiasing is not bit-identical.
const VIDEO_GEOMETRY_AVC: &[u8] = include_bytes!("fixtures/video-geometry-green.mp4");

fn is_video_green(pixel: [u8; 4]) -> bool {
    pixel[1] > 130
        && i16::from(pixel[1]) > i16::from(pixel[0]) + 50
        && i16::from(pixel[1]) > i16::from(pixel[2]) + 50
}

fn video_green_mask(bytes: &[u8]) -> ([u32; 4], usize) {
    let image = image_codec::load_from_memory_with_format(bytes, image_codec::ImageFormat::Png)
        .expect("actual video screenshot decodes")
        .to_rgba8();
    let mut bounds = [u32::MAX, u32::MAX, 0, 0];
    let mut count = 0;
    for (x, y, pixel) in image.enumerate_pixels() {
        if is_video_green(pixel.0) {
            count += 1;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x + 1);
            bounds[3] = bounds[3].max(y + 1);
        }
    }
    (bounds, count)
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one matrix of measured Chrome AVC geometry reference controls"
)]
fn headless_decoded_video_object_geometry_and_round_clip() {
    struct Case {
        name: &'static str,
        style: &'static str,
        bounds: [[u32; 4]; 3],
        counts: [usize; 3],
        tolerance: [usize; 3],
        rounded: bool,
    }
    // DPR 1/1.5/2, real Chromium 158 decoded AVC reference bounds/counts.
    let cases = [
        Case {
            name: "radius",
            style: "width:160px;height:90px;border-radius:25px;object-fit:fill",
            bounds: [[60, 40, 220, 130], [90, 60, 330, 195], [120, 80, 440, 260]],
            counts: [13833, 31139, 55409],
            tolerance: [40, 60, 80],
            rounded: true,
        },
        Case {
            name: "border-padding-radius",
            style: "width:160px;height:90px;border:8px solid #2040e0;padding:6px;border-radius:25px;object-fit:fill;background:#e02020",
            bounds: [
                [74, 54, 234, 144],
                [111, 81, 351, 216],
                [148, 108, 468, 288],
            ],
            counts: [14292, 32155, 57158],
            tolerance: [20, 30, 40],
            rounded: true,
        },
        Case {
            name: "cover-radius",
            style: "width:100px;height:160px;border-radius:20px;object-fit:cover",
            bounds: [[60, 40, 160, 200], [90, 60, 240, 300], [120, 80, 320, 400]],
            counts: [15638, 35200, 62570],
            tolerance: [40, 60, 80],
            rounded: true,
        },
        Case {
            name: "default-fit",
            style: "width:160px;height:160px",
            bounds: [
                [60, 75, 220, 165],
                [90, 113, 330, 248],
                [120, 150, 440, 330],
            ],
            counts: [14400, 32400, 57600],
            tolerance: [0, 240, 0],
            rounded: false,
        },
        Case {
            name: "author-fill",
            style: "width:160px;height:160px;object-fit:fill",
            bounds: [[60, 40, 220, 200], [90, 60, 330, 300], [120, 80, 440, 400]],
            counts: [25_600, 57_600, 102_400],
            tolerance: [0, 0, 0],
            rounded: false,
        },
        Case {
            name: "position-top",
            style: "width:160px;height:160px;object-fit:contain;object-position:left top",
            bounds: [[60, 40, 220, 130], [90, 60, 330, 195], [120, 80, 440, 260]],
            counts: [14400, 32400, 57600],
            tolerance: [0, 0, 0],
            rounded: false,
        },
        Case {
            name: "position-edge",
            style: "width:100px;height:60px;object-fit:none;object-position:right 10px bottom 20px",
            bounds: [[60, 40, 150, 80], [90, 60, 225, 120], [120, 80, 300, 160]],
            counts: [3600, 8100, 14400],
            tolerance: [0, 0, 0],
            rounded: false,
        },
    ];
    for case in cases {
        let page = format!(
            r"<!doctype html><style>html,body{{margin:0;padding:0;background:white}} #shell{{margin:40px 60px;background:#e02020;width:max-content}} video{{display:block;{}}} #log{{position:fixed;top:0;left:0;color:black;font:9px monospace}}</style><div id=shell><video id=v></video></div><p id=log></p><script>var v=document.getElementById('v');v.muted=true;v.src='/green.mp4';v.play();function report(){{document.getElementById('log').textContent=v.videoWidth+'x'+v.videoHeight+':'+v.readyState}} v.addEventListener('loadeddata',report);setTimeout(report,700);</script>",
            case.style
        );
        let server = TestServer::with_handler(move |stream, path, _| match path {
            "/" => reply(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                "",
                page.as_bytes(),
            ),
            "/green.mp4" => reply(stream, "200 OK", "video/mp4", "", VIDEO_GEOMETRY_AVC),
            _ => reply(stream, "404 Not Found", "text/plain", "", b""),
        });
        for (index, dpr) in ["1", "1.5", "2"].into_iter().enumerate() {
            let run = run_server_fixture_at_dpr(
                &format!("video-{}-{dpr}", case.name),
                &server,
                "/",
                5_000,
                dpr,
            );
            assert!(
                run.dom.contains("160x90:"),
                "actual decoded dimensions {}\n{}",
                run.dom,
                run.stderr
            );
            assert!(run.stdout.contains("\"scripts_threw\":0"));
            let (bounds, count) = video_green_mask(&run.png);
            let bound_tolerance = u32::from(case.name == "default-fit" && index == 1);
            assert!(
                bounds
                    .iter()
                    .zip(case.bounds[index])
                    .all(|(a, b)| a.abs_diff(b) <= bound_tolerance),
                "{} DPR {dpr}: {bounds:?} vs {:?}",
                case.name,
                case.bounds[index]
            );
            assert!(
                count.abs_diff(case.counts[index]) <= case.tolerance[index],
                "{} DPR {dpr}: green count {count}, Chrome {}",
                case.name,
                case.counts[index]
            );
            let [l, t, r, b] = bounds;
            assert!(
                is_video_green(png_pixel(&run.png, l + (r - l) / 2, t + (b - t) / 2)),
                "decoded interior must appear"
            );
            if case.rounded {
                assert!(
                    !is_video_green(png_pixel(&run.png, l, t)),
                    "{} DPR {dpr} video escapes its content-edge corner",
                    case.name
                );
            }
            run.finish();
        }
    }
}

/// Actual HTTP requests and final paint, including the load event's view of
/// deferred images and a source change before a far image is promoted.
#[test]
fn headless_lazy_images_promote_on_scroll_without_blocking_load() {
    const PAGE: &str = r"<!doctype html><style>
    html,body {margin:0} img{display:block} .gap{height:4000px}
    </style><body>
    <img id=eager src=/eager.svg width=60 height=40>
    <img id=near src=/near.svg loading=lazy width=60 height=40>
    <div class=gap></div>
    <img id=far src=/far-old.svg loading=lazy width=60 height=40>
    <div class=gap></div>
    <img id=never src=/never.svg loading=lazy width=60 height=40>
    <div class=gap></div>
    <img id=offscreen-eager src=/offscreen-eager.svg width=60 height=40>
    <script>
    var far=document.getElementById('far'), near=document.getElementById('near');
    window.addEventListener('load',function(){
      document.body.setAttribute('data-load',
        [document.getElementById('eager').complete,
         document.getElementById('offscreen-eager').complete,
         near.complete,far.complete,far.naturalWidth].join(','));
      far.src='/far-new.svg';
    });
    near.addEventListener('load',function(){
      window.scrollTo(0,far.getBoundingClientRect().top+window.scrollY);
    });
    far.addEventListener('load',function(){
      document.body.setAttribute('data-far',far.complete+':'+far.naturalWidth);
    });
    </script></body>";
    const GREEN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="40"><rect width="60" height="40" fill="green"/></svg>"#;
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&requests);
    let server = TestServer::with_handler(move |stream, path, _| {
        log.lock().unwrap().push(path.to_owned());
        if path == "/" {
            reply(stream, "200 OK", "text/html", "", PAGE.as_bytes());
        } else {
            reply(stream, "200 OK", "image/svg+xml", "", GREEN.as_bytes());
        }
    });
    let run = run_server_fixture("lazy-scroll-promote", &server, "/", 8_000);
    let paths = requests.lock().unwrap();
    for p in [
        "/eager.svg",
        "/offscreen-eager.svg",
        "/near.svg",
        "/far-new.svg",
    ] {
        assert_eq!(
            paths.iter().filter(|x| x.as_str() == p).count(),
            1,
            "{paths:?}"
        );
    }
    for p in ["/far-old.svg", "/never.svg"] {
        assert!(!paths.iter().any(|x| x == p), "{paths:?}");
    }
    assert!(
        run.dom.contains("data-load=\"true,true,false,false,0\""),
        "{}",
        run.dom
    );
    assert!(run.dom.contains("data-far=\"true:60\""), "{}", run.dom);
    assert_eq!(png_pixel(&run.png, 10, 10), [0, 128, 0, 255]);
    assert_eq!(health_number(&run.stdout, "images_loaded"), Some(4));
    assert!(run.stdout.contains("\"timed_out\":false"), "{}", run.stdout);
    run.finish();
}

#[test]
fn headless_lazy_far_images_stay_pending_but_invalid_loading_is_eager() {
    const PAGE: &str = r#"<!doctype html><style>
    html,body{margin:0} img{display:block}
    </style><img src=/near.svg loading=LaZy width=60 height=40>
    <div style="height:4500px"></div>
    <img id=far src=/far.svg loading=lazy width=60 height=40>
    <img id=invalid src=/invalid.svg loading=unsupported width=60 height=40>
    <script>window.addEventListener('load',function(){
      document.body.setAttribute('data-state',
      [document.getElementById('far').complete, document.getElementById('far').naturalWidth,
       document.getElementById('invalid').complete].join(','));
    });</script>"#;
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&requests);
    let server = TestServer::with_handler(move |stream, path, _| {
        log.lock().unwrap().push(path.to_owned());
        if path == "/" {
            reply(stream, "200 OK", "text/html", "", PAGE.as_bytes());
        } else {
            reply(stream, "200 OK", "image/svg+xml", "", IMAGE.as_bytes());
        }
    });
    let run = run_server_fixture("lazy-far-pending", &server, "/", 5_000);
    let paths = requests.lock().unwrap();
    assert!(
        paths.iter().any(|x| x == "/near.svg") && paths.iter().any(|x| x == "/invalid.svg"),
        "{paths:?}"
    );
    assert!(!paths.iter().any(|x| x == "/far.svg"), "{paths:?}");
    assert!(
        run.dom.contains("data-state=\"false,0,true\""),
        "{}",
        run.dom
    );
    assert_eq!(health_number(&run.stdout, "images_loaded"), Some(2));
    assert_eq!(png_pixel(&run.png, 2, 2), [0, 170, 0, 255]);
    assert!(run.stdout.contains("\"ready_state\":\"complete\""));
    run.finish();
}

#[test]
fn headless_lazy_picture_selection_and_loading_mutation_survive_deferral() {
    const PAGE: &str = r#"<!doctype html><style>
    html,body{margin:0} img{display:block}
    </style><body>
    <div style="height:4000px"></div>
    <picture><source media="(min-width: 300px)" srcset="/selected.svg 1x, /selected2.svg 2x">
    <img id=picture loading=lazy src=/fallback.svg width=60 height=40></picture>
    <div style="height:4000px"></div>
    <img id=changed loading=lazy src=/changed.svg width=60 height=40>
    <script>
    window.addEventListener('load',function(){
      var p=document.getElementById('picture'), c=document.getElementById('changed');
      document.body.setAttribute('data-before',p.complete+':'+c.complete);
      c.setAttribute('loading','eager');
      c.addEventListener('load',function(){
        window.scrollTo(0,p.getBoundingClientRect().top+window.scrollY);
      });
    });
    </script></body>"#;
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&requests);
    let server = TestServer::with_handler(move |stream, path, _| {
        log.lock().unwrap().push(path.to_owned());
        if path == "/" {
            reply(stream, "200 OK", "text/html", "", PAGE.as_bytes());
        } else {
            reply(stream, "200 OK", "image/svg+xml", "", IMAGE.as_bytes());
        }
    });
    let run = run_server_fixture("lazy-picture-mutation", &server, "/", 5_000);
    let paths = requests.lock().unwrap();
    assert!(
        run.dom.contains("data-before=\"false:false\""),
        "{}",
        run.dom
    );
    for p in ["/changed.svg", "/selected.svg"] {
        assert_eq!(
            paths.iter().filter(|x| x.as_str() == p).count(),
            1,
            "{paths:?}"
        );
    }
    for p in ["/fallback.svg", "/selected2.svg"] {
        assert!(!paths.iter().any(|x| x == p), "{paths:?}");
    }
    assert_eq!(png_pixel(&run.png, 2, 2), [0, 170, 0, 255]);
    assert_eq!(health_number(&run.stdout, "images_loaded"), Some(2));
    run.finish();
}

#[test]
fn headless_lazy_unproven_fixed_and_nested_geometry_still_loads() {
    const PAGE: &str = r#"<!doctype html><style>
    html,body{margin:0} img{display:block}
    </style><body>
    <div style="height:4000px"></div>
    <img id=normal loading=lazy src=/normal.svg width=60 height=40>
    <img loading=lazy style="position:fixed;top:4000px" src=/fixed.svg width=60 height=40>
    <div style="height:30px;overflow:auto"><div style="height:3500px"></div>
    <img loading=lazy src=/nested.svg width=60 height=40></div></body>"#;
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&requests);
    let server = TestServer::with_handler(move |stream, path, _| {
        log.lock().unwrap().push(path.to_owned());
        if path == "/" {
            reply(stream, "200 OK", "text/html", "", PAGE.as_bytes());
        } else {
            reply(stream, "200 OK", "image/svg+xml", "", IMAGE.as_bytes());
        }
    });
    let run = run_server_fixture("lazy-unproven-geometry", &server, "/", 5_000);
    let paths = requests.lock().unwrap();
    for p in ["/fixed.svg", "/nested.svg"] {
        assert_eq!(
            paths.iter().filter(|x| x.as_str() == p).count(),
            1,
            "{paths:?}"
        );
    }
    assert!(!paths.iter().any(|x| x == "/normal.svg"), "{paths:?}");
    assert_eq!(health_number(&run.stdout, "images_loaded"), Some(2));
    run.finish();
}

#[test]
fn network_child_document_executes_ordered_classic_scripts_before_parent_load() {
    let page = br"<!doctype html><p id=out>not loaded</p><iframe id=f src='/child/frame.html'></iframe><script>
        var log=[];
        document.getElementById('f').addEventListener('load',function(){log.push('frame');});
        window.addEventListener('load',function(){log.push('parent');document.getElementById('out').textContent=log.join(',');});
    </script>";
    let child = br"<!doctype html><script>parent.log.push('inline');</script><script src='one.js'></script><script>parent.log.push('middle');</script><script src='two.js'></script><script>addEventListener('load',function(){parent.log.push('child')});</script>";
    let run = run_fixture(
        "nested-network",
        HashMap::from([
            ("/", Response::ok("text/html", page.as_slice())),
            (
                "/child/frame.html",
                Response::ok("text/html", child.as_slice()),
            ),
            (
                "/child/one.js",
                Response::ok("application/javascript", b"parent.log.push('one');"),
            ),
            (
                "/child/two.js",
                Response::ok("text/javascript", b"parent.log.push('two');"),
            ),
        ]),
        "/",
        3000,
    );
    assert!(
        run.dom.contains("inline,one,middle,two,child,frame,parent"),
        "{}\n{}\n{}",
        run.dom,
        run.stdout,
        run.stderr
    );
    assert_eq!(health_number(&run.stdout, "page_fetches"), Some(3));
    run.finish();
}

#[test]
fn parent_csp_prevents_new_frame_networking_and_redirected_frames_never_execute() {
    use std::sync::atomic::AtomicUsize;
    const PARENT: &[u8] = br"<!doctype html><p id=out>initial</p><iframe src='/child'></iframe><script>addEventListener('load',function(){document.getElementById('out').textContent=typeof secret;});</script>";
    let child_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&child_hits);
    let csp = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(
            stream,
            "200 OK",
            "text/html",
            "Content-Security-Policy: frame-src 'none'\r\n",
            PARENT,
        ),
        "/child" => {
            hits.fetch_add(1, Ordering::Relaxed);
            reply(
                stream,
                "200 OK",
                "text/html",
                "",
                b"<script>parent.secret=1;</script>",
            );
        }
        _ => reply(stream, "404 Not Found", "text/plain", "", b"not found"),
    });
    let restricted = run_server_fixture("nested-csp", &csp, "/", 2000);
    assert_eq!(child_hits.load(Ordering::Relaxed), 0);
    assert!(
        restricted.dom.contains(">undefined</p>"),
        "{}",
        restricted.dom
    );
    restricted.finish();
    let target_hits = Arc::new(AtomicUsize::new(0));
    let counted_target = Arc::clone(&target_hits);
    let redirect = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", PARENT),
        "/child" => reply(
            stream,
            "302 Found",
            "text/plain",
            "Location: /redirected\r\n",
            b"",
        ),
        "/redirected" => {
            counted_target.fetch_add(1, Ordering::Relaxed);
            reply(
                stream,
                "200 OK",
                "text/html",
                "",
                b"<script>parent.secret=1;</script>",
            );
        }
        _ => reply(stream, "404 Not Found", "text/plain", "", b"not found"),
    });
    let result = run_server_fixture("nested-redirect", &redirect, "/", 2000);
    assert!(result.dom.contains(">undefined</p>"), "{}", result.dom);
    assert_eq!(target_hits.load(Ordering::Relaxed), 0);
    result.finish();
}

#[test]
fn nested_document_and_script_redirects_do_not_contact_cross_origin_target() {
    use std::sync::atomic::AtomicUsize;
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&hits);
    let other = TestServer::with_handler(move |stream, _, _| {
        observed.fetch_add(1, Ordering::Relaxed);
        reply(stream, "200 OK", "text/javascript", "", b"parent.secret=1;");
    });
    let location = format!("Location: {}redirected\r\n", other.url());
    let parent = br"<!doctype html><p id=out>initial</p><iframe src='/redirect-frame'></iframe><iframe src='/child'></iframe><script>addEventListener('load',function(){document.getElementById('out').textContent=typeof secret+':'+typeof continued;});</script>";
    let child = br"<!doctype html><script src='/redirect-script'></script><script>parent.continued=1;</script>";
    let host = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", parent),
        "/child" => reply(stream, "200 OK", "text/html", "", child),
        "/redirect-frame" | "/redirect-script" => {
            reply(stream, "302 Found", "text/plain", &location, &[]);
        }
        _ => reply(stream, "404 Not Found", "text/plain", "", b"not found"),
    });
    let result = run_server_fixture("nested-cross-redirect", &host, "/", 3000);
    assert!(
        result.dom.contains(">undefined:number</p>"),
        "{}",
        result.dom
    );
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    result.finish();
}

#[test]
fn child_document_missing_type_is_sniffed_but_explicit_inert_and_nosniff_are_not_executed() {
    const PARENT: &[u8] = br"<!doctype html><p id=out>initial</p><iframe src='/unknown'></iframe><iframe src='/plain'></iframe><iframe src='/nosniff'></iframe><iframe src='/attachment'></iframe><script>var log=[];addEventListener('load',function(){document.getElementById('out').textContent=log.join(',')});</script>";
    let server = TestServer::with_handler(move |mut stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", PARENT),
        "/unknown" | "/nosniff" => {
            let (body, header) = if path == "/unknown" {
                (
                    b"<!doctype html><script>parent.log.push('unknown')</script>".as_slice(),
                    "",
                )
            } else {
                (
                    b"<!doctype html><script>parent.log.push('nosniff')</script>".as_slice(),
                    "X-Content-Type-Options: nosniff\r\n",
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
        }
        "/plain" => reply(
            stream,
            "200 OK",
            "text/plain",
            "",
            b"<!doctype html><script>parent.log.push('plain')</script>",
        ),
        "/attachment" => reply(
            stream,
            "200 OK",
            "text/html",
            "Content-Disposition: attachment\r\n",
            b"<!doctype html><script>parent.log.push('attachment')</script>",
        ),
        _ => reply(stream, "404 Not Found", "text/plain", "", b"not found"),
    });
    let run = run_server_fixture("nested-mime", &server, "/", 3000);
    assert!(
        run.dom.contains(">unknown</p>"),
        "{}\n{}\n{}",
        run.dom,
        run.stdout,
        run.stderr
    );
    run.finish();
}

#[test]
fn child_dynamic_import_uses_own_realm_and_restricts_every_graph_hop() {
    use std::sync::atomic::AtomicUsize;
    let foreign_hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&foreign_hits);
    let foreign = TestServer::with_handler(move |stream, _, _| {
        counted.fetch_add(1, Ordering::Relaxed);
        reply(
            stream,
            "200 OK",
            "text/javascript",
            "",
            b"export const x=999;",
        );
    });
    let foreign_url = format!("{}foreign.js", foreign.url());
    let redirect = format!("Location: {foreign_url}\r\n");
    let child = format!(
        r"<!doctype html><script>
        globalThis.marker=37;
        import('./root.js').then(ns=>parent.record('ok:'+ns.x),e=>parent.record('unexpected:'+e.name));
        import('parent-only').then(()=>parent.record('badAlias'),e=>parent.record('alias:'+e.name));
        import('{foreign_url}').then(()=>parent.record('badEntry'),e=>parent.record('entry:'+e.name));
        import('./bad-dependency.js').then(()=>parent.record('badDep'),e=>parent.record('dep:'+e.name));
        import('./redirect.js').then(()=>parent.record('badRedirect'),e=>parent.record('redirect:'+e.name));
        import('./wrong.js').then(()=>parent.record('badMime'),e=>parent.record('mime:'+e.name));
        import('./attrs.js',{{with:{{type:'json'}}}}).then(()=>parent.record('badAttrs'),e=>parent.record('attrs:'+e.name));
        import('./static-attrs.js').then(()=>parent.record('badStaticAttrs'),e=>parent.record('staticAttrs:'+e.name));
    </script>"
    );
    let bad_dependency = format!("import {{x}} from '{foreign_url}'; export {{x}};");
    let main = br#"<!doctype html><p id=out>initial</p>
      <script type=importmap>{"imports":{"parent-only":"/parent-only.js"}}</script>
      <script>globalThis.marker=5;var marks=[];function record(x){marks.push(x);document.getElementById('out').textContent=marks.sort().join(',')+';parent:'+marker;}</script>
      <iframe src='/child/frame.html'></iframe>"#;
    let alias_hits = Arc::new(AtomicUsize::new(0));
    let alias_counted = Arc::clone(&alias_hits);
    let attrs_hits = Arc::new(AtomicUsize::new(0));
    let attrs_counted = Arc::clone(&attrs_hits);
    let server = TestServer::with_handler(move |stream, path, _| match path {
        "/" => reply(stream, "200 OK", "text/html", "", main),
        "/child/frame.html" => reply(stream, "200 OK", "text/html", "", child.as_bytes()),
        "/child/root.js" => reply(
            stream,
            "200 OK",
            "text/javascript",
            "",
            b"import {v} from './dep.js';export const x=v+globalThis.marker;",
        ),
        "/child/dep.js" => reply(
            stream,
            "200 OK",
            "application/javascript",
            "",
            b"export const v=5;",
        ),
        "/child/bad-dependency.js" => reply(
            stream,
            "200 OK",
            "text/javascript",
            "",
            bad_dependency.as_bytes(),
        ),
        "/child/redirect.js" => reply(stream, "302 Found", "text/plain", &redirect, b""),
        "/child/wrong.js" => reply(stream, "200 OK", "text/plain", "", b"export const x=1;"),
        "/parent-only.js" => {
            alias_counted.fetch_add(1, Ordering::Relaxed);
            reply(
                stream,
                "200 OK",
                "text/javascript",
                "",
                b"export const x=1;",
            );
        }
        "/child/static-attrs.js" => reply(
            stream,
            "200 OK",
            "text/javascript",
            "",
            br#"import x from './attrs.js' with {type:"json"};export {x};"#,
        ),
        "/child/attrs.js" => {
            attrs_counted.fetch_add(1, Ordering::Relaxed);
            reply(
                stream,
                "200 OK",
                "text/javascript",
                "",
                b"export const x=1;",
            );
        }
        _ => reply(stream, "404 Not Found", "text/plain", "", b"not found"),
    });
    let run = run_server_fixture("child-dynamic-modules", &server, "/", 6000);
    assert!(run.dom.contains("alias:TypeError,attrs:TypeError,dep:TypeError,entry:TypeError,mime:TypeError,ok:42,redirect:TypeError,staticAttrs:TypeError;parent:5"), "{}\n{}\n{}", run.dom, run.stdout, run.stderr);
    assert_eq!(foreign_hits.load(Ordering::Relaxed), 0);
    assert_eq!(alias_hits.load(Ordering::Relaxed), 0);
    assert_eq!(attrs_hits.load(Ordering::Relaxed), 0);
    run.finish();
}

#[test]
fn child_document_lifecycle_and_frame_load_markup_match_native_event_order() {
    let main = br#"<!doctype html><p id=out>initial</p><script>
         var marks=[];function record(x){marks.push(x);document.getElementById('out').textContent=marks.join(',')}
         addEventListener('load',()=>record('parent-load'));
    </script><iframe src='/child' onload="record('frame:'+this.contentDocument.readyState+':'+(this.contentDocument.defaultView===this.contentWindow))"></iframe>"#;
    let child = br"<!doctype html><script>
        parent.record('script:'+document.readyState);
        document.addEventListener('readystatechange',()=>parent.record('state:'+document.readyState));
        document.addEventListener('DOMContentLoaded',e=>parent.record('document:'+document.readyState+':'+(e.target===document)));
        addEventListener('DOMContentLoaded',e=>parent.record('window:'+e.bubbles));
        addEventListener('load',()=>parent.record('load:'+document.readyState));
    </script>";
    let run = run_fixture(
        "child-lifecycle-native",
        HashMap::from([
            ("/", Response::ok("text/html", main.as_slice())),
            ("/child", Response::ok("text/html", child.as_slice())),
        ]),
        "/",
        3000,
    );
    assert!(run.dom.contains("script:loading,state:interactive,document:interactive:true,window:true,state:complete,load:complete,frame:complete:true,parent-load"),"{}\n{}\n{}",run.dom,run.stdout,run.stderr);
    run.finish();
}

#[test]
fn dynamic_module_parser_and_fetch_failures_have_distinct_error_types() {
    let main=br#"<!doctype html><p id=out>initial</p><script>
        var marks=[];function record(s){marks.push(s);document.getElementById('out').textContent=marks.sort().join(',')}
        function check(label,url){import(url).then(()=>record(label+':unexpected'),e=>record(label+':'+e.name))}
        check('rootParse','/parse.js');check('rootFetch','/missing.js');check('rootDepParse','/dep-parse.js');check('rootDepFetch','/dep-fetch.js');
        check('rootLink','/link.js');check('rootThrow','/throw.js');
    </script><iframe src='/child'></iframe>"#;
    let child=br"<!doctype html><script>
        function check(label,url){import(url).then(()=>parent.record(label+':unexpected'),e=>parent.record(label+':'+e.name))}
        check('childParse','/parse.js');check('childFetch','/missing.js');check('childDepParse','/dep-parse.js');check('childDepFetch','/dep-fetch.js');
        check('childLink','/link.js');check('childThrow','/throw.js');
    </script>";
    let run = run_fixture(
        "dynamic-module-errors",
        HashMap::from([
            ("/", Response::ok("text/html", main.as_slice())),
            ("/child", Response::ok("text/html", child.as_slice())),
            ("/parse.js", Response::ok("text/javascript", b"let =;")),
            (
                "/dep-parse.js",
                Response::ok("text/javascript", b"import './parse.js';"),
            ),
            (
                "/dep-fetch.js",
                Response::ok("text/javascript", b"import './missing.js';"),
            ),
            (
                "/link.js",
                Response::ok("text/javascript", b"import { missing } from './valid.js';"),
            ),
            (
                "/valid.js",
                Response::ok("text/javascript", b"export const value = 1;"),
            ),
            (
                "/throw.js",
                Response::ok("text/javascript", b"throw new RangeError('module error');"),
            ),
        ]),
        "/",
        6000,
    );
    assert!(run.dom.contains("childDepFetch:TypeError,childDepParse:SyntaxError,childFetch:TypeError,childLink:SyntaxError,childParse:SyntaxError,childThrow:RangeError,rootDepFetch:TypeError,rootDepParse:SyntaxError,rootFetch:TypeError,rootLink:SyntaxError,rootParse:SyntaxError,rootThrow:RangeError"),"{}\n{}\n{}",run.dom,run.stdout,run.stderr);
    run.finish();
}

#[test]
fn child_parser_module_elements_defer_and_link_in_their_own_document() {
    let main = br#"<!doctype html><p id=out>initial</p><script>var marks=[];function record(x){marks.push(x);document.getElementById('out').textContent=marks.join(',')}addEventListener('load',()=>record('parent-load'));</script><iframe src='/child' onload="record('frame-load')"></iframe>"#;
    let child=br#"<!doctype html><script>
       parent.record('classic1');globalThis.marker=37;
       addEventListener('DOMContentLoaded',()=>parent.record('domcontent'));
       addEventListener('load',()=>parent.record('child-load'));
    </script><script type=module src='/lib/root.js' onload="parent.record('script-load')" onerror="parent.record('script-error')"></script>
    <script>parent.record('classic2')</script>
    <script type=module>import {v} from '/lib/dep.js';parent.record('inline:'+v+':'+import.meta.url.endsWith('/child'));</script>"#;
    let run = run_fixture(
        "child-parser-module",
        HashMap::from([
            ("/", Response::ok("text/html", main.as_slice())),
            ("/child", Response::ok("text/html", child.as_slice())),
            (
                "/lib/root.js",
                Response::ok(
                    "text/javascript",
                    b"import {v} from './dep.js';parent.record('module:'+(v+globalThis.marker));",
                ),
            ),
            (
                "/lib/dep.js",
                Response::ok("text/javascript", b"export const v=5;"),
            ),
        ]),
        "/",
        4000,
    );
    assert!(run.dom.contains("classic1,classic2,module:42,script-load,inline:5:true,domcontent,child-load,frame-load,parent-load"),"{}\n{}\n{}",run.dom,run.stdout,run.stderr);
    run.finish();
}

#[test]
fn child_parser_modules_report_parse_fetch_evaluation_and_pending_await_correctly() {
    let main=br#"<!doctype html><p id=out>initial</p><script>var marks=[];function record(x){marks.push(x);document.getElementById('out').textContent=marks.join(',')}addEventListener('load',()=>record('parent-load'));</script><iframe src='/child' onload="record('frame-load')"></iframe>"#;
    let child=br#"<!doctype html><script>
        addEventListener('error',e=>parent.record('window:'+e.error.name));
        addEventListener('DOMContentLoaded',()=>parent.record('domcontent'));
        addEventListener('load',()=>parent.record('child-load'));
    </script>
    <script type=module src='/parse.js' onload="parent.record('parse-load')" onerror="parent.record('parse-error')"></script>
    <script type=module src='/missing.js' onload="parent.record('missing-load')" onerror="parent.record('missing-error')"></script>
    <script type=module src='/throw.js' onload="parent.record('throw-load')" onerror="parent.record('throw-error')"></script>
    <script type=module src='/tla.js' onload="parent.record('tla-load')" onerror="parent.record('tla-error')"></script>"#;
    let run=run_fixture("child-parser-module-failures",HashMap::from([
        ("/",Response::ok("text/html",main.as_slice())),
        ("/child",Response::ok("text/html",child.as_slice())),
        ("/parse.js",Response::ok("text/javascript",b"let =;")),
        ("/throw.js",Response::ok("text/javascript",b"parent.record('before-throw');throw new RangeError('module error');")),
        ("/tla.js",Response::ok("text/javascript",b"parent.record('tla-before');await new Promise(r=>setTimeout(r,100));parent.record('tla-after');")),
    ]),"/",4000);
    assert!(run.dom.contains("window:SyntaxError,parse-load,missing-error,before-throw,window:RangeError,throw-load,tla-before,tla-load,domcontent,child-load,frame-load,parent-load,tla-after"),"{}\n{}\n{}",run.dom,run.stdout,run.stderr);
    run.finish();
}

#[test]
fn child_module_map_shares_real_fetch_parse_and_evaluation_only_within_each_document() {
    let main = br#"<!doctype html><pre id=result>initial</pre><script>var marks=[];function record(x){marks.push(x);document.querySelector('#result').textContent=marks.sort().join('|')}</script><iframe src='/child/a'></iframe><iframe src='/child/b'></iframe>"#;
    let child = br#"<!doctype html><script>
       globalThis.evals=0;let label=location.pathname.slice(-1);
       async function check(kind){
         let a=import('/'+kind+'.js'),b=import('/'+kind+'.js');
         let vals=await Promise.allSettled([a,b]);let x=vals[0],y=vals[1];
         let key=x.status==='fulfilled'?'value':'reason';
         let z=(await Promise.allSettled([import('/'+kind+'.js')]))[0];
         parent.record(label+':'+kind+':'+x.status+':'+(x[key]===y[key])+':'+(x[key]===z[key])+':'+(x.status==='fulfilled'?x.value.value:x.reason.name))}
       (async()=>{for(let k of ['ok','syntax','missing','throw'])await check(k);parent.record(label+':evals:'+evals)})();
       </script>"#;
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&requests);
    let server = TestServer::with_handler(move |stream, path, _| {
        log.lock().unwrap().push(path.to_owned());
        let (status, mime, bytes): (&str, &str, &[u8]) = match path {
            "/" => ("200 OK", "text/html", main),
            "/child/a" | "/child/b" => ("200 OK", "text/html", child),
            "/ok.js" => (
                "200 OK",
                "text/javascript",
                b"globalThis.evals++;export const value=evals;",
            ),
            "/syntax.js" => ("200 OK", "text/javascript", b"let =;"),
            "/throw.js" => (
                "200 OK",
                "text/javascript",
                b"globalThis.evals++;throw new Error('boom');",
            ),
            _ => ("404 Not Found", "text/plain", b"missing"),
        };
        reply(stream, status, mime, "Cache-Control: no-store\r\n", bytes);
    });
    let run = run_server_fixture("child-exact-module-map", &server, "/", 4000);
    let expected = "a:evals:2|a:missing:rejected:false:false:TypeError|a:ok:fulfilled:true:true:1|a:syntax:rejected:true:true:SyntaxError|a:throw:rejected:true:true:Error|b:evals:2|b:missing:rejected:false:false:TypeError|b:ok:fulfilled:true:true:1|b:syntax:rejected:true:true:SyntaxError|b:throw:rejected:true:true:Error";
    assert!(
        run.dom.contains(expected),
        "{}\n{}\n{}",
        run.dom,
        run.stdout,
        run.stderr
    );
    let paths = requests.lock().unwrap();
    for (path, count) in [
        ("/ok.js", 2),
        ("/syntax.js", 2),
        ("/throw.js", 2),
        ("/missing.js", 4),
    ] {
        assert_eq!(
            paths.iter().filter(|x| x.as_str() == path).count(),
            count,
            "{paths:?}"
        );
    }
    drop(paths);
    run.finish();
}
