//! The official Test262 host agent API (INTERPRETING.md). Agents execute in
//! independent runtime heaps and OS threads, sharing only a `SharedArrayBuffer`
//! data block. No test-specific behavior or substituted assertion is needed.

use super::{drain_microtasks, install_test262_host, test262_limits};
use render_core::dom::Dom;
use render_core::html::parse_document;
use render_core::js::{
    CompiledScript, JsBigInt, JsError, JsRuntime, JsString, JsValue, ObjectId, RuntimeLimits,
    SharedBufferHandle, TimerRequest,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type AgentResult<T> = Result<T, JsError>;

#[derive(Clone)]
enum BroadcastId {
    Integer(i32),
    BigInt(JsBigInt),
}

struct Broadcast {
    block: SharedBufferHandle,
    id: BroadcastId,
    receipt: mpsc::SyncSender<()>,
}

struct Child {
    tx: mpsc::Sender<Broadcast>,
    leaving: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct Shared {
    start: Instant,
    reports: Mutex<VecDeque<JsString>>,
    errors: Mutex<Vec<String>>,
}

impl Shared {
    fn check(&self) -> AgentResult<()> {
        if let Some(error) = self.errors.lock().expect("agent error queue").first() {
            Err(JsError::resource(format!(
                "uncaught concurrent agent error: {error}"
            )))
        } else {
            Ok(())
        }
    }
}

enum Context {
    Parent {
        shared: Arc<Shared>,
        children: Vec<Child>,
    },
    Worker {
        shared: Arc<Shared>,
        inbox: mpsc::Receiver<Broadcast>,
        leaving: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    },
}

impl Context {
    fn shared(&self) -> &Arc<Shared> {
        match self {
            Self::Parent { shared, .. } | Self::Worker { shared, .. } => shared,
        }
    }
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

fn parent_only() -> JsError {
    JsError::type_error("agent operation requires a parent agent")
}
fn worker_only() -> JsError {
    JsError::type_error("agent operation requires a concurrent agent")
}
fn missing_context() -> JsError {
    JsError::resource("no Test262 agent session")
}

/// A per-test-variant context; workers are joined before a successful variant
/// is recorded. Cancellation on error prevents abandoned blocking waiters.
pub(super) struct Scope {
    active: Cell<bool>,
}
impl Scope {
    pub(super) fn enter() -> Self {
        CONTEXT.with_borrow_mut(|context| {
            assert!(context.is_none());
            *context = Some(Context::Parent {
                shared: Arc::new(Shared {
                    start: Instant::now(),
                    reports: Mutex::new(VecDeque::new()),
                    errors: Mutex::new(Vec::new()),
                }),
                children: Vec::new(),
            });
        });
        Self {
            active: Cell::new(true),
        }
    }

    pub(super) fn finish(&self, passed: bool) -> AgentResult<()> {
        if !self.active.replace(false) {
            return Ok(());
        }
        let context = CONTEXT.with_borrow_mut(Option::take);
        let Some(Context::Parent {
            shared,
            mut children,
        }) = context
        else {
            return Ok(());
        };
        let until = Instant::now()
            + if passed {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            };
        while children.iter().any(|child| !child.thread.is_finished()) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let unfinished = children.iter().any(|child| !child.thread.is_finished());
        for child in &children {
            child.stop.store(true, Ordering::Relaxed);
        }
        // The runtime observes cancellation during interpreter execution and
        // blocking waits. An uninterruptible native call still cannot yield a
        // pass: the file-worker supervisor enforces the usual case timeout.
        for child in children.drain(..) {
            child
                .thread
                .join()
                .map_err(|_| JsError::resource("concurrent agent panicked"))?;
        }
        shared.check()?;
        if passed && unfinished {
            return Err(JsError::resource("concurrent agent did not finish"));
        }
        Ok(())
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}

pub(super) fn install_functions(runtime: &mut JsRuntime, agent: ObjectId) {
    // Expose only the operations provided by the Test262 host in this role.
    let worker =
        CONTEXT.with_borrow(|context| matches!(context.as_ref(), Some(Context::Worker { .. })));
    if worker {
        runtime.define_host_function(agent, "receiveBroadcast", receive_broadcast);
        runtime.define_host_function(agent, "report", report);
        runtime.define_host_function(agent, "leaving", leaving);
    } else {
        runtime.define_host_function(agent, "start", start);
        runtime.define_host_function(agent, "broadcast", broadcast);
        runtime.define_host_function(agent, "getReport", get_report);
    }
    runtime.define_host_function(agent, "sleep", sleep);
    runtime.define_host_function(agent, "monotonicNow", monotonic_now);
}

fn start(runtime: &mut JsRuntime, dom: &mut Dom, args: &[JsValue]) -> AgentResult<JsValue> {
    let source = runtime
        .host_to_string(dom, args.first().unwrap_or(&JsValue::Undefined))?
        .to_lossy();
    let shared = CONTEXT.with_borrow(|context| match context.as_ref() {
        Some(Context::Parent { shared, .. }) => Ok(shared.clone()),
        _ => Err(parent_only()),
    })?;
    shared.check()?;
    let (tx, inbox) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel(0);
    let leaving = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let child_leaving = leaving.clone();
    let child_stop = stop.clone();
    let child_shared = shared.clone();
    let thread = thread::Builder::new()
        .name("test262-agent".to_owned())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            CONTEXT.with_borrow_mut(|context| {
                *context = Some(Context::Worker {
                    shared: child_shared.clone(),
                    inbox,
                    leaving: child_leaving.clone(),
                    stop: child_stop.clone(),
                });
            });
            let mut document = parse_document("<!doctype html>");
            let mut runtime = JsRuntime::with_limits(&document.dom, test262_limits());
            runtime.set_agent_can_suspend(true);
            runtime.set_agent_stop(child_stop.clone());
            let setup = install_test262_host(&mut runtime, &mut document.dom)
                .map_err(JsError::resource)
                .and_then(|()| CompiledScript::compile(&source, &RuntimeLimits::default()));
            match setup {
                Err(error) => {
                    child_shared
                        .errors
                        .lock()
                        .expect("agent error queue")
                        .push(error.message().to_owned());
                    let _ = ready_tx.send(Err(error.message().to_owned()));
                }
                Ok(script) => {
                    // Readiness is sent by the executing agent, not by its parent.
                    let _ = ready_tx.send(Ok(()));
                    let outcome = runtime
                        .execute_compiled(&mut document.dom, &script)
                        .and_then(|_| {
                            pump_jobs(&mut runtime, &mut document.dom, |_| {
                                child_leaving.load(Ordering::Relaxed)
                                    || child_stop.load(Ordering::Relaxed)
                            })
                        });
                    if let Err(error) = outcome
                        && !child_stop.load(Ordering::Relaxed)
                    {
                        child_shared
                            .errors
                            .lock()
                            .expect("agent error queue")
                            .push(format!("{:?}: {}", error.kind(), error.message()));
                    }
                }
            }
            CONTEXT.with_borrow_mut(|context| {
                context.take();
            });
        })
        .map_err(|error| JsError::resource(format!("spawn concurrent agent: {error}")))?;
    CONTEXT.with_borrow_mut(|context| match context.as_mut() {
        Some(Context::Parent { children, .. }) => {
            children.push(Child {
                tx,
                leaving,
                stop,
                thread,
            });
            Ok(())
        }
        _ => Err(parent_only()),
    })?;
    ready_rx
        .recv()
        .map_err(|_| JsError::resource("agent ended before startup"))?
        .map_err(JsError::resource)?;
    Ok(JsValue::Undefined)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "ToInt32 uses an integer remainder in [0, 2^32); cast_signed preserves its bits"
)]
fn broadcast(runtime: &mut JsRuntime, dom: &mut Dom, args: &[JsValue]) -> AgentResult<JsValue> {
    let block = runtime.export_shared_array_buffer(args.first().unwrap_or(&JsValue::Undefined))?;
    let id = match args.get(1) {
        Some(JsValue::BigInt(value)) => BroadcastId::BigInt(value.clone()),
        other => {
            let number = runtime.host_to_number(dom, other.unwrap_or(&JsValue::Undefined))?;
            BroadcastId::Integer(if number.is_finite() {
                (number.trunc().rem_euclid(4_294_967_296.) as u32).cast_signed()
            } else {
                0
            })
        }
    };
    let (shared, channels) = CONTEXT.with_borrow(|context| match context.as_ref() {
        Some(Context::Parent { shared, children }) => Ok((
            shared.clone(),
            children
                .iter()
                .filter(|child| !child.leaving.load(Ordering::Relaxed))
                .map(|child| child.tx.clone())
                .collect::<Vec<_>>(),
        )),
        _ => Err(parent_only()),
    })?;
    let mut receipts = Vec::new();
    for channel in channels {
        let (tx, rx) = mpsc::sync_channel(0);
        channel
            .send(Broadcast {
                block: block.clone(),
                id: id.clone(),
                receipt: tx,
            })
            .map_err(|_| JsError::resource("agent ended before broadcast"))?;
        receipts.push(rx);
    }
    for receipt in receipts {
        loop {
            shared.check()?;
            match receipt.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(JsError::resource("agent ended before receiving broadcast"));
                }
            }
        }
    }
    Ok(JsValue::Undefined)
}

