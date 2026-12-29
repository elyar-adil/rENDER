//! One bounded compilation worker shared by all tabs. Each document owns
//! its own reply channel, so a navigation cannot accept an old script.
use super::{
    BrowserApp, FetchResult, ModulePhase, RuntimeLimits, ScriptBatchPreparation, ScriptFetchPlan,
};
use render_browser::scripts::prepare_script_sources_with_resources;
use render_net::CompletionWake;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};

type Compiled = (ScriptFetchPlan, ScriptBatchPreparation);
type Request = (Box<CompileJob>, Sender<Compiled>);

pub(crate) struct CompileJob {
    pub plan: ScriptFetchPlan,
    pub phase: Option<ModulePhase>,
    pub results: Vec<FetchResult>,
    pub limits: RuntimeLimits,
    pub prepared: render_browser::pipeline::PreparedResources,
}

impl CompileJob {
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
pub(crate) struct ScriptCompiler(Option<SyncSender<Request>>, CompletionWake);

impl ScriptCompiler {
    pub(crate) fn with_wake(wake: CompletionWake) -> Self {
        Self(None, wake)
    }

    fn start(wake: CompletionWake) -> Option<SyncSender<Request>> {
        let (sender, jobs) = mpsc::sync_channel::<Request>(2);
        std::thread::Builder::new()
            .name("script-compiler".to_owned())
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                for (job, reply) in jobs {
                    if reply.send(job.run()).is_ok() {
                        wake.notify();
                    }
                }
            })
            .ok()?;
        Some(sender)
    }

    // Keep tiny responses on the current turn. Saturation and thread creation
    // failure take the synchronous path without losing or cloning the bytes.
    pub(super) fn submit(
        &mut self,
        job: CompileJob,
    ) -> Result<Receiver<Compiled>, Box<CompileJob>> {
        let bytes = job
            .results
            .iter()
            .flatten()
            .map(|response| response.body.len())
            .sum::<usize>();
        let job = Box::new(job);
        if bytes < 64 * 1024 {
            return Err(job);
        }
        if self.0.is_none() {
            self.0 = Self::start(self.1.clone());
        }
        let Some(sender) = &self.0 else {
            return Err(job);
        };
        let (reply, receiver) = mpsc::channel();
        match sender.try_send((job, reply)) {
            Ok(()) => Ok(receiver),
            Err(TrySendError::Full((job, _))) => Err(job),
            Err(TrySendError::Disconnected((job, _))) => {
                self.0 = None;
                Err(job)
            }
        }
    }
}

impl BrowserApp {
    pub(crate) fn poll_compiler(&mut self) {
        let mut ready = Vec::new();
        for (&id, page) in &mut self.pages {
            let Some(receiver) = &page.compiling_scripts else {
                continue;
            };
            if page.page.has_suspended_checkpoint() {
                continue;
            }
            let result = match receiver.try_recv() {
                Ok(batch) => Some(batch),
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => {
                    eprintln!("render-browser script compiler stopped before completing a batch");
                    page.script_runtime_errors += 1;
                    None
                }
            };
            page.compiling_scripts = None;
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
