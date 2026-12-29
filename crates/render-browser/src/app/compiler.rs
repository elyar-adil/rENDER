//! One bounded compilation worker shared by all tabs. Each document owns
//! its own reply channel, so a navigation cannot accept an old script.
use super::{
    BrowserApp, FetchResult, ModulePhase, RuntimeLimits, ScriptBatchPreparation, ScriptFetchPlan,
};
use crate::page_state::PageState;
use render_browser::scripts::prepare_script_sources_with_resources;
use render_net::CompletionWake;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant};

type Compiled = (ScriptFetchPlan, ScriptBatchPreparation);
const UI_COMPILE_BYTES: usize = 64 * 1024;
const COMPILER_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const COMPILER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// A charge owns the existing source bytes, not another copy of them. It is
/// released on completion, cancellation, a failed send, or worker unwind.
struct Charge {
    bytes: usize,
    used: Arc<AtomicUsize>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

struct Request {
    job: Box<CompileJob>,
    reply: Sender<Compiled>,
    cancelled: Arc<AtomicBool>,
    charge: Charge,
}

pub(crate) enum PendingCompilation {
    /// The worker is at its count/byte bound. Retain the original job on its
    /// owning page; never compile a saturated large batch on the UI thread.
    Waiting(Box<CompileJob>),
    Running(CompileReply),
}

pub(crate) struct CompileReply {
    receiver: Receiver<Compiled>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for CompileReply {
    fn drop(&mut self) {
        // A queued, obsolete document must not consume the compiler at all.
        // An already running compilation may finish, but cannot publish.
        self.cancelled.store(true, Ordering::Release);
    }
}

pub(crate) struct CompileJob {
    pub plan: ScriptFetchPlan,
    pub phase: Option<ModulePhase>,
    pub results: Vec<FetchResult>,
    pub limits: RuntimeLimits,
    pub prepared: render_browser::pipeline::PreparedResources,
}

impl CompileJob {
    fn source_bytes(&self) -> usize {
        self.results
            .iter()
            .flatten()
            .fold(self.plan.inline_source_bytes(), |bytes, response| {
                bytes.saturating_add(response.body.len())
            })
    }

    pub(super) fn run(self) -> Compiled {
        let preparation = if let Some(mut phase) = self.phase {
            phase
                .preparation
                .absorb_module_results(&phase.requests, self.results, &self.limits);
            phase.preparation
        } else {
            prepare_script_sources_with_resources(
                self.plan.revision,
                &self.plan,
                self.results,
                &self.limits,
                &self.prepared,
            )
        };
        (self.plan, preparation)
    }
}

#[derive(Default)]
pub(crate) struct ScriptCompiler {
    sender: Option<SyncSender<Request>>,
    wake: CompletionWake,
    used_bytes: Arc<AtomicUsize>,
    needs_slot: Arc<AtomicBool>,
    retry_after: Option<Instant>,
    #[cfg(test)]
    gate: Option<(Sender<()>, Receiver<()>)>,
}

impl ScriptCompiler {
    pub(crate) fn with_wake(wake: CompletionWake) -> Self {
        Self {
            wake,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_gate(
        wake: CompletionWake,
        started: Sender<()>,
        release: Receiver<()>,
    ) -> Self {
        Self {
            wake,
            gate: Some((started, release)),
            ..Self::default()
        }
    }

    fn start(
        wake: CompletionWake,
        needs_slot: Arc<AtomicBool>,
        #[cfg(test)] gate: Option<(Sender<()>, Receiver<()>)>,
    ) -> Option<SyncSender<Request>> {
        let (sender, jobs) = mpsc::sync_channel::<Request>(2);
        std::thread::Builder::new()
            .name("script-compiler".to_owned())
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                #[cfg(test)]
                let mut gate = gate;
                for Request {
                    job,
                    reply,
                    cancelled,
                    charge,
                } in jobs
                {
                    // Taking a request opens one queue slot. A deferring tab
                    // may now submit, independently of this job's duration.
                    if needs_slot.swap(false, Ordering::AcqRel) {
                        wake.notify();
                    }
                    #[cfg(test)]
                    if let Some((started, release)) = gate.take() {
                        let _ = started.send(());
                        let _ = release.recv_timeout(Duration::from_secs(10));
                    }
                    if cancelled.load(Ordering::Acquire) {
                        drop(charge);
                    } else {
                        let trace = std::env::var_os("RENDER_SCRIPT_COMPILE_TRACE").is_some();
                        let began = trace.then(Instant::now);
                        if trace {
                            eprintln!("render-browser compile-start worker bytes={}", charge.bytes);
                        }
                        let result = job.run();
                        if let Some(began) = began {
                            eprintln!(
                                "render-browser compile-end worker elapsed_us={}",
                                began.elapsed().as_micros()
                            );
                        }
                        drop(charge);
                        if !cancelled.load(Ordering::Acquire) {
                            let _ = reply.send(result);
                        }
                    }
                    // Publish the result (if current) and release byte
                    // capacity before posting the coalesced completion edge.
                    wake.notify();
                }
            })
            .ok()?;
        Some(sender)
    }

