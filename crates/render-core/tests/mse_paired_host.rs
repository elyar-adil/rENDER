//! Experimental host-opt-in DOM two-track proof using actual Page tasks,
//! authored clear fragmented AVC/AAC fixtures and the real PCM output bridge.
use render_core::page::Page;
use render_js::video::AudioOutput;
use std::cell::RefCell;
use std::time::Duration;

const VIDEO: &[u8] = include_bytes!("../../render-js/tests/fixtures/fragmented-avc-silent.mp4");
const AUDIO: &[u8] = include_bytes!("../../render-js/tests/fixtures/fragmented-aac-signal.mp4");

thread_local! {
    static PCM: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
}

struct Capture;
impl AudioOutput for Capture {
    fn queued_frames(&self) -> usize {
        PCM.with(|pcm| pcm.borrow().len() / 2)
    }
    fn write(&mut self, samples: &[f32]) {
        PCM.with(|pcm| pcm.borrow_mut().extend_from_slice(samples));
    }
    fn clear(&mut self) {
        PCM.with(|pcm| pcm.borrow_mut().clear());
    }
    fn set_gain(&mut self, _gain: f32) {}
}

fn capture(rate: u32) -> Option<Box<dyn AudioOutput>> {
    (rate == 16000).then(|| Box::new(Capture) as Box<dyn AudioOutput>)
}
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
fn page_with_host(audio_first: bool) -> Page {
    Capture.clear();
    let mut page = Page::new("<!doctype html><video id=v></video>");
    page.runtime_mut().set_audio_output(capture);
    page.runtime_mut().set_experimental_paired_mse(true);
    page.queue_script(format!("var vb=new Uint8Array({VIDEO:?}), ab=new Uint8Array({AUDIO:?});var audioFirst={audio_first};")).unwrap();
    let trace = run(
        &mut page,
        0,
        r#"
        var v=document.getElementById('v'), m=new MediaSource(), a,b;
        var am='audio/mp4; codecs="mp4a.40.2"', vm='video/mp4; codecs="avc1.64001f"';
        var all=m.sourceBuffers, active=m.activeSourceBuffers, trace=[];
        function log(s) { trace.push(s);document.title=trace.join('|'); }
        function error(action) { try {action();return 'none';}catch(e){return e.name;} }
        function watch(target,key) {
            for (var kind of ['updatestart','update','abort','error','updateend']) {
                (function(kind){target.addEventListener(kind,function(e){log(key+kind+':'+e.isTrusted+':'+target.updating);});})(kind);
            }
        }
        all.addEventListener('addsourcebuffer',function(e){log('allAdd:'+e.isTrusted);});
        all.addEventListener('removesourcebuffer',function(e){log('allRemove:'+e.isTrusted);});
        active.addEventListener('addsourcebuffer',function(e){log('activeAdd:'+e.isTrusted);});
        active.addEventListener('removesourcebuffer',function(e){log('activeRemove:'+e.isTrusted);});
        m.addEventListener('sourceopen',function(){
            if(audioFirst){a=m.addSourceBuffer(am);b=m.addSourceBuffer(vm);}
            else{b=m.addSourceBuffer(vm);a=m.addSourceBuffer(am);}
            watch(a,'a');watch(b,'b');
            log('opened:'+MediaSource.isTypeSupported(am)+':'+all.length+':'+active.length+':'+(all[0]===(audioFirst?a:b))+':'+(all[1]===(audioFirst?b:a)));
            log('quota:'+error(function(){m.addSourceBuffer(am);})+':'+error(function(){m.addSourceBuffer(vm);}));
        });
        m.addEventListener('sourceended',function(e){log('sourceended:'+e.isTrusted);});
        m.addEventListener('sourceclose',function(e){log('sourceclose:'+e.isTrusted);});
        v.src=URL.createObjectURL(m);
        "#,
    );
    assert!(trace.contains("opened:true:2:0:true:true"), "{trace}");
    assert!(
        trace.contains("quota:QuotaExceededError:QuotaExceededError"),
        "{trace}"
    );
    page
}

