use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::diagnostics::FetchPhase;
use crate::{
    BatchOptions, CancelToken, FetchError, FetchRequest, FetchResult, HttpProxyConfig,
    HttpTransport, Origin,
};

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const QUEUE_FULL_MESSAGE: &str = "network worker queue is full";

/// The exact transport error message a synchronous queue-full rejection
/// carries. Callers match on it to implement deferred resubmission without
/// string-literal coupling on the private constant.
#[must_use]
pub fn queue_full_message() -> &'static str {
    QUEUE_FULL_MESSAGE
}
const PAUSED_ORIGIN_MESSAGE: &str = "per-origin concurrency policy paused this origin";
const MISSING_BATCH_RESULT_MESSAGE: &str = "batch worker ended without a result";
const DEFAULT_QUEUE_CAPACITY: usize = 1024;

type OperationId = u64;
type Observer = Option<Arc<dyn crate::TransferObserver>>;

enum Command {
    Fetch {
        // Boxed to keep the queued command small; the queue holds one command
        // per pending submission.
        request: Box<FetchRequest>,
        observer: Observer,
        cancel: CancelToken,
        response: Sender<FetchResult>,
    },
    Batch {
        requests: Vec<FetchRequest>,
        options: BatchOptions,
        cancel: CancelToken,
        response: Sender<Vec<FetchResult>>,
    },
}

impl Command {
    fn reject(self, error: FetchError) {
        match self {
            Self::Fetch { response, .. } => {
                let _ignored = response.send(Err(error));
            }
            Self::Batch {
                requests, response, ..
            } => {
                let results = requests.iter().map(|_| Err(error.clone())).collect();
                let _ignored = response.send(results);
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        match self {
            Self::Fetch { cancel, .. } | Self::Batch { cancel, .. } => cancel.is_cancelled(),
        }
    }
}

enum Event {
    Command(Box<Command>),
    Completion(Box<Completion>),
}

struct Completion {
    operation_id: OperationId,
    index: Option<usize>,
    origin: Origin,
    result: FetchResult,
}

#[derive(Debug)]
struct TransferJob {
    observer: Observer,
    operation_id: OperationId,
    index: Option<usize>,
    request: FetchRequest,
    cancel: CancelToken,
    origin: Origin,
}

#[derive(Debug)]
struct JobQueue {
    capacity: usize,
    state: Mutex<JobQueueState>,
    available: Condvar,
}

#[derive(Debug)]
struct JobQueueState {
    jobs: VecDeque<Box<TransferJob>>,
    closed: bool,
}

impl JobQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(JobQueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            available: Condvar::new(),
        }
    }

    fn has_capacity(&self) -> bool {
        let state = self.state.lock().expect("network job queue lock");
        !state.closed && state.jobs.len() < self.capacity
    }

    fn push(&self, job: Box<TransferJob>) -> Result<(), Box<TransferJob>> {
        let mut state = self.state.lock().expect("network job queue lock");
        if state.closed || state.jobs.len() >= self.capacity {
            return Err(job);
        }
        state.jobs.push_back(job);
        self.available.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<Box<TransferJob>> {
        let mut state = self.state.lock().expect("network job queue lock");
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            if state.closed {
                return None;
            }
            state = self.available.wait(state).expect("network job queue lock");
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("network job queue lock");
        state.closed = true;
        state.jobs.clear();
        self.available.notify_all();
    }
}

#[derive(Debug)]
struct Runtime {
    jobs: Arc<JobQueue>,
    next_operation_id: AtomicU64,
    queue_capacity: usize,
    operation_capacity: usize,
    operations: AtomicU64,
}

impl Runtime {
    fn new(queue_capacity: usize, operation_capacity: usize) -> Self {
        Self {
            jobs: Arc::new(JobQueue::new(queue_capacity)),
            next_operation_id: AtomicU64::new(1),
            queue_capacity,
            operation_capacity,
            operations: AtomicU64::new(0),
        }
    }

    fn next_operation_id(&self) -> OperationId {
        self.next_operation_id.fetch_add(1, Ordering::Relaxed)
    }