fn receive_broadcast(
    runtime: &mut JsRuntime,
    dom: &mut Dom,
    args: &[JsValue],
) -> AgentResult<JsValue> {
    let message = CONTEXT.with_borrow(|context| {
        let Some(Context::Worker { inbox, stop, .. }) = context.as_ref() else {
            return Err(worker_only());
        };
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(JsError::resource("agent stopped"));
            }
            match inbox.recv_timeout(Duration::from_millis(25)) {
                Ok(message) => return Ok(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(JsError::resource("broadcast sender ended"));
                }
            }
        }
    })?;
    let buffer = runtime.import_shared_array_buffer(message.block)?;
    let id = match message.id {
        BroadcastId::Integer(number) => JsValue::Number(f64::from(number)),
        BroadcastId::BigInt(value) => JsValue::BigInt(value),
    };
    message
        .receipt
        .send(())
        .map_err(|_| JsError::resource("broadcast parent ended"))?;
    let value = runtime.call_host_callback(
        dom,
        args.first().unwrap_or(&JsValue::Undefined),
        &[buffer, id],
    )?;
    runtime.observe_host_callback_rejection(&value, agent_rejection)?;
    Ok(JsValue::Undefined)
}

fn agent_rejection(runtime: &mut JsRuntime, _: &mut Dom, args: &[JsValue]) -> AgentResult<JsValue> {
    let reason = args.first().unwrap_or(&JsValue::Undefined);
    Err(JsError::resource(format!(
        "concurrent agent callback rejected: {}",
        runtime
            .error_message(reason)
            .unwrap_or_else(|| reason.to_js_string().to_lossy())
    )))
}

