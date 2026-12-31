//! Non-blocking, bounded browser favicon transport/decode lane.
//! A page owns every pending request/reply; navigation drops/cancels that
//! ownership before a new document may acquire its own favicon.
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};

use render_browser::favicon::{
    FAVICON_ACCEPT, Favicon, MAX_FAVICON_BYTES, decode_favicon, discover_favicons,
    valid_favicon_response,
};
use render_browser::model::TabId;
use render_net::{CompletionWake, FetchRequest, FetchResponse, Url};

use crate::app::BrowserApp;
use crate::fetch_handles::CachedRequestHandle;

#[derive(Default)]
pub(crate) struct FaviconState {
    enabled: bool,
    revision: Option<u64>,
    candidates: Vec<Url>,
    next: usize,
    pending: Option<FaviconWork>,
}

enum FaviconWork {
    Fetch(CachedRequestHandle),
    DecodePending(FetchResponse),
    Decoding(Receiver<Option<Arc<Favicon>>>),
}

impl FaviconState {
    pub(crate) fn reset(&mut self, enabled: bool) {
        self.cancel();
        *self = Self {
            enabled,
            ..Self::default()
        };
    }

    pub(crate) fn cancel(&mut self) {
        if let Some(FaviconWork::Fetch(handle)) = self.pending.take() {
            handle.cancel();
        }
        // Dropping the decode reply prevents any late worker output from
        // reaching a new document. Only the bounded current job can remain.
        self.next = self.candidates.len();
    }

    pub(crate) fn pending(&self) -> bool {
        self.enabled && (self.pending.is_some() || self.next < self.candidates.len())
    }
}

struct DecodeJob {
    response: FetchResponse,
    reply: mpsc::Sender<Option<Arc<Favicon>>>,
}

enum DecodeAdmission {
    Accepted(Receiver<Option<Arc<Favicon>>>),
    Busy(Box<FetchResponse>),
    Failed,
}

pub(crate) struct FaviconDecoder {
    sender: Option<SyncSender<DecodeJob>>,
    wake: CompletionWake,
}

impl FaviconDecoder {
    pub(crate) fn new(wake: CompletionWake) -> Self {
        Self { sender: None, wake }
    }

    fn submit(&mut self, response: FetchResponse) -> DecodeAdmission {
        if self.sender.is_none() {
            let (sender, receiver) = mpsc::sync_channel::<DecodeJob>(2);
            let wake = self.wake.clone();
            if std::thread::Builder::new()
                .name("favicon-decoder".into())
                .spawn(move || {
                    for job in receiver {
                        let result = decode_favicon(&job.response).map(Arc::new);
                        let _ = job.reply.send(result);
                        wake.notify();
                    }
                })
                .is_err()
            {
                return DecodeAdmission::Failed;
            }
            self.sender = Some(sender);
        }
        let Some(sender) = self.sender.as_ref() else {
            return DecodeAdmission::Failed;
        };
        let (reply, receiver) = mpsc::channel();
        match sender.try_send(DecodeJob { response, reply }) {
            Ok(()) => DecodeAdmission::Accepted(receiver),
            Err(TrySendError::Full(job)) => DecodeAdmission::Busy(Box::new(job.response)),
            Err(TrySendError::Disconnected(_)) => {
                self.sender = None;
                DecodeAdmission::Failed
            }
        }
    }
}

impl BrowserApp {
    /// Refresh only when the DOM revision changes, and do not repeat a fetch
    /// when an unrelated DOM mutation leaves the icon candidates identical.
    pub(super) fn refresh_favicon(&mut self, id: TabId) {
        {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if !page.favicon.enabled
                || page.navigation.pending.is_some()
                || page.page.has_suspended_checkpoint()
            {
                return;
            }
            let dom = page.page.document().dom();
            let revision = dom.revision().as_u64();
            if page.favicon.revision == Some(revision) {
                return;
            }
            page.favicon.revision = Some(revision);
            let document = page.navigation.committed().target.history_url();
            let candidates = discover_favicons(dom, &document, true);
            if page.favicon.candidates == candidates {
                return;
            }
            page.favicon.cancel();
            page.favicon.candidates = candidates;
            page.favicon.next = 0;
        }
        let icon_changed = self.tabs.set_favicon(id, None);
        self.start_next_favicon(id);
        if icon_changed {
            self.repaint_chrome();
        }
    }