    fn reserve_operation(self: &Arc<Self>) -> Option<OperationPermit> {
        let mut current = self.operations.load(Ordering::Acquire);
        loop {
            if current >= self.operation_capacity as u64 {
                return None;
            }
            match self.operations.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(OperationPermit(Arc::clone(self))),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

struct OperationPermit(Arc<Runtime>);

impl Drop for OperationPermit {
    fn drop(&mut self) {
        self.0.operations.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Bounds the shared execution pool used by [`NetworkWorker`].
///
/// The default reserves one logical CPU for the browser/UI thread where the
/// platform reports more than one CPU, while capping network threads at 16.
/// `operation_capacity` is the concurrency limit: it bounds how many operations
/// hold an in-flight permit at once. `queue_capacity` sizes the command and
/// transfer queues independently and is deliberately much larger, so bursts
/// above the in-flight limit are absorbed and completed as permits free up
/// instead of being rejected at the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkWorkerConfig {
    pub worker_count: usize,
    pub queue_capacity: usize,
    pub operation_capacity: usize,
}

impl Default for NetworkWorkerConfig {
    fn default() -> Self {
        let worker_count = thread::available_parallelism()
            .map_or(1, |parallelism| parallelism.get().saturating_sub(1).max(1))
            .min(16);
        Self {
            worker_count,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            operation_capacity: worker_count.saturating_mul(8).clamp(16, 128),
        }
    }
}

/// A coalesced edge notification for a consumer that drains multiple
/// asynchronous result queues on one event loop. The caller must publish its
/// result before notifying, and clear the edge **before** draining queues;
/// a result arriving during the drain then queues another wake, never loses
/// a notification. The callback must be nonblocking and not run consumer work.
#[derive(Clone, Default)]
pub struct CompletionWake(Option<Arc<CompletionWakeInner>>);

struct CompletionWakeInner {
    pending: AtomicBool,
    callback: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for CompletionWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompletionWake").finish_non_exhaustive()
    }
}

impl CompletionWake {
    /// Construct a wake shared by independent transport and CPU producers.
    #[must_use]
    pub fn new(callback: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(CompletionWakeInner {
            pending: AtomicBool::new(false),
            callback: Box::new(callback),
        })))
    }

    /// Notify after result publication, with at most one outstanding edge.
    /// Default-constructed wakes are inert for callers with no event loop.
    pub fn notify(&self) {
        if let Some(inner) = &self.0
            && !inner.pending.swap(true, Ordering::AcqRel)
        {
            (inner.callback)();
        }
    }

    /// A consumer handling the posted event calls this BEFORE inspecting
    /// queues, not after. Producers racing the drain can post a fresh edge.
    pub fn begin_drain(&self) {
        if let Some(inner) = &self.0 {
            inner.pending.store(false, Ordering::Release);
        }
    }
}

/// Background transport dispatcher backed by a bounded shared worker pool.
/// Submitting work never performs network I/O on the caller's thread.
#[derive(Clone, Debug)]
pub struct NetworkWorker {
    _clients: Arc<()>,
    events: SyncSender<Event>,
    wake: CompletionWake,
    /// The same transport handle the worker threads use. Keeping it here lets
    /// the UI replace the proxy without restarting the pool.
    transport: Arc<HttpTransport>,
}

impl NetworkWorker {
    /// Starts a worker using [`NetworkWorkerConfig::default`].
    ///
    /// # Errors
    ///
    /// Returns the operating-system thread creation error when the dispatcher
    /// or an execution worker cannot be started.
    pub fn start(transport: HttpTransport) -> io::Result<Self> {
        Self::start_with_config(transport, NetworkWorkerConfig::default())
    }

    /// Starts a worker with an explicit bounded pool configuration.
    ///
    /// # Errors
    ///
    /// Returns an invalid-input error for zero limits, or an operating-system
    /// thread creation error when a worker cannot be started.
    pub fn start_with_config(
        transport: HttpTransport,
        config: NetworkWorkerConfig,
    ) -> io::Result<Self> {
        Self::start_with_config_and_wake(transport, config, CompletionWake::default())
    }

