//! Per-symbolizer GSYM publication polling and build retries.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gsym_cache::BuildId;

use super::linux_gsym_cache::{BuildRequestError, PublishedBuilds};
use super::{GsymBuildRequest, GsymCacheSession};

const GSYM_CACHE_RECHECK_BATCHES: u16 = 4096;

/// Tracks cache publications and sends background build requests between batches.
pub(super) struct GsymClient {
    session: Option<GsymCacheSession>,
    generation: u64,
    recheck_batches: u16,
    pending_builds: VecDeque<GsymBuildRequest>,
    retry_at: Option<Instant>,
}

impl GsymClient {
    pub(super) fn new(session: Option<GsymCacheSession>) -> Self {
        let generation = session.as_ref().map_or(0, GsymCacheSession::generation);
        Self {
            session,
            generation,
            recheck_batches: GSYM_CACHE_RECHECK_BATCHES,
            pending_builds: VecDeque::new(),
            retry_at: None,
        }
    }

    pub(super) fn session(&self) -> Option<&GsymCacheSession> {
        self.session.as_ref()
    }

    pub(super) fn set_session(&mut self, session: GsymCacheSession) {
        // Requests belong to the old queue and cannot move to a new session.
        self.clear_pending();
        self.generation = session.generation();
        self.recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
        self.session = Some(session);
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending_builds.clear();
        self.retry_at = None;
    }

    pub(super) fn builds_enabled(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(GsymCacheSession::builds_enabled)
    }

    pub(super) fn is_cached(&self, build_id: &BuildId) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.cache().lookup(build_id).ok().flatten().is_some())
    }

    pub(super) fn poll_publications(&mut self) -> Option<PublishedBuilds> {
        let session = self.session.as_ref()?;
        if !session.builds_enabled() {
            return None;
        }
        let generation = session.generation();
        let published = if generation != self.generation {
            let published = session.published_after(self.generation);
            self.generation = generation;
            self.recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
            published
        } else if self.recheck_batches == 0 {
            // A periodic full check also covers publications lost from the bounded log.
            self.recheck_batches = GSYM_CACHE_RECHECK_BATCHES;
            PublishedBuilds::RecheckCache
        } else {
            self.recheck_batches -= 1;
            return None;
        };
        Some(published)
    }

    pub(super) fn enqueue_build(&mut self, request: GsymBuildRequest) {
        self.pending_builds.push_back(request);
    }

    pub(super) fn request_pending_builds(&mut self) {
        if self.pending_builds.is_empty()
            || self
                .retry_at
                .is_some_and(|retry_at| Instant::now() < retry_at)
        {
            return;
        }
        let Some(session) = self.session.take() else {
            self.pending_builds.clear();
            return;
        };
        while let Some(request) = self.pending_builds.pop_front() {
            match session.request_build(request) {
                Err(BuildRequestError::Full(request)) => {
                    // Preserve FIFO order and wait before probing a full queue again.
                    self.pending_builds.push_front(request);
                    break;
                }
                Err(BuildRequestError::Disconnected) => {
                    // The queue cannot recover without installing a new session.
                    self.pending_builds.clear();
                    self.retry_at = None;
                    return;
                }
                Ok(()) => {}
            }
        }
        self.retry_at =
            (!self.pending_builds.is_empty()).then(|| Instant::now() + Duration::from_secs(1));
        self.session = Some(session);
    }
}
