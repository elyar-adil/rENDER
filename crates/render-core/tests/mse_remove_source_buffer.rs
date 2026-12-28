//! MSE single-track removal and replacement through actual Page tasks,
//! real fragmented AVC decoding and the page's published image resources.
use render_core::page::Page;
use std::time::Duration;

const MOVIE: &[u8] = include_bytes!("../../render-js/tests/fixtures/fragmented-avc-silent.mp4");

fn pump(page: &mut Page, millis: u64) {
    let outcome = page
        .pump_until_idle_without_render(Duration::from_millis(millis))
        .unwrap();
    for (_, result) in outcome.task_results {
        assert!(result.is_ok(), "{result:?}");
    }
}

fn run(page: &mut Page, millis: u64, script: &str) -> String {
    page.queue_script(script).unwrap();
    pump(page, millis);
    page.document_title().unwrap_or_default()
}

fn setup(page: &mut Page) {
    page.queue_script(format!("var bytes = new Uint8Array({MOVIE:?});"))
        .unwrap();
    let trace = run(
        page,
        0,
        r#"
        var v=document.getElementById('v'), m=new MediaSource(), b;
        var trace=[], mime='video/mp4; codecs="avc1.64001f"';
        var all = m.sourceBuffers, active=m.activeSourceBuffers;
        function log(s) { trace.push(s);document.title=trace.join('|'); }
        function error(action) { try { action();return 'none'; } catch(e) { return e.name; } }
        all.addEventListener('removesourcebuffer', function(e){ log('allRemove:'+e.isTrusted); });
        active.addEventListener('removesourcebuffer', function(e){ log('activeRemove:'+e.isTrusted); });
        m.addEventListener('sourceopen',function(){
            b=m.addSourceBuffer(mime);log('opened');
        });
        v.src=URL.createObjectURL(m);
        "#,
    );
    assert_eq!(trace, "opened");
}

#[test]
fn pending_append_removal_aborts_and_releases_identity_without_detaching() {
    let mut page = Page::new("<!doctype html><video id=v></video>");
    setup(&mut page);
    let trace = run(
        &mut page,
        25,
        r"
        var old=b;
        old.addEventListener('updatestart',function(){log('start');});
        old.addEventListener('abort',function(e){log('abort:'+e.isTrusted+':'+old.updating);});
        old.addEventListener('updateend',function(e){log('updateend:'+e.isTrusted+':'+old.updating);});
        old.addEventListener('error',function(){log('staleError');});
        old.addEventListener('update',function(){log('staleUpdate');});
        old.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));
        m.removeSourceBuffer(old);
        log('removed:'+m.readyState+':'+all.length+':'+active.length+':'+old.updating+':'+(all[0]===undefined));
        log('errors:'+error(function(){m.removeSourceBuffer(old);})+':'+error(function(){m.removeSourceBuffer({});})+':'+error(function(){old.appendBuffer(bytes);})+':'+error(function(){var r=old.buffered;}));
        b=m.addSourceBuffer(mime);
        log('new:'+(b!==old)+':'+(all[0]===b)+':'+active.length);
        b.appendBuffer(bytes);
        ",
    );
    assert!(trace.contains("removed:open:0:0:false:true"), "{trace}");
    assert!(
        trace.contains("errors:NotFoundError:TypeError:InvalidStateError:InvalidStateError"),
        "{trace}"
    );
    assert!(trace.contains("new:true:true:0"), "{trace}");
    assert!(
        trace.contains("abort:true:false|updateend:true:false|allRemove:true"),
        "{trace}"
    );
    assert!(
        !trace.contains("staleError") && !trace.contains("staleUpdate"),
        "{trace}"
    );
    pump(&mut page, 50);
    let trace = run(
        &mut page,
        75,
        "log('newRange:'+b.buffered.start(0)+':'+b.buffered.end(0)+':'+active.length);",
    );
    assert!(trace.contains("newRange:0:4:1"), "{trace}");
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
}

#[test]
fn initialized_track_replacement_clears_old_frame_preserves_play_intent_and_finishes() {
    let mut page = Page::new("<!doctype html><video id=v></video>");
    setup(&mut page);
    run(
        &mut page,
        25,
        "b.appendBuffer(bytes); v.play().then(function(){log('playing');});",
    );
    for millis in [50, 100, 200, 350, 500] {
        pump(&mut page, millis);
    }
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
    let trace = run(
        &mut page,
        600,
        r"
        var position=v.currentTime;
        log('before:'+(position>0)+':'+(!v.paused));
        m.removeSourceBuffer(b);
        log('removed:'+m.readyState+':'+m.duration+':'+v.buffered.length+':'+v.readyState+':'+(v.currentTime===position)+':'+(!v.paused));
        ",
    );
    assert!(trace.contains("before:true:true"), "{trace}");
    assert!(
        trace.contains("removed:open:Infinity:0:1:true:true"),
        "{trace}"
    );
    assert!(
        trace.contains("activeRemove:true|allRemove:true"),
        "{trace}"
    );
    let (_, resources) = page.publish_render_resources();
    assert_eq!(
        resources.video_frame_nodes(),
        [] as [render_core::dom::NodeId; 0]
    );
    pump(&mut page, 900);
    let trace = run(
        &mut page,
        950,
        "log('frozen:'+(v.currentTime===position)); b=m.addSourceBuffer(mime);b.appendBuffer(bytes);",
    );
    assert!(trace.contains("frozen:true"), "{trace}");
    for millis in [1000, 1200, 1400, 1600] {
        pump(&mut page, millis);
    }
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
    let trace = run(
        &mut page,
        1700,
        "log('resumed:'+(v.currentTime>position)+':'+(!v.paused)); m.endOfStream();log('ended:'+m.readyState+':'+m.duration); m.removeSourceBuffer(b);log('removedEnded:'+m.readyState+':'+m.duration+':'+all.length);",
    );
    assert!(trace.contains("resumed:true:true"), "{trace}");
    assert!(
        trace.contains("ended:ended:4|removedEnded:ended:4:0"),
        "{trace}"
    );
    let (_, resources) = page.publish_render_resources();
    assert_eq!(
        resources.video_frame_nodes(),
        [] as [render_core::dom::NodeId; 0]
    );
    let trace = run(&mut page, 1800, "v.src='';");
    assert!(!trace.contains("staleError"), "{trace}");
    let trace = run(
        &mut page,
        1850,
        "log('closed:'+m.readyState+':'+isNaN(m.duration));",
    );
    assert!(trace.contains("closed:closed:true"), "{trace}");
}