    /// Starts a bounded pool whose result deliveries wake an optional
    /// consumer event loop. The callback runs after result publication.
    ///
    /// # Errors
    /// Returns an invalid-input error for zero limits, or an operating-system
    /// thread creation error when a worker cannot be started.
    pub fn start_with_config_and_wake(
        transport: HttpTransport,
        config: NetworkWorkerConfig,
        wake: CompletionWake,
    ) -> io::Result<Self> {
        if config.worker_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network worker count must be non-zero",
            ));
        }
        if config.queue_capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network worker queue capacity must be non-zero",
            ));
        }
        if config.operation_capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network worker operation capacity must be non-zero",
            ));
        }

        let transport = Arc::new(transport);
        let runtime = Arc::new(Runtime::new(
            config.queue_capacity,
            config.operation_capacity,
        ));
        let (events, receiver) = mpsc::sync_channel(config.queue_capacity);
        let dispatcher_runtime = Arc::clone(&runtime);
        let clients = Arc::new(());
        let client_count = Arc::downgrade(&clients);
        let dispatcher_wake = wake.clone();
        thread::Builder::new()
            .name("render-net-dispatch".into())
            .spawn(move || {
                Dispatcher {
                    clients: client_count,
                    receiver,
                    runtime: dispatcher_runtime,
                    wake: dispatcher_wake,
                }
                .run();
            })?;

        for index in 0..config.worker_count {
            let jobs = Arc::clone(&runtime.jobs);
            let events = events.clone();
            let transport = Arc::clone(&transport);
            if let Err(error) = thread::Builder::new()
                .name(format!("render-net-worker-{index}"))
                // Transfer observers may run the HTML or script parser.
                .stack_size(64 * 1024 * 1024)
                .spawn(move || {
                    TransferWorker {
                        transport,
                        jobs,
                        events,
                    }
                    .run();
                })
            {
                runtime.jobs.close();
                return Err(error);
            }
        }

        Ok(Self {
            events,
            transport,
            wake,
            _clients: clients,
        })
    }

    /// Clone the same result edge for independent parser/preparation workers.
    #[must_use]
    pub fn completion_wake(&self) -> CompletionWake {
        self.wake.clone()
    }

    /// Replaces the proxy used by subsequent requests.
    ///
    /// In-flight transfers keep the connection they started with; the worker
    /// pool and its queue are untouched, so applying a setting does not abort a
    /// page load.
    pub fn set_http_proxy(&self, proxy: Option<HttpProxyConfig>) {
        self.transport.set_http_proxy(proxy);
    }

    /// Queues one GET and immediately returns its typed result handle.
    ///
    /// The submission is accepted while the command queue has room, even when
    /// every in-flight permit is taken; it starts once a permit frees up. Only
    /// a genuinely full queue rejects the command promptly.
    #[must_use]
    pub fn submit(&self, request: FetchRequest) -> RequestHandle<FetchResult> {
        self.submit_observed(request, None)
    }

    /// Queue an individual request with an optional per-transfer consumer.
    #[must_use]
    pub fn submit_observed(
        &self,
        request: FetchRequest,
        observer: Option<Arc<dyn crate::TransferObserver>>,
    ) -> RequestHandle<FetchResult> {
        let (response, receiver) = mpsc::channel();
        let cancel = CancelToken::default();
        self.enqueue(Command::Fetch {
            observer,
            request: Box::new(request),
            cancel: cancel.clone(),
            response,
        });
        RequestHandle { receiver, cancel }
    }

    /// Queues one GET whose cancellation token outlives the submission call.
    ///
    /// Deferred-submission callers (browser backpressure) park a request when
    /// the queue is full and resubmit it later; passing the parked token here
    /// keeps a cancellation that arrived while the request was parked
    /// effective on the resubmitted handle.
    #[must_use]
    pub fn submit_with_cancellation(
        &self,
        request: FetchRequest,
        cancel: CancelToken,
    ) -> RequestHandle<FetchResult> {
        let (response, receiver) = mpsc::channel();
        self.enqueue(Command::Fetch {
            observer: None,
            request: Box::new(request),
            cancel: cancel.clone(),
            response,
        });
        RequestHandle { receiver, cancel }
    }

    /// Queues an ordered parallel batch and immediately returns its handle.
    ///
    /// The batch counts as one in-flight operation regardless of its internal
    /// concurrency. Like [`NetworkWorker::submit`], it is accepted while the
    /// command queue has room and only a genuinely full queue rejects it.
    #[must_use]
    pub fn submit_batch(
        &self,
        requests: Vec<FetchRequest>,
        options: BatchOptions,
    ) -> RequestHandle<Vec<FetchResult>> {
        let (response, receiver) = mpsc::channel();
        let cancel = CancelToken::default();
        self.enqueue(Command::Batch {
            requests,
            options,
            cancel: cancel.clone(),
            response,
        });
        RequestHandle { receiver, cancel }
    }

    fn enqueue(&self, command: Command) {
        match self.events.try_send(Event::Command(Box::new(command))) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(Event::Command(command))) => {
                command.reject(FetchError::Transport(QUEUE_FULL_MESSAGE.into()));
            }
            Err(mpsc::TrySendError::Disconnected(Event::Command(command))) => {
                command.reject(FetchError::WorkerStopped);
            }
            Err(
                mpsc::TrySendError::Full(Event::Completion(_))
                | mpsc::TrySendError::Disconnected(Event::Completion(_)),
            ) => {
                unreachable!("only commands are submitted by callers")
            }
        }
    }
}