#[test]
fn default_or_factory_missing_does_not_advertise_or_admit_aac() {
    for opt_in in [false, true] {
        let mut page = Page::new("<!doctype html><video id=v></video>");
        if !opt_in {
            page.runtime_mut().set_audio_output(capture);
        }
        page.runtime_mut().set_experimental_paired_mse(opt_in);
        let title = run(
            &mut page,
            0,
            r#"
            var v=document.getElementById('v'), m=new MediaSource();
            var am='audio/mp4; codecs="mp4a.40.2"';
            m.addEventListener('sourceopen',function(){
                try {m.addSourceBuffer(am);document.title='unexpected';}
                catch(e){document.title=MediaSource.isTypeSupported(am)+':'+e.name;}
            });
            v.src=URL.createObjectURL(m);
        "#,
        );
        assert_eq!(title, "false:NotSupportedError");
    }
}

fn check_paired_append_stall_resume(page: &mut Page) {
    let trace = run(
        page,
        25,
        "b.appendBuffer(vb);log('pendingV:'+b.updating+':'+a.updating);v.play().then(function(){log('playResolved');});",
    );
    assert!(trace.contains("pendingV:true:false"), "{trace}");
    for ms in [50, 100, 200] {
        pump(page, ms);
    }
    let trace = run(
        page,
        210,
        "log('beforeAudio:'+b.buffered.end(0)+':'+a.buffered.length+':'+v.buffered.length+':'+active.length+':'+v.currentTime);",
    );
    assert!(trace.contains("beforeAudio:4:0:0:1:0"), "{trace}");
    assert!(!trace.contains("playResolved"), "{trace}");
    assert_eq!(Capture.queued_frames(), 0);
    let trace = run(
        page,
        220,
        "a.appendBuffer(ab.subarray(0,1656));log('pendingA:'+a.updating+':'+b.updating+':'+a.buffered.length);",
    );
    assert!(trace.contains("pendingA:true:false:0"), "{trace}");
    let trace = run(
        page,
        230,
        "log('partial:'+a.buffered.length+':'+active.length+':'+(active[0]===(audioFirst?a:b))+':'+(active[1]===(audioFirst?b:a)));a.appendBuffer(ab.subarray(1656,1657));",
    );
    assert!(trace.contains("partial:0:2:true:true"), "{trace}");
    assert_eq!(trace.matches("allAdd:true").count(), 2);
    assert_eq!(trace.matches("activeAdd:true").count(), 2);
    // Real GC between queued source operations must trace both identities.
    run(page, 235, "a=null;b=null;");
    page.runtime_mut().collect_garbage();
    run(page, 236, "a=all[audioFirst?0:1];b=all[audioFirst?1:0];");
    for ms in [240, 300, 360] {
        pump(page, ms);
    }
    let trace = run(
        page,
        365,
        "log('shared:'+a.buffered.end(0)+':'+v.buffered.end(0)+':'+(v.currentTime>0)+':'+(v.currentTime<0.256));",
    );
    assert!(trace.contains("shared:0.256:0.256:true:true"), "{trace}");
    assert!(trace.contains("playResolved"), "{trace}");
    PCM.with(|pcm| {
        assert!(
            pcm.borrow().iter().any(|s| s.abs() > 0.01),
            "real PCM was not queued"
        );
    });
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
    for ms in [500, 700, 900] {
        pump(page, ms);
    }
    let trace = run(
        page,
        920,
        "var stalled=v.currentTime;log('stalled:'+stalled+':'+v.ended);a.appendBuffer(ab.subarray(1657));",
    );
    assert!(trace.contains("stalled:0.256:false"), "{trace}");
    for ms in [930, 950, 1050] {
        pump(page, ms);
    }
    let trace = run(
        page,
        1060,
        "log('resumed:'+(v.currentTime>stalled)+':'+(v.currentTime<=0.576)+':'+v.buffered.end(0));log('unequalEOS:'+error(function(){m.endOfStream();})+':'+m.readyState);",
    );
    assert!(trace.contains("resumed:true:true:0.576"), "{trace}");
    assert!(
        trace.contains("unequalEOS:InvalidStateError:open"),
        "{trace}"
    );
}