    // The only synchronous path is a genuinely small bounded source. A full
    // channel, byte budget or failed worker is never a license to parse a
    // page's large inline or external bundle on the window thread.
    pub(super) fn submit(
        &mut self,
        job: CompileJob,
    ) -> Result<PendingCompilation, Box<CompileJob>> {
        let job = Box::new(job);
        if job.source_bytes() < UI_COMPILE_BYTES {
            return Err(job);
        }
        Ok(self.admit(job))
    }

    /// Inline-only batches need no network stage, but still obey exactly
    /// the same bounded compiler admission as fetched sources.
    pub(super) fn prepare_inline(
        &mut self,
        page: &mut PageState,
        plan: ScriptFetchPlan,
        limits: RuntimeLimits,
    ) -> Option<Compiled> {
        let job = CompileJob {
            plan,
            phase: None,
            results: Vec::new(),
            limits,
            prepared: page.early.prepared.clone(),
        };
        match self.submit(job) {
            Ok(pending) => {
                page.compiling_scripts = Some(pending);
                None
            }
            Err(small) => Some(small.run()),
        }
    }

    fn admit(&mut self, job: Box<CompileJob>) -> PendingCompilation {
        let bytes = job.source_bytes();
        let used = self.used_bytes.load(Ordering::Acquire);
        // A single larger legal batch can run alone; do not permanently
        // deadlock it on the aggregate cap. Other tabs still wait.
        if used != 0 && bytes > COMPILER_SOURCE_BYTES.saturating_sub(used) {
            return PendingCompilation::Waiting(job);
        }
        if self.sender.is_none() {
            if self.retry_after.is_some_and(|t| Instant::now() < t) {
                return PendingCompilation::Waiting(job);
            }
            self.sender = Self::start(
                self.wake.clone(),
                Arc::clone(&self.needs_slot),
                #[cfg(test)]
                self.gate.take(),
            );
            if self.sender.is_none() {
                self.retry_after = Some(Instant::now() + COMPILER_RETRY_DELAY);
                return PendingCompilation::Waiting(job);
            }
            self.retry_after = None;
        }
        let Some(sender) = &self.sender else {
            return PendingCompilation::Waiting(job);
        };
        self.used_bytes.fetch_add(bytes, Ordering::AcqRel);
        let charge = Charge {
            bytes,
            used: Arc::clone(&self.used_bytes),
        };
        let (reply, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        match sender.try_send(Request {
            job,
            reply,
            cancelled: Arc::clone(&cancelled),
            charge,
        }) {
            Ok(()) => PendingCompilation::Running(CompileReply {
                receiver,
                cancelled,
            }),
            Err(TrySendError::Full(request)) => {
                self.needs_slot.store(true, Ordering::Release);
                PendingCompilation::Waiting(request.job)
            }
            Err(TrySendError::Disconnected(request)) => {
                self.sender = None;
                self.retry_after = Some(Instant::now() + COMPILER_RETRY_DELAY);
                PendingCompilation::Waiting(request.job)
            }
        }
    }
}

impl BrowserApp {
    pub(crate) fn poll_compiler(&mut self) {
        let mut ready = Vec::new();
        for (&id, page) in &mut self.pages {
            if page.page.has_suspended_checkpoint() {
                continue;
            }
            let Some(pending) = page.compiling_scripts.take() else {
                continue;
            };
            let result = match pending {
                PendingCompilation::Waiting(job) => {
                    page.compiling_scripts = Some(self.compiler.admit(job));
                    continue;
                }
                PendingCompilation::Running(reply) => match reply.receiver.try_recv() {
                    Ok(batch) => Some(batch),
                    Err(TryRecvError::Empty) => {
                        page.compiling_scripts = Some(PendingCompilation::Running(reply));
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => {
                        eprintln!(
                            "render-browser script compiler stopped before completing a batch"
                        );
                        page.script_runtime_errors += 1;
                        None
                    }
                },
            };
            ready.push((id, result));
        }
        for (id, result) in ready {
            if let Some((plan, preparation)) = result {
                self.accept_compiled_scripts(id, plan, preparation);
            } else {
                self.start_classic_scripts(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_browser::scripts::plan_classic_scripts;
    use render_core::document::Document;
    use render_core::script::ScriptDiscoveryLimits;
    use render_net::Url;

    fn inline_job() -> CompileJob {
        let doc = Document::parse(&format!(
            "<script>/*{}*/ window.ready=true;</script>",
            "x".repeat(UI_COMPILE_BYTES)
        ));
        let plan = plan_classic_scripts(
            &doc,
            &Url::parse("https://example.test/").unwrap(),
            ScriptDiscoveryLimits::default(),
        );
        CompileJob {
            plan,
            phase: None,
            results: Vec::new(),
            limits: RuntimeLimits::default(),
            prepared: render_browser::pipeline::PreparedResources::default(),
        }
    }

    fn running(pending: PendingCompilation) -> CompileReply {
        match pending {
            PendingCompilation::Running(reply) => reply,
            PendingCompilation::Waiting(_) => panic!("available compiler slot was not used"),
        }
    }

    #[test]
    fn saturated_large_inline_jobs_wait_without_synchronous_fallback() {
        let (entered, did_enter) = mpsc::channel();
        let (release, do_release) = mpsc::channel();
        let mut compiler =
            ScriptCompiler::with_test_gate(CompletionWake::default(), entered, do_release);
        let first = running(compiler.submit(inline_job()).ok().unwrap());
        did_enter.recv_timeout(Duration::from_secs(10)).unwrap();
        let cancelled = running(compiler.submit(inline_job()).ok().unwrap());
        let third = running(compiler.submit(inline_job()).ok().unwrap());
        let fourth = match compiler.submit(inline_job()).ok().unwrap() {
            PendingCompilation::Waiting(job) => job,
            PendingCompilation::Running(_) => panic!("full worker queue must defer"),
        };
        assert!(compiler.used_bytes.load(Ordering::Acquire) < COMPILER_SOURCE_BYTES);
        drop(cancelled);
        release.send(()).unwrap();
        let (_, first_batch) = first
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(first_batch.scripts.len(), 1);
        let (_, third_batch) = third
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(third_batch.scripts.len(), 1);
        let fourth = running(compiler.admit(fourth));
        let (_, fourth_batch) = fourth
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(fourth_batch.scripts.len(), 1);
        assert_eq!(compiler.used_bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn large_inline_source_admission_respects_aggregate_byte_charge() {
        let mut compiler = ScriptCompiler::default();
        // Model an existing in-flight allocation; this does not allocate
        // another 32 MiB merely to test the accounting boundary.
        compiler
            .used_bytes
            .store(COMPILER_SOURCE_BYTES - 1, Ordering::Release);
        let pending = compiler.submit(inline_job()).ok().unwrap();
        assert!(matches!(pending, PendingCompilation::Waiting(_)));
        assert!(compiler.sender.is_none());
        assert_eq!(
            compiler.used_bytes.load(Ordering::Acquire),
            COMPILER_SOURCE_BYTES - 1
        );
        compiler.used_bytes.store(0, Ordering::Release);
    }
}