/// Typed response channel plus cooperative cancellation.
#[derive(Debug)]
pub struct RequestHandle<T> {
    receiver: Receiver<T>,
    cancel: CancelToken,
}

impl<T> RequestHandle<T> {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    #[must_use]
    pub fn cancellation_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Attempts to receive without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`TryRecvError::Empty`] while work is in progress, or
    /// [`TryRecvError::Disconnected`] if the response producer stopped.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Waits up to `timeout` for the typed response.
    ///
    /// # Errors
    ///
    /// Returns [`RecvTimeoutError::Timeout`] if the deadline expires, or
    /// [`RecvTimeoutError::Disconnected`] if the response producer stopped.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    /// Waits for the typed response.
    ///
    /// # Errors
    ///
    /// Returns [`mpsc::RecvError`] only if the response producer stopped
    /// without sending a value.
    pub fn recv(self) -> Result<T, mpsc::RecvError> {
        self.receiver.recv()
    }
}

enum Operation {
    Fetch(FetchOperation),
    Batch(BatchOperation),
}

impl Operation {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Fetch(operation) => operation.cancel.is_cancelled(),
            Self::Batch(operation) => operation.cancel.is_cancelled(),
        }
    }

    fn cancel(self) {
        match self {
            Self::Fetch(operation) => {
                let _ignored = operation.response.send(Err(FetchError::Cancelled));
            }
            Self::Batch(operation) => {
                let results = std::iter::repeat_with(|| Err(FetchError::Cancelled))
                    .take(operation.results.len())
                    .collect();
                let _ignored = operation.response.send(results);
            }
        }
    }

    fn stop(self) {
        match self {
            Self::Fetch(operation) => {
                let _ignored = operation.response.send(Err(FetchError::WorkerStopped));
            }
            Self::Batch(operation) => {
                let results = std::iter::repeat_with(|| Err(FetchError::WorkerStopped))
                    .take(operation.results.len())
                    .collect();
                let _ignored = operation.response.send(results);
            }
        }
    }
}

struct FetchOperation {
    observer: Observer,
    _permit: OperationPermit,
    request: FetchRequest,
    cancel: CancelToken,
    response: Sender<FetchResult>,
    scheduled: bool,
}

struct BatchOperation {
    _permit: OperationPermit,
    pending: VecDeque<(usize, FetchRequest)>,
    results: Vec<Option<FetchResult>>,
    active_by_origin: HashMap<Origin, usize>,
    active: usize,
    options: BatchOptions,
    started: Instant,
    cancel: CancelToken,
    response: Sender<Vec<FetchResult>>,
}

impl BatchOperation {
    fn new(
        permit: OperationPermit,
        requests: Vec<FetchRequest>,
        options: BatchOptions,
        cancel: CancelToken,
        response: Sender<Vec<FetchResult>>,
    ) -> Self {
        let result_len = requests.len();
        Self {
            _permit: permit,
            pending: requests.into_iter().enumerate().collect(),
            results: std::iter::repeat_with(|| None).take(result_len).collect(),
            active_by_origin: HashMap::new(),
            active: 0,
            options,
            started: Instant::now(),
            cancel,
            response,
        }
    }

