//! Session history through the shipped headless binary, including work queued
//! by popstate callbacks outside a normal page task.

use std::fs;
use std::process::Command;

#[test]
fn router_traversal_preserves_document_state_and_discards_the_forward_branch() {
    let dir = std::env::temp_dir().join(format!("render-router-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let html = dir.join("history.html");
    let dom = dir.join("dom.html");
    fs::write(
        &html,
        r#"<!doctype html><pre id="trace"></pre><script>
        const trace = document.getElementById('trace');
        history.replaceState({id:0}, '', '?route=home');
        history.pushState({id:1}, '', '?route=detail');
        history.pushState({id:2}, '', '?route=extra');
        window.addEventListener('popstate', function (event) {
            trace.textContent += [event.state.id, history.state.id, location.search,
                history.length].join(':') + '|';
            if (event.state.id === 0) {
                Promise.resolve().then(function () {
                    setTimeout(function () { history.forward(); }, 5);
                });
            } else {
                history.pushState({id:3}, '', '?route=other');
                trace.textContent += 'new=' + history.length;
                history.forward();
            }
        });
        history.go(-2);
        trace.textContent += 'sync|';
    </script>"#,
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_render-headless"))
        .arg("--url")
        .arg(&html)
        .arg("--out")
        .arg(dir.join("history.png"))
        .arg("--dump-dom")
        .arg(&dom)
        .arg("--print-health")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = fs::read_to_string(dom).unwrap();
    assert!(
        text.contains(">sync|0:0:?route=home:3|1:1:?route=detail:3|new=3</pre>"),
        "{text}"
    );
    let report = String::from_utf8(result.stdout).unwrap();
    for field in [
        r#""navigations":0"#,
        r#""timed_out":false"#,
        r#""scripts_threw":0"#,
        r#"history.html?route=other""#,
    ] {
        assert!(report.contains(field), "{report}");
    }
    fs::remove_dir_all(dir).unwrap();
}