fn check_paired_remove_replace_close(page: &mut Page) {
    let trace = run(
        page,
        1070,
        r"
        var oldA=a;
        a.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));
        m.removeSourceBuffer(a);
        log('removedA:'+all.length+':'+active.length+':'+(all[0]===b)+':'+oldA.updating+':'+error(function(){oldA.appendBuffer(ab);})+':'+error(function(){var x=oldA.buffered;}));
        log('videoStill:'+v.buffered.end(0)+':'+(!v.paused));
    ",
    );
    assert!(
        trace.contains("removedA:1:1:true:false:InvalidStateError:InvalidStateError"),
        "{trace}"
    );
    assert!(trace.contains("videoStill:4:true"), "{trace}");
    assert_eq!(trace.matches("allRemove:true").count(), 1);
    assert_eq!(trace.matches("activeRemove:true").count(), 1);
    assert!(
        trace.contains("aabort:true:false|aupdateend:true:false"),
        "{trace}"
    );
    assert_eq!(Capture.queued_frames(), 0);
    let trace = run(
        page,
        1080,
        r"
        a=m.addSourceBuffer(am);watch(a,'newA');a.appendBuffer(ab);v.currentTime=0.2;
        log('newA:'+(a!==oldA)+':'+all.length+':'+(all[1]===a));
    ",
    );
    assert!(trace.contains("newA:true:2:true"), "{trace}");
    for ms in [1090, 1120, 1150] {
        pump(page, ms);
    }
    assert!(Capture.queued_frames() > 0);
    let trace = run(
        page,
        1160,
        r"
        var oldB=b; m.removeSourceBuffer(b);
        log('removedV:'+all.length+':'+active.length+':'+(all[0]===a)+':'+v.buffered.length+':'+error(function(){m.removeSourceBuffer(oldB);}));
    ",
    );
    assert!(
        trace.contains("removedV:1:1:true:0:NotFoundError"),
        "{trace}"
    );
    assert_eq!(Capture.queued_frames(), 0);
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes(), [] as [render_dom::NodeId; 0]);
    let trace = run(
        page,
        1170,
        "b=m.addSourceBuffer(vm);watch(b,'newB');b.appendBuffer(vb);log('newB:'+(b!==oldB)+':'+(all[1]===b));",
    );
    assert!(trace.contains("newB:true:true"), "{trace}");
    for ms in [1180, 1200, 1220, 1240] {
        pump(page, ms);
    }
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
    assert!(Capture.queued_frames() > 0);
    run(
        page,
        1250,
        "a.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));b.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));v.src='';",
    );
    let trace = run(
        page,
        1260,
        "log('closed:'+m.readyState+':'+all.length+':'+active.length+':'+a.updating+':'+b.updating+':'+isNaN(m.duration));",
    );
    assert!(
        trace.contains("closed:closed:0:0:false:false:true"),
        "{trace}"
    );
    assert!(trace.contains("sourceclose:true"), "{trace}");
    assert!(
        trace.contains("newAabort:true:false|newAupdateend:true:false"),
        "{trace}"
    );
    assert!(
        trace.contains("newBabort:true:false|newBupdateend:true:false"),
        "{trace}"
    );
    assert!(
        !trace.contains("newAerror") && !trace.contains("newBerror"),
        "{trace}"
    );
    assert_eq!(Capture.queued_frames(), 0);
}

#[test]
fn actual_page_paired_append_lists_intersection_stall_resume_and_replacement() {
    for audio_first in [false, true] {
        let mut page = page_with_host(audio_first);
        check_paired_append_stall_resume(&mut page);
        check_paired_remove_replace_close(&mut page);
    }
}

