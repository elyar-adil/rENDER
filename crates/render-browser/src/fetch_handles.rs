//! Native browser shell for the self-owned Rust rendering pipeline.
#![allow(clippy::cast_precision_loss)]
use render_browser::cache::CacheEpoch;
use render_net::CancelToken;
use render_net::FetchError;
use render_net::FetchRequest;
use render_net::FetchResponse;
use render_net::FetchResult;
use render_net::RequestHandle;
use render_net::queue_full_message;
use std::sync::mpsc::TryRecvError;

/// A request handle that can resolve immediately from the private browser
/// cache, asynchronously from the bounded transport worker, or be held back
/// as deferred work while the worker's command queue is momentarily full.
#[derive(Debug)]
pub(super) enum CachedRequestState {
    Ready(Box<Option<FetchResult>>),
    Received(Box<Option<FetchResult>>),
    Pending(RequestHandle<FetchResult>),
    /// The network worker rejected the submission because its command queue
    /// was full. The request is parked here and resubmitted from the event
    /// loop's polling pass (`retry_deferred`) — real backpressure that never
    /// blocks the UI thread.
    Deferred(Box<DeferredSubmission>),
}

/// A request parked because the network worker's queue was full.
#[derive(Debug)]
pub(super) struct DeferredSubmission {
    pub(super) request: FetchRequest,
    pub(super) cancel: CancelToken,
}

/// Request metadata travels with its response so a late completion can only
/// update the cache generation that originally submitted it.
#[derive(Debug)]
pub(super) struct CachedRequestHandle {
    pub(super) request: FetchRequest,
    pub(super) epoch: CacheEpoch,
    pub(super) state: CachedRequestState,
}

impl CachedRequestHandle {
    pub(super) fn ready(request: FetchRequest, epoch: CacheEpoch, response: FetchResponse) -> Self {
        Self {
            request,
            epoch,
            state: CachedRequestState::Ready(Box::new(Some(Ok(response)))),
        }
    }

    pub(super) fn pending(
        request: FetchRequest,
        epoch: CacheEpoch,
        handle: RequestHandle<FetchResult>,
    ) -> Self {
        Self {
            request,
            epoch,
            state: CachedRequestState::Pending(handle),
        }
    }

    /// Parks the request as deferred work for a later resubmission.
    pub(super) fn deferred(request: FetchRequest, epoch: CacheEpoch) -> Self {
        let parked_request = request.clone();
        Self {
            request,
            epoch,
            state: CachedRequestState::Deferred(Box::new(DeferredSubmission {
                request: parked_request,
                cancel: CancelToken::default(),
            })),
        }
    }

    pub(super) fn cancel(&self) {
        match &self.state {
            CachedRequestState::Pending(handle) => handle.cancel(),
            CachedRequestState::Deferred(deferred) => deferred.cancel.cancel(),
            CachedRequestState::Ready(_) | CachedRequestState::Received(_) => {}
        }
    }

    pub(super) fn try_recv(&mut self) -> Result<CachedFetchResult, TryRecvError> {
        let result = match &mut self.state {
            CachedRequestState::Ready(value) | CachedRequestState::Received(value) => {
                value.take().ok_or(TryRecvError::Disconnected)?
            }
            // Deferred work stays pending from the receiver's point of view;
            // it only becomes receivable after `retry_deferred` resubmits it.
            CachedRequestState::Deferred(_) => return Err(TryRecvError::Empty),
            CachedRequestState::Pending(handle) => match handle.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return Err(TryRecvError::Empty),
                Err(TryRecvError::Disconnected) => Err(FetchError::WorkerStopped),
            },
        };
        Ok(CachedFetchResult {
            request: self.request.clone(),
            epoch: self.epoch,
            from_cache: matches!(self.state, CachedRequestState::Ready(_)),
            result,
        })
    }

    /// Resubmits a deferred request through `submit`, which maps a request and
    /// its cancellation token onto a live transfer handle.
    ///
    /// Returns whether the request left the deferred state. A resubmission can
    /// bounce straight back to deferred when the queue filled again between
    /// polling passes; that keeps the backpressure honest instead of dropping
    /// the request or failing it with a bogus transport error.
    pub(super) fn retry_deferred(
        &mut self,
        submit: &mut dyn FnMut(FetchRequest, CancelToken) -> RequestHandle<FetchResult>,
    ) -> bool {
        let CachedRequestState::Deferred(deferred) = &mut self.state else {
            return false;
        };
        if deferred.cancel.is_cancelled() {
            self.state = CachedRequestState::Ready(Box::new(Some(Err(FetchError::Cancelled))));
            return true;
        }
        let handle = submit(deferred.request.clone(), deferred.cancel.clone());
        // A saturated queue rejects synchronously; park the request again so
        // the next polling pass retries it.
        self.state = match handle.try_recv() {
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                CachedRequestState::Pending(handle)
            }
            Ok(Err(FetchError::Transport(message))) if message == queue_full_message() => {
                CachedRequestState::Deferred(Box::new(DeferredSubmission {
                    request: deferred.request.clone(),
                    cancel: deferred.cancel.clone(),
                }))
            }
            Ok(result) => CachedRequestState::Received(Box::new(Some(result))),
        };
        true
    }
}

