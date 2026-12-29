import pathlib
root=pathlib.Path(".")
w=root/"crates/render-browser/src/worker.rs"
s=w.read_text()
old="    fn cancel(&self) {\n        self.cancelled.store(true, Ordering::Release);\n    }"
assert s.count(old)==1
s=s.replace(old,"""    pub(crate) fn cancel_trace_id(&self) -> usize {
        Arc::as_ptr(&self.cancelled) as usize
    }

    pub(crate) fn cancel_trace_time() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("validation clock")
            .as_micros()
    }

    fn cancel(&self) {
        if std::env::var_os("RENDER_COLD_CANCEL_TRACE").is_some() {
            let at = Self::cancel_trace_time();
            self.cancelled.store(true, Ordering::Release);
            eprintln!("COLD_SIGNAL token={} time={}", self.cancel_trace_id(), at);
        } else {
            self.cancelled.store(true, Ordering::Release);
        }
    }""")
w.write_text(s)
p=root/"crates/render-browser/src/compositor.rs"
s=p.read_text()
old="            let started = Instant::now();\n            let control = WorkerRasterControl {"
assert s.count(old)==1
s=s.replace(old,"""            let started = Instant::now();
            let trace_cancel = std::env::var_os("RENDER_COLD_CANCEL_TRACE").is_some();
            if trace_cancel {
                eprintln!("COLD_BEGIN token={} time={} tab={} gen={}", cancellation.cancel_trace_id(),
                    RenderCancellation::cancel_trace_time(), job.identity.tab_id, job.identity.generation);
            }
            let control = WorkerRasterControl {""")
old="            cancellation.check()?;\n            #[cfg(test)]\n            tests::scroll_accepted_after_check(job.identity.tab_id);"
assert s.count(old)==1
s=s.replace(old,"""            if trace_cancel {
                eprintln!("COLD_END token={} time={} cancelled={} render_us={}", cancellation.cancel_trace_id(),
                    RenderCancellation::cancel_trace_time(), cancellation.is_cancelled(), started.elapsed().as_micros());
            }
            cancellation.check()?;
            #[cfg(test)]
            tests::scroll_accepted_after_check(job.identity.tab_id);""")
p.write_text(s)