fn report(runtime: &mut JsRuntime, dom: &mut Dom, args: &[JsValue]) -> AgentResult<JsValue> {
    let message = runtime.host_to_string(dom, args.first().unwrap_or(&JsValue::Undefined))?;
    CONTEXT.with_borrow(|context| {
        let Some(Context::Worker { shared, .. }) = context.as_ref() else {
            return Err(worker_only());
        };
        shared
            .reports
            .lock()
            .expect("agent report queue")
            .push_back(message);
        Ok(JsValue::Undefined)
    })
}

fn get_report(_: &mut JsRuntime, _: &mut Dom, _: &[JsValue]) -> AgentResult<JsValue> {
    CONTEXT.with_borrow(|context| {
        let Some(Context::Parent { shared, .. }) = context.as_ref() else {
            return Err(parent_only());
        };
        shared.check()?;
        Ok(shared
            .reports
            .lock()
            .expect("agent report queue")
            .pop_front()
            .map_or(JsValue::Null, JsValue::String))
    })
}

fn sleep(runtime: &mut JsRuntime, dom: &mut Dom, args: &[JsValue]) -> AgentResult<JsValue> {
    let ms = runtime.host_to_number(dom, args.first().unwrap_or(&JsValue::Undefined))?;
    let duration = Duration::try_from_secs_f64(ms.max(0.) / 1000.)
        .map_err(|_| JsError::resource("agent sleep duration exceeds host clock"))?;
    let start = Instant::now();
    while start.elapsed() < duration {
        CONTEXT.with_borrow(|context| {
            let context = context.as_ref().ok_or_else(missing_context)?;
            if let Context::Worker { stop, .. } = context
                && stop.load(Ordering::Relaxed)
            {
                return Err(JsError::resource("agent stopped"));
            }
            context.shared().check()
        })?;
        thread::sleep(
            duration
                .saturating_sub(start.elapsed())
                .min(Duration::from_millis(25)),
        );
    }
    Ok(JsValue::Undefined)
}

fn monotonic_now(_: &mut JsRuntime, _: &mut Dom, _: &[JsValue]) -> AgentResult<JsValue> {
    CONTEXT.with_borrow(|context| {
        let shared = context.as_ref().ok_or_else(missing_context)?.shared();
        Ok(JsValue::Number(
            shared.start.elapsed().as_secs_f64() * 1000.,
        ))
    })
}

fn leaving(_: &mut JsRuntime, _: &mut Dom, _: &[JsValue]) -> AgentResult<JsValue> {
    CONTEXT.with_borrow(|context| {
        let Some(Context::Worker { leaving, .. }) = context.as_ref() else {
            return Err(worker_only());
        };
        leaving.store(true, Ordering::Relaxed);
        Ok(JsValue::Undefined)
    })
}