#[derive(Debug)]
pub(super) struct CachedBatchHandle {
    pub(super) handles: Vec<Option<CachedRequestHandle>>,
    pub(super) results: Vec<Option<CachedFetchResult>>,
}

impl CachedBatchHandle {
    pub(super) fn new(handles: Vec<CachedRequestHandle>) -> Self {
        let len = handles.len();
        Self {
            handles: handles.into_iter().map(Some).collect(),
            results: std::iter::repeat_with(|| None).take(len).collect(),
        }
    }

    pub(super) fn cancel(&self) {
        for handle in self.handles.iter().flatten() {
            handle.cancel();
        }
    }

    /// Resubmits every deferred request in the batch. Returns how many left
    /// the deferred state.
    pub(super) fn retry_deferred(
        &mut self,
        submit: &mut dyn FnMut(FetchRequest, CancelToken) -> RequestHandle<FetchResult>,
    ) -> usize {
        let mut resubmitted = 0;
        for handle in self.handles.iter_mut().flatten() {
            if handle.retry_deferred(submit) {
                resubmitted += 1;
            }
        }
        resubmitted
    }

    /// Drains every member that has settled, leaving slow members pending.
    ///
    /// Returns each result with its position in the original batch so a caller
    /// with an ordered plan can apply the finished prefix (or any subset) while
    /// the rest is still in flight. The normal [`Self::try_recv`] waits for the
    /// whole batch and is still used where order or completeness is semantic,
    /// such as stylesheets and scripts.
    #[cfg(test)]
    pub(super) fn drain_ready(&mut self) -> Vec<(usize, CachedFetchResult)> {
        self.drain_ready_limit(usize::MAX)
    }

    /// Limit the number of owned responses moved out of the transfer layer
    /// while the canonical decoder has bounded capacity.
    #[cfg(test)]
    pub(super) fn drain_ready_limit(&mut self, limit: usize) -> Vec<(usize, CachedFetchResult)> {
        self.drain_ready_until(limit, |_| true)
    }