    fn start_next_favicon(&mut self, id: TabId) {
        // Most tabs have no pending icon; reject them before counting the
        // active requests to keep idle polling linear in the number of tabs.
        if !self.pages.get(&id).is_some_and(|page| {
            let state = &page.favicon;
            state.enabled
                && state.pending.is_none()
                && state.next < state.candidates.len()
                && page.navigation.pending.is_none()
        }) {
            return;
        }
        // Bound simultaneous favicon transfers across tabs independently of
        // the transport and HTTP cache's own bounded queues.
        let active = self
            .pages
            .values()
            .filter(|page| page.favicon.pending.is_some())
            .count();
        if active >= 8 {
            return;
        }
        let requested = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let state = &mut page.favicon;
            if !state.enabled || state.pending.is_some() || page.navigation.pending.is_some() {
                return;
            }
            let Some(url) = state.candidates.get(state.next).cloned() else {
                return;
            };
            // A speculative origin favicon is lower priority than content.
            // In particular, do not compete with final-base retargeted image
            // requests discovered only after the first canonical frame.
            let is_origin_fallback = page
                .navigation
                .committed()
                .target
                .history_url()
                .join("/favicon.ico")
                .is_ok_and(|fallback| fallback == url);
            if is_origin_fallback
                && (page.committed_render.is_none()
                    || !page.styles_resolved
                    || page.pending_images.is_some())
            {
                return;
            }
            state.next += 1;
            url
        };
        let request = self
            .cookies
            .decorate_request(FetchRequest::get(requested).with_accept(FAVICON_ACCEPT));
        let handle = self.submit_cached_fetch(request);
        if let Some(page) = self.pages.get_mut(&id) {
            page.favicon.pending = Some(FaviconWork::Fetch(handle));
        } else {
            handle.cancel();
        }
    }

    /// Polled after normal document/resource completions, so a favicon never
    /// blocks the first content frame, document load, or a foreground input.
    pub(super) fn poll_favicons(&mut self) {
        let mut ids: Vec<_> = self.pages.keys().copied().collect();
        ids.sort_unstable_by_key(|id| id.as_u64());
        let network = self.network.clone();
        let mut resubmit = move |request, cancel| network.submit_with_cancellation(request, cancel);
        for id in ids {
            let work = {
                let Some(page) = self.pages.get_mut(&id) else {
                    continue;
                };
                if page.navigation.pending.is_some() {
                    continue;
                }
                page.favicon.pending.take()
            };
            let Some(work) = work else {
                self.start_next_favicon(id);
                continue;
            };
            let serial = self.pages[&id].document_serial;
            let mut finished_icon = None;
            let next = match work {
                FaviconWork::Fetch(mut handle) => {
                    handle.retry_deferred(&mut resubmit);
                    match handle.try_recv() {
                        Err(TryRecvError::Empty) => Some(FaviconWork::Fetch(handle)),
                        Err(TryRecvError::Disconnected) => None,
                        Ok(completion) => {
                            let requested = completion.request.url.clone();
                            // Reject oversized bodies before admitting them to
                            // the private HTTP cache. Transport retains its
                            // existing global size limit.
                            if completion
                                .result
                                .as_ref()
                                .is_ok_and(|response| response.body.len() > MAX_FAVICON_BYTES)
                            {
                                None
                            } else {
                                let document =
                                    self.pages[&id].navigation.committed().target.history_url();
                                match self.finish_cached_fetch(completion) {
                                    Ok(response)
                                        if valid_favicon_response(
                                            &document, &requested, &response,
                                        ) =>
                                    {
                                        for issue in self.cookies.absorb_response(&response) {
                                            eprintln!("browser cookie rejected: {}", issue.message);
                                        }
                                        Some(FaviconWork::DecodePending(response))
                                    }
                                    _ => None,
                                }
                            }
                        }
                    }
                }
                FaviconWork::DecodePending(response) => match self.favicon_decoder.submit(response)
                {
                    DecodeAdmission::Accepted(reply) => Some(FaviconWork::Decoding(reply)),
                    DecodeAdmission::Busy(response) => Some(FaviconWork::DecodePending(*response)),
                    DecodeAdmission::Failed => None,
                },
                FaviconWork::Decoding(reply) => match reply.try_recv() {
                    Ok(icon) => {
                        finished_icon = icon;
                        None
                    }
                    Err(TryRecvError::Empty) => Some(FaviconWork::Decoding(reply)),
                    Err(TryRecvError::Disconnected) => None,
                },
            };
            // All work above is synchronous state handling on the app
            // thread; this serial gate also documents the ownership rule
            // for any future completion fan-out.
            let Some(page) = self
                .pages
                .get_mut(&id)
                .filter(|page| page.document_serial == serial && page.navigation.pending.is_none())
            else {
                continue;
            };
            page.favicon.pending = next;
            if let Some(icon) = finished_icon {
                page.favicon.next = page.favicon.candidates.len();
                if self.tabs.set_favicon(id, Some(icon)) {
                    self.repaint_chrome();
                }
            } else if page.favicon.pending.is_none() {
                self.start_next_favicon(id);
            }
        }
    }
}