#[test]
fn audio_bytes_first_waits_for_real_video_and_brands_foreign_owners() {
    let mut page = page_with_host(true);
    let trace = run(
        &mut page,
        25,
        r"
        a.appendBuffer(ab);v.play().then(function(){log('audioFirstPlay');});
        log('typeChecks:'+MediaSource.isTypeSupported('audio/mp4')+':'+MediaSource.isTypeSupported('audio/mp4; codecs=mp4a.40.5')+':'+(a instanceof SourceBuffer)+':'+(b instanceof SourceBuffer));
        var otherVideo=document.createElement('video'); document.body.appendChild(otherVideo);
        var otherSource=new MediaSource(), otherBuffer;
        otherSource.addEventListener('sourceopen',function(){
            otherBuffer=otherSource.addSourceBuffer(am);
            log('foreign:'+error(function(){m.removeSourceBuffer(otherBuffer);})+':'+otherSource.sourceBuffers.length);
        });
        otherVideo.src=URL.createObjectURL(otherSource);
    ",
    );
    assert!(
        trace.contains("typeChecks:false:false:true:true"),
        "{trace}"
    );
    assert!(trace.contains("foreign:NotFoundError:1"), "{trace}");
    let trace = run(
        &mut page,
        50,
        "log('audioOnly:'+active.length+':'+(active[0]===a)+':'+a.buffered.end(0)+':'+v.buffered.length+':'+v.currentTime);",
    );
    assert!(trace.contains("audioOnly:1:true:0.576:0:0"), "{trace}");
    assert!(!trace.contains("audioFirstPlay"), "{trace}");
    assert_eq!(Capture.queued_frames(), 0);
    page.runtime_mut().collect_garbage();
    run(&mut page, 55, "b.appendBuffer(vb);");
    for ms in [60, 100, 150, 200] {
        pump(&mut page, ms);
    }
    let trace = run(
        &mut page,
        210,
        "log('both:'+active.length+':'+(active[0]===a)+':'+(active[1]===b)+':'+v.buffered.end(0)+':'+(v.currentTime>0));",
    );
    assert!(trace.contains("both:2:true:true:0.576:true"), "{trace}");
    assert!(trace.contains("audioFirstPlay"), "{trace}");
    PCM.with(|pcm| assert!(pcm.borrow().iter().any(|s| s.abs() > 0.01)));
    let (_, resources) = page.publish_render_resources();
    assert_eq!(resources.video_frame_nodes().len(), 1);
}

#[test]
fn actual_page_paired_atomic_end_and_failure_are_not_false_eos() {
    let mut page = page_with_host(false);
    let mut shifted = AUDIO.to_vec();
    for (offset, base) in [(792usize, 0u64), (1721, 4096), (2491, 8192)] {
        assert_eq!(&AUDIO[offset..offset + 4], b"tfdt");
        shifted[offset + 8..offset + 16].copy_from_slice(&(base + 54784).to_be_bytes());
    }
    page.queue_script(format!("var shifted=new Uint8Array({shifted:?});"))
        .unwrap();
    let trace = run(
        &mut page,
        25,
        "b.appendBuffer(vb);a.appendBuffer(shifted);log('pendingEnd:'+error(function(){m.endOfStream();})+':'+m.readyState);",
    );
    assert!(
        trace.contains("pendingEnd:InvalidStateError:open"),
        "{trace}"
    );
    let trace = run(
        &mut page,
        50,
        "log('complete:'+v.buffered.start(0)+':'+v.buffered.end(0));m.endOfStream();log('end:'+m.readyState+':'+m.duration+':'+v.duration);v.currentTime=3.5;v.play().then(function(){log('playingEnd');});",
    );
    assert!(trace.contains("complete:3.424:4"), "{trace}");
    assert!(trace.contains("end:ended:4:4"), "{trace}");
    for ms in [75, 100, 125, 150] {
        pump(&mut page, ms);
    }
    assert!(Capture.queued_frames() > 0);
    for ms in [500, 750, 1000, 1250] {
        pump(&mut page, ms);
    }
    let trace = run(
        &mut page,
        1300,
        "log('terminal:'+v.ended+':'+v.currentTime+':'+v.paused);",
    );
    assert!(trace.contains("terminal:true:4:true"), "{trace}");
    assert_eq!(Capture.queued_frames(), 0);
    assert_eq!(trace.matches("sourceended:true").count(), 1);

    let mut page = page_with_host(true);
    run(
        &mut page,
        25,
        "a.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));b.appendBuffer(vb);",
    );
    let trace = run(
        &mut page,
        50,
        "log('poison:'+m.readyState+':'+a.updating+':'+b.updating+':'+(v.error!==null)+':'+error(function(){b.appendBuffer(vb);}));",
    );
    assert!(
        trace.contains("poison:ended:false:false:true:InvalidStateError"),
        "{trace}"
    );
    assert!(
        trace.contains("aerror:true:false|aupdateend:true:false"),
        "{trace}"
    );
    assert!(
        trace.contains("berror:true:false|bupdateend:true:false"),
        "{trace}"
    );
    assert_eq!(trace.matches("sourceended:true").count(), 1);
    assert!(!trace.contains("bupdate:true"), "{trace}");
}