    /// The last drained response may end the group; no later response is
    /// taken from its handle. This permits small-image coalescing without
    /// accumulating several potentially huge decoded image allocations.
    pub(super) fn drain_ready_until(
        &mut self,
        limit: usize,
        mut keep_going: impl FnMut(&CachedFetchResult) -> bool,
    ) -> Vec<(usize, CachedFetchResult)> {
        let mut ready = Vec::new();
        for index in 0..self.handles.len() {
            if ready.len() == limit {
                break;
            }
            let Some(handle) = self.handles[index].as_mut() else {
                continue;
            };
            match handle.try_recv() {
                Ok(result) => {
                    let more = keep_going(&result);
                    ready.push((index, result));
                    self.handles[index] = None;
                    if !more {
                        break;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => unreachable!("cache handle maps disconnects"),
            }
        }
        ready
    }

    /// Whether every member has been drained or settled.
    #[must_use]
    pub(super) fn is_complete(&self) -> bool {
        self.handles.iter().all(Option::is_none)
    }

    pub(super) fn try_recv(&mut self) -> Result<Vec<CachedFetchResult>, TryRecvError> {
        let mut pending = false;
        for index in 0..self.handles.len() {
            let Some(handle) = self.handles[index].as_mut() else {
                continue;
            };
            match handle.try_recv() {
                Ok(result) => {
                    self.results[index] = Some(result);
                    self.handles[index] = None;
                }
                Err(TryRecvError::Empty) => pending = true,
                Err(TryRecvError::Disconnected) => unreachable!("cache handle maps disconnects"),
            }
        }
        if pending {
            return Err(TryRecvError::Empty);
        }
        Ok(self
            .results
            .iter_mut()
            .map(|result| result.take().expect("completed batch result"))
            .collect())
    }
}

#[derive(Debug)]
pub(super) struct CachedFetchResult {
    pub(super) request: FetchRequest,
    pub(super) epoch: CacheEpoch,
    pub(super) from_cache: bool,
    pub(super) result: FetchResult,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use render_net::FetchConfig;
    use render_net::HttpTransport;
    use render_net::NetworkWorker;
    use render_net::Url;

    use super::CachedBatchHandle;
    use super::CachedRequestHandle;
    use super::CachedRequestState;
    use render_browser::cache::CacheEpoch;

    fn test_url(path: &str) -> Url {
        Url::parse(&format!("https://deferred.test{path}")).expect("test URL")
    }

    #[test]
    fn deferred_handle_resubmits_and_completes_through_a_data_url() {
        let worker = NetworkWorker::start(HttpTransport::new(FetchConfig::default()))
            .expect("network worker starts");
        let request = render_net::FetchRequest::get(
            Url::parse("data:text/plain,deferred-body").expect("data URL"),
        );
        let mut handle = CachedRequestHandle::deferred(request, CacheEpoch::default());
        assert!(
            handle.try_recv().is_err(),
            "a deferred handle must stay pending until it is resubmitted"
        );

        let resubmitted = handle.retry_deferred(&mut |request, cancel| {
            worker.submit_with_cancellation(request, cancel)
        });
        assert!(resubmitted, "resubmission leaves the deferred state");
        assert!(
            matches!(handle.state, CachedRequestState::Pending(_)),
            "an accepted resubmission is pending"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let result = loop {
            if let Ok(result) = handle.try_recv() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "deferred request never completed"
            );
            std::thread::yield_now();
        };
        assert!(
            result.result.is_ok(),
            "deferred request completed: {result:?}"
        );
    }

    #[test]
    fn drain_ready_applies_finished_members_without_waiting_for_stragglers() {
        let epoch = CacheEpoch::default();
        let first_request = render_net::FetchRequest::get(test_url("/first.png"));
        let second_request = render_net::FetchRequest::get(test_url("/second.png"));
        let first_url = test_url("/first.png");
        let first = CachedRequestHandle::ready(
            first_request,
            epoch,
            render_net::FetchResponse {
                requested_url: first_url.clone(),
                final_url: first_url.clone(),
                redirect_chain: vec![first_url],
                redirects: Vec::new(),
                status: render_net::HttpStatus::from_u16(200),
                headers: Vec::new(),
                content_type: None,
                body: b"first".to_vec(),
            },
        );
        let second = CachedRequestHandle::deferred(second_request, epoch);
        let mut batch = CachedBatchHandle::new(vec![first, second]);

        let ready = batch.drain_ready();
        assert_eq!(ready.len(), 1, "only the settled member is ready");
        assert_eq!(ready[0].0, 0, "the result keeps its plan position");
        assert!(!batch.is_complete(), "the deferred member is still pending");
        assert!(
            batch.drain_ready().is_empty(),
            "a drained member is not returned twice"
        );
    }

    #[test]
    fn bounded_drain_stops_at_first_unproved_response_and_preserves_indices() {
        let epoch = CacheEpoch::default();
        let handles = (0..20)
            .map(|index| {
                let url = test_url(&format!("/{index}"));
                CachedRequestHandle::ready(
                    render_net::FetchRequest::get(url.clone()),
                    epoch,
                    render_net::FetchResponse {
                        requested_url: url.clone(),
                        final_url: url.clone(),
                        redirect_chain: vec![url],
                        redirects: Vec::new(),
                        status: render_net::HttpStatus::from_u16(200),
                        headers: Vec::new(),
                        content_type: None,
                        body: vec![u8::try_from(index).unwrap()],
                    },
                )
            })
            .collect();
        let mut batch = CachedBatchHandle::new(handles);
        let ready = batch.drain_ready_until(16, |response| {
            response.result.as_ref().unwrap().body[0] != 2
        });
        assert_eq!(
            ready.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(!batch.is_complete());
        let ready = batch.drain_ready_limit(16);
        assert_eq!(ready.len(), 16);
        assert_eq!(ready.first().unwrap().0, 3);
        assert_eq!(ready.last().unwrap().0, 18);
        assert!(!batch.is_complete());
        assert_eq!(batch.drain_ready_limit(16)[0].0, 19);
        assert!(batch.is_complete());
    }

    #[test]
    fn cancelling_a_deferred_handle_completes_it_as_cancelled_on_retry() {
        let worker = NetworkWorker::start(HttpTransport::new(FetchConfig::default()))
            .expect("network worker starts");
        let mut handle = CachedRequestHandle::deferred(
            render_net::FetchRequest::get(test_url("/cancelled")),
            CacheEpoch::default(),
        );
        handle.cancel();

        let resubmitted = handle.retry_deferred(&mut |request, cancel| {
            worker.submit_with_cancellation(request, cancel)
        });
        assert!(resubmitted);
        let result = handle.try_recv().expect("cancelled handle resolves");
        assert!(
            matches!(result.result, Err(render_net::FetchError::Cancelled)),
            "cancellation must surface as a Cancelled result, not silent drop"
        );
    }
}