    /// Whether the whole-batch budget has run out. A zero budget disables the
    /// bound.
    fn expired(&self, now: Instant) -> bool {
        self.options.timeout > Duration::ZERO
            && now.duration_since(self.started) >= self.options.timeout
    }

    /// Fails every request that has not completed and asks the transfers that
    /// are still running to stop.
    ///
    /// The results are reported immediately rather than waiting for the
    /// in-flight transfers to notice the cancellation: a batch of stalling
    /// resources must still produce a terminal outcome for the page, and the
    /// transfer threads unwind on their own.
    fn expire(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.started);
        for result in &mut self.results {
            if result.is_none() {
                *result = Some(Err(
                    FetchError::Timeout.in_phase(FetchPhase::Queued, elapsed)
                ));
            }
        }
        self.pending.clear();
        self.cancel.cancel();
    }

    fn next_job(&mut self, operation_id: OperationId) -> BatchSchedule {
        if self.options.max_concurrency == 0 {
            for result in &mut self.results {
                *result = Some(Err(FetchError::Transport(
                    "batch concurrency must be non-zero".into(),
                )));
            }
            self.pending.clear();
            return BatchSchedule::Finish;
        }
        if self.pending.is_empty() {
            return if self.active == 0 {
                BatchSchedule::Finish
            } else {
                BatchSchedule::Wait
            };
        }
        if self.active >= self.options.max_concurrency {
            return BatchSchedule::Wait;
        }
        let Some(position) = self.pending.iter().position(|(_, request)| {
            let origin = Origin::from_url(&request.url);
            let current = self
                .active_by_origin
                .get(&origin)
                .copied()
                .unwrap_or_default();
            current < self.options.origin_policy.max_concurrency(&origin)
        }) else {
            if self.active == 0 {
                for (index, _) in self.pending.drain(..) {
                    self.results[index] =
                        Some(Err(FetchError::Transport(PAUSED_ORIGIN_MESSAGE.into())));
                }
                return BatchSchedule::Finish;
            }
            return BatchSchedule::Wait;
        };

        let (index, request) = self
            .pending
            .remove(position)
            .expect("eligible batch request remains pending");
        let origin = Origin::from_url(&request.url);
        *self.active_by_origin.entry(origin.clone()).or_default() += 1;
        self.active += 1;
        let can_schedule_more =
            self.active < self.options.max_concurrency && !self.pending.is_empty();
        BatchSchedule::Job(
            Box::new(TransferJob {
                observer: None,
                operation_id,
                index: Some(index),
                request,
                cancel: self.cancel.clone(),
                origin,
            }),
            can_schedule_more,
        )
    }

    fn complete(&mut self, index: usize, origin: &Origin, result: FetchResult) -> bool {
        if let Some(slot) = self.results.get_mut(index)
            && slot.is_none()
        {
            *slot = Some(result);
            self.active = self.active.saturating_sub(1);
            if let Some(count) = self.active_by_origin.get_mut(origin) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.active_by_origin.remove(origin);
                }
            }
        }
        self.pending.is_empty() && self.active == 0
    }

    fn finish(self) {
        let results = self
            .results
            .into_iter()
            .map(|result| {
                result.unwrap_or_else(|| {
                    Err(FetchError::Transport(MISSING_BATCH_RESULT_MESSAGE.into()))
                })
            })
            .collect();
        let _ignored = self.response.send(results);
    }
}

enum BatchSchedule {
    Job(Box<TransferJob>, bool),
    Wait,
    Finish,
}

#[derive(Default)]
struct Scheduler {
    operations: HashMap<OperationId, Operation>,
    ready: VecDeque<OperationId>,
    waiting: VecDeque<Command>,
    completion_ready: bool,
}

impl Scheduler {
    /// Admits a freshly submitted command while an in-flight permit is
    /// available, otherwise parks it until permits free up. The waiting queue
    /// is bounded by the same capacity as the command channel so a stalled
    /// worker can never accumulate an unbounded backlog.
    fn accept(&mut self, runtime: &Arc<Runtime>, command: Command) {
        if self.waiting.len() >= runtime.queue_capacity {
            command.reject(FetchError::Transport(QUEUE_FULL_MESSAGE.into()));
            self.completion_ready = true;
            return;
        }
        if self.waiting.is_empty()
            && let Some(permit) = runtime.reserve_operation()
        {
            self.admit(runtime.next_operation_id(), command, permit);
            return;
        }
        self.waiting.push_back(command);
    }