/// Actual monotonic timer/event queue. No synthetic report or accelerated
/// clock: schedule requests and async notifications produce genuine jobs.
pub(super) fn pump_jobs(
    runtime: &mut JsRuntime,
    dom: &mut Dom,
    mut done: impl FnMut(&JsRuntime) -> bool,
) -> AgentResult<()> {
    let mut timers: BTreeMap<u64, Instant> = BTreeMap::new();
    loop {
        drain_microtasks(runtime, dom)?;
        if done(runtime) {
            return Ok(());
        }
        for request in runtime.take_pending_timer_requests() {
            match request {
                TimerRequest::Schedule { id, delay_ms } => {
                    let duration = Duration::try_from_secs_f64(delay_ms.max(0.) / 1000.)
                        .map_err(|_| JsError::resource("timer delay exceeds host clock"))?;
                    timers.insert(id, Instant::now() + duration);
                }
                TimerRequest::Cancel { id } => {
                    timers.remove(&id);
                }
            }
        }
        CONTEXT.with_borrow(|context| {
            context
                .as_ref()
                .map_or(Ok(()), |context| context.shared().check())
        })?;
        let next = timers
            .iter()
            .min_by_key(|(id, deadline)| (**deadline, **id))
            .map(|(&id, &deadline)| (id, deadline));
        match next {
            Some((id, deadline)) if deadline <= Instant::now() => {
                timers.remove(&id);
                if let Some(period) = runtime.fire_timer(dom, id)? {
                    timers.insert(
                        id,
                        Instant::now() + Duration::from_secs_f64(period.max(0.) / 1000.),
                    );
                }
            }
            Some((_, deadline)) => thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(1)),
            ),
            None if runtime.has_pending_atomics_waiters() => {
                thread::sleep(Duration::from_millis(1));
            }
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercise independently created runtime heaps and one backing data block.
    /// The parent waits for both workers' real RMWs before it notifies either one.
    #[test]
    fn independent_runtimes_share_atomic_bytes_and_notify_sync_and_async_waiters() {
        let scope = Scope::enter();
        let mut doc = parse_document("<!doctype html>");
        let mut runtime = JsRuntime::with_limits(&doc.dom, test262_limits());
        runtime.set_agent_can_suspend(true);
        install_test262_host(&mut runtime, &mut doc.dom).unwrap();
        let source = r"
            var sab = new SharedArrayBuffer(16);
            var a = new Int32Array(sab);
            $262.agent.start(`
                $262.agent.receiveBroadcast(function(sab, id) {
                    var a = new Int32Array(sab);
                    for(var i = 0; i < 3000; i++) Atomics.add(a, 0, 1);
                    Atomics.add(a, 1, 1);
                    var result = Atomics.wait(a, 2, 0, 5000);
                    $262.agent.report(String(id) + ':sync:' + result);
                    $262.agent.leaving();
                });
            `);
            $262.agent.start(`
                $262.agent.receiveBroadcast(async function(sab, id) {
                    var a = new Int32Array(sab);
                    for(var i = 0; i < 3000; i++) Atomics.add(a, 0, 1);
                    Atomics.add(a, 1, 1);
                    var result = await Atomics.waitAsync(a, 2, 0, 5000).value;
                    $262.agent.report(String(id) + ':async:' + result);
                    $262.agent.leaving();
                });
            `);
            $262.agent.broadcast(sab, 42n);
            var until = $262.agent.monotonicNow() + 5000;
            while (Atomics.load(a, 1) !== 2 && $262.agent.monotonicNow() < until) $262.agent.sleep(1);
            if (Atomics.load(a, 0) !== 6000) throw new Error('lost increments or worker did not start');
            var notified = 0;
            while (notified < 2 && $262.agent.monotonicNow() < until) {
                notified += Atomics.notify(a, 2, 2 - notified);
                if (notified < 2) $262.agent.sleep(1);
            }
            if (notified !== 2) throw new Error('notify failed');
            var reports = [];
            while (reports.length < 2 && $262.agent.monotonicNow() < until) {
                var value = $262.agent.getReport();
                if (value !== null) reports.push(value); else $262.agent.sleep(1);
            }
            if (!reports.includes('42:sync:ok') || !reports.includes('42:async:ok')) throw new Error('wrong reports: ' + reports);
            if (Atomics.notify(a, 2) !== 0) throw new Error('stale waiters');
            ";
        let script = CompiledScript::compile(source, &RuntimeLimits::default()).unwrap();
        runtime
            .execute_compiled(&mut doc.dom, &script)
            .expect("both agents must execute their own scripts");
        scope.finish(true).expect("all workers completed");
    }

    #[test]
    fn cancellation_unregisters_an_abandoned_infinite_async_waiter() {
        let scope = Scope::enter();
        let mut doc = parse_document("<!doctype html>");
        let mut runtime = JsRuntime::with_limits(&doc.dom, test262_limits());
        install_test262_host(&mut runtime, &mut doc.dom).unwrap();
        let source = r"
            var sab = new SharedArrayBuffer(4);
            var a = new Int32Array(sab);
            $262.agent.start(`
                $262.agent.receiveBroadcast(async function(sab) {
                    var a = new Int32Array(sab);
                    var pending = Atomics.waitAsync(a, 0, 0);
                    if (!pending.async) throw new Error('wait was not registered');
                    $262.agent.report('registered');
                    await pending.value;
                    throw new Error('abandoned waiter unexpectedly woke');
                });
            `);
            $262.agent.broadcast(sab);
            var report;
            var until = $262.agent.monotonicNow() + 5000;
            while ((report = $262.agent.getReport()) === null &&
                   $262.agent.monotonicNow() < until) $262.agent.sleep(1);
            if (report !== 'registered') throw new Error('waiter did not register');
        ";
        let script = CompiledScript::compile(source, &RuntimeLimits::default()).unwrap();
        runtime.execute_compiled(&mut doc.dom, &script).unwrap();
        // Model a failed/interrupted test (not a passing test with live workers).
        // The child's runtime must drop and unregister its infinite waiter.
        scope.finish(false).unwrap();
        assert_eq!(
            runtime
                .execute(&mut doc.dom, "Atomics.notify(a, 0);")
                .unwrap()
                .value,
            JsValue::Number(0.)
        );
    }

    #[test]
    fn remote_notifications_preserve_promise_job_order_across_locations() {
        let scope = Scope::enter();
        let mut doc = parse_document("<!doctype html>");
        let mut runtime = JsRuntime::with_limits(&doc.dom, test262_limits());
        install_test262_host(&mut runtime, &mut doc.dom).unwrap();
        let source = r"
            var sab = new SharedArrayBuffer(8);
            var a = new Int32Array(sab);
            var order = [];
            Atomics.waitAsync(a, 0, 0).value.then(() => order.push(0));
            Atomics.waitAsync(a, 1, 0).value.then(() => order.push(1));
            $262.agent.start(`
                $262.agent.receiveBroadcast(function(sab) {
                    var a = new Int32Array(sab);
                    var notified = Atomics.notify(a, 1) + Atomics.notify(a, 0);
                    $262.agent.report(notified);
                    $262.agent.leaving();
                });
            `);
            $262.agent.broadcast(sab);
            var report;
            var until = $262.agent.monotonicNow() + 5000;
            while ((report = $262.agent.getReport()) === null &&
                   $262.agent.monotonicNow() < until) $262.agent.sleep(1);
            if (report !== '2') throw new Error('both waiters should be notified');
        ";
        let script = CompiledScript::compile(source, &RuntimeLimits::default()).unwrap();
        runtime.execute_compiled(&mut doc.dom, &script).unwrap();
        drain_microtasks(&mut runtime, &mut doc.dom).unwrap();
        assert_eq!(
            runtime
                .execute(&mut doc.dom, "order.join(',');")
                .unwrap()
                .value
                .to_js_string()
                .to_lossy(),
            "1,0"
        );
        scope.finish(true).unwrap();
    }

    #[test]
    fn rejected_worker_callback_cannot_be_recorded_as_a_pass() {
        let scope = Scope::enter();
        let mut doc = parse_document("<!doctype html>");
        let mut runtime = JsRuntime::with_limits(&doc.dom, test262_limits());
        install_test262_host(&mut runtime, &mut doc.dom).unwrap();
        let script = CompiledScript::compile(
            r"
            $262.agent.start(`
                $262.agent.receiveBroadcast(async function(sab) {
                    throw new Error('worker rejection');
                });
            `);
            $262.agent.broadcast(new SharedArrayBuffer(4));
        ",
            &RuntimeLimits::default(),
        )
        .unwrap();
        runtime.execute_compiled(&mut doc.dom, &script).unwrap();
        let error = scope
            .finish(true)
            .expect_err("worker error must not be ignored");
        assert!(error.message().contains("worker rejection"));
    }
}