    /// Admits queued commands in submission order as in-flight permits free up.
    fn promote_waiting(&mut self, runtime: &Arc<Runtime>) {
        loop {
            if self.waiting.is_empty() {
                return;
            }
            let Some(permit) = runtime.reserve_operation() else {
                return;
            };
            let command = self
                .waiting
                .pop_front()
                .expect("waiting queue is non-empty");
            self.admit(runtime.next_operation_id(), command, permit);
        }
    }

    fn admit(&mut self, id: OperationId, command: Command, permit: OperationPermit) {
        match command {
            Command::Fetch {
                request,
                observer,
                cancel,
                response,
            } => {
                if cancel.is_cancelled() {
                    let _ignored = response.send(Err(FetchError::Cancelled));
                    self.completion_ready = true;
                    return;
                }
                self.operations.insert(
                    id,
                    Operation::Fetch(FetchOperation {
                        observer,
                        _permit: permit,
                        request: *request,
                        cancel,
                        response,
                        scheduled: false,
                    }),
                );
                self.ready.push_back(id);
            }
            Command::Batch {
                requests,
                options,
                cancel,
                response,
            } => {
                if cancel.is_cancelled() {
                    let results = requests
                        .iter()
                        .map(|_| Err(FetchError::Cancelled))
                        .collect();
                    let _ignored = response.send(results);
                    self.completion_ready = true;
                    return;
                }
                if requests.is_empty() {
                    let _ignored = response.send(Vec::new());
                    self.completion_ready = true;
                    return;
                }
                self.operations.insert(
                    id,
                    Operation::Batch(BatchOperation::new(
                        permit, requests, options, cancel, response,
                    )),
                );
                self.ready.push_back(id);
            }
        }
    }

    fn cancel_cancelled(&mut self) {
        let cancelled = self
            .operations
            .iter()
            .filter_map(|(id, operation)| operation.is_cancelled().then_some(*id))
            .collect::<Vec<_>>();
        for id in cancelled {
            if let Some(operation) = self.operations.remove(&id) {
                operation.cancel();
                self.completion_ready = true;
            }
        }
        self.ready.retain(|id| self.operations.contains_key(id));
        let mut waiting = VecDeque::new();
        for command in self.waiting.drain(..) {
            if command.is_cancelled() {
                command.reject(FetchError::Cancelled);
                self.completion_ready = true;
            } else {
                waiting.push_back(command);
            }
        }
        self.waiting = waiting;
    }

    /// Fails every batch that outlived [`BatchOptions::timeout`].
    ///
    /// Without this a batch of resources that all stall never reports anything:
    /// its handle stays open and the page waits for a result that cannot
    /// arrive. The dispatcher calls this on every tick, so the budget is
    /// enforced to within one cancellation-poll interval.
    fn expire_batches(&mut self, now: Instant) {
        let expired = self
            .operations
            .iter_mut()
            .filter_map(|(id, operation)| match operation {
                Operation::Batch(batch) if batch.expired(now) => {
                    batch.expire(now);
                    Some(*id)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if expired.is_empty() {
            return;
        }
        for id in &expired {
            if let Some(Operation::Batch(batch)) = self.operations.remove(id) {
                batch.finish();
                self.completion_ready = true;
            }
        }
        self.ready.retain(|id| self.operations.contains_key(id));
    }

    fn schedule(&mut self, jobs: &JobQueue) -> bool {
        loop {
            if !jobs.has_capacity() {
                return true;
            }
            let Some(id) = self.ready.pop_front() else {
                return true;
            };
            let Some(operation) = self.operations.get_mut(&id) else {
                continue;
            };
            match operation {
                Operation::Fetch(fetch) => {
                    if fetch.scheduled {
                        continue;
                    }
                    fetch.scheduled = true;
                    let origin = Origin::from_url(&fetch.request.url);
                    let job = Box::new(TransferJob {
                        observer: fetch.observer.take(),
                        operation_id: id,
                        index: None,
                        request: fetch.request.clone(),
                        cancel: fetch.cancel.clone(),
                        origin,
                    });
                    if jobs.push(job).is_err() {
                        return false;
                    }
                }
                Operation::Batch(batch) => match batch.next_job(id) {
                    BatchSchedule::Job(job, can_schedule_more) => {
                        if jobs.push(job).is_err() {
                            return false;
                        }
                        if can_schedule_more {
                            self.ready.push_back(id);
                        }
                    }
                    BatchSchedule::Wait => {}
                    BatchSchedule::Finish => {
                        let Some(Operation::Batch(batch)) = self.operations.remove(&id) else {
                            continue;
                        };
                        batch.finish();
                        self.completion_ready = true;
                    }
                },
            }
        }
    }

    fn complete(&mut self, completion: Completion) {
        let Some(operation) = self.operations.get_mut(&completion.operation_id) else {
            return;
        };
        match operation {
            Operation::Fetch(_) => {
                let Some(Operation::Fetch(operation)) =
                    self.operations.remove(&completion.operation_id)
                else {
                    return;
                };
                let _ignored = operation.response.send(completion.result);
                self.completion_ready = true;
            }
            Operation::Batch(batch) => {
                let Some(index) = completion.index else {
                    return;
                };
                let complete = batch.complete(index, &completion.origin, completion.result);
                if complete {
                    let Some(Operation::Batch(batch)) =
                        self.operations.remove(&completion.operation_id)
                    else {
                        return;
                    };
                    batch.finish();
                    self.completion_ready = true;
                } else if !batch.pending.is_empty() {
                    self.ready.push_back(completion.operation_id);
                }
            }
        }
    }

    fn notify_ready(&mut self, wake: &CompletionWake) {
        if std::mem::take(&mut self.completion_ready) {
            wake.notify();
        }
    }

    fn stop_all(&mut self) {
        self.completion_ready |= !self.operations.is_empty() || !self.waiting.is_empty();
        for (_, operation) in self.operations.drain() {
            operation.stop();
        }
        for command in self.waiting.drain(..) {
            command.reject(FetchError::WorkerStopped);
        }
        self.ready.clear();
    }
}

struct Dispatcher {
    clients: std::sync::Weak<()>,
    receiver: Receiver<Event>,
    runtime: Arc<Runtime>,
    wake: CompletionWake,
}

impl Dispatcher {
    fn run(self) {
        let Self {
            receiver,
            runtime,
            clients,
            wake,
        } = self;
        let mut scheduler = Scheduler::default();
        loop {
            scheduler.cancel_cancelled();
            scheduler.expire_batches(Instant::now());
            scheduler.promote_waiting(&runtime);
            if !scheduler.schedule(&runtime.jobs) {
                scheduler.stop_all();
                runtime.jobs.close();
                scheduler.notify_ready(&wake);
                return;
            }
            scheduler.notify_ready(&wake);
            match receiver.recv_timeout(CANCELLATION_POLL_INTERVAL) {
                Ok(Event::Command(command)) => scheduler.accept(&runtime, *command),
                Ok(Event::Completion(completion)) => scheduler.complete(*completion),
                // Idle transfer workers hold completion senders. They cannot
                // disconnect until the dispatcher explicitly closes the queue.
                Err(RecvTimeoutError::Timeout)
                    if clients.strong_count() == 0
                        && scheduler.operations.is_empty()
                        && scheduler.waiting.is_empty() =>
                {
                    runtime.jobs.close();
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    scheduler.stop_all();
                    runtime.jobs.close();
                    scheduler.notify_ready(&wake);
                    return;
                }
            }
        }
    }
}

struct TransferWorker {
    transport: Arc<HttpTransport>,
    jobs: Arc<JobQueue>,
    events: SyncSender<Event>,
}

impl TransferWorker {
    fn run(self) {
        let Self {
            transport,
            jobs,
            events,
        } = self;
        while let Some(job) = jobs.pop() {
            let result = if job.cancel.is_cancelled() {
                Err(FetchError::Cancelled)
            } else if let Some(observer) = job.observer {
                transport
                    .observed(observer)
                    .fetch(&job.request, &job.cancel)
            } else {
                transport.fetch(&job.request, &job.cancel)
            };
            let completion = Completion {
                operation_id: job.operation_id,
                index: job.index,
                origin: job.origin.clone(),
                result,
            };
            if events
                .send(Event::Completion(Box::new(completion)))
                .is_err()
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use super::{Command, QUEUE_FULL_MESSAGE, Runtime, Scheduler};
    use crate::{CancelToken, FetchError, FetchRequest, FetchResult, Url};

    fn fetch_command(url: Url, response: mpsc::Sender<FetchResult>) -> Command {
        Command::Fetch {
            observer: None,
            request: Box::new(FetchRequest::get(url)),
            cancel: CancelToken::default(),
            response,
        }
    }

    #[test]
    fn result_edges_coalesce_concurrent_bursts_and_rearm_before_draining() {
        let (event, events) = mpsc::channel();
        let wake = super::CompletionWake::new(move || {
            let _ = event.send(());
        });
        let (result, results) = mpsc::channel();
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let wake = wake.clone();
                let result = result.clone();
                scope.spawn(move || {
                    for index in 0..128 {
                        result.send((worker, index)).unwrap();
                        wake.notify();
                    }
                });
            }
        });
        assert_eq!(events.try_recv(), Ok(()));
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
        wake.begin_drain();
        // A producer publishing during the drain must get another edge.
        result.send((8, 0)).unwrap();
        wake.notify();
        let mut completed: Vec<_> = results.try_iter().collect();
        completed.sort_unstable();
        assert_eq!(completed.len(), 1025);
        assert_eq!(completed.last(), Some(&(8, 0)));
        assert_eq!(events.try_recv(), Ok(()));
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
        wake.begin_drain();
        assert_eq!(results.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn actual_held_http_wakes_only_after_the_result_has_been_published() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Duration;
        let (event, events) = mpsc::channel();
        let wake = super::CompletionWake::new(move || {
            let _ = event.send(());
        });
        let worker = super::NetworkWorker::start_with_config_and_wake(
            crate::HttpTransport::with_http_proxy(crate::FetchConfig::default(), None),
            super::NetworkWorkerConfig {
                worker_count: 1,
                ..Default::default()
            },
            wake.clone(),
        )
        .unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/doc", server.local_addr().unwrap())).unwrap();
        let (started, held) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            drop(reader);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nfirst",
                )
                .unwrap();
            socket.flush().unwrap();
            started.send(()).unwrap();
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            socket.write_all(b"tail").unwrap();
        });
        let handle = worker.submit(FetchRequest::get(url));
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert!(handle.try_recv().is_err());
        release.send(()).unwrap();
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.begin_drain();
        let response = handle
            .try_recv()
            .expect("wake is after result publication")
            .unwrap();
        assert_eq!(response.body, b"firsttail");
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
        peer.join().unwrap();
    }

    #[test]
    fn scheduler_parks_operations_until_permits_free_and_rejects_only_a_full_queue() {
        let runtime = Arc::new(Runtime::new(1, 1));
        let mut scheduler = Scheduler::default();
        let url = Url::parse("http://render.local/resource").expect("test URL");
        let (first_tx, _first_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();
        let (third_tx, third_rx) = mpsc::channel();

        scheduler.accept(&runtime, fetch_command(url.clone(), first_tx));
        scheduler.accept(&runtime, fetch_command(url.clone(), second_tx));
        assert!(
            second_rx.try_recv().is_err(),
            "a command parked behind an exhausted permit must not be rejected"
        );
        scheduler.accept(&runtime, fetch_command(url, third_tx));

        let rejected = third_rx
            .try_recv()
            .expect("overflowing command is rejected synchronously");
        assert_eq!(
            rejected,
            Err(FetchError::Transport(QUEUE_FULL_MESSAGE.into()))
        );
        assert_eq!(runtime.operations.load(Ordering::Acquire), 1);
        let (event, events) = mpsc::channel();
        let wake = super::CompletionWake::new(move || {
            let _ = event.send(());
        });
        scheduler.notify_ready(&wake);
        assert_eq!(events.try_recv(), Ok(()));
        wake.begin_drain();
        scheduler.notify_ready(&wake);
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));

        scheduler.operations.clear();
        scheduler.promote_waiting(&runtime);
        assert_eq!(
            runtime.operations.load(Ordering::Acquire),
            1,
            "parked command is admitted once a permit frees up"
        );
        assert!(
            second_rx.try_recv().is_err(),
            "admitted command is in progress, not rejected"
        );
    }
}
