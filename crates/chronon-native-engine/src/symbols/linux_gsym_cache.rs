//! Shared GSYM cache sessions and their background build protocol.

use gsym_cache::{BuildId, Cache};
use rustc_hash::FxHashSet;
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const PUBLICATION_CAPACITY: usize = 1024;

static INSTALLED_SESSION: OnceLock<GsymCacheSession> = OnceLock::new();

#[derive(Clone)]
/// Shares a GSYM cache and, when configured, a bounded build request queue.
pub struct GsymCacheSession {
    shared: Arc<SessionShared>,
    requests: Option<RequestSender>,
}

#[derive(Clone)]
/// Bounded sender used to report queue saturation accurately.
struct RequestSender {
    sender: SyncSender<GsymCacheRequest>,
    capacity: usize,
}

/// Cache state shared by request producers and the single consumer.
struct SessionShared {
    cache: Cache,
    generation: AtomicU64,
    state: Mutex<SessionState>,
}

#[derive(Default)]
/// Deduplication and bounded publication history guarded by the session lock.
struct SessionState {
    pending: HashSet<Arc<BuildId>>,
    pending_access: HashSet<Arc<BuildId>>,
    access_wake_pending: bool,
    published: VecDeque<Publication>,
}

/// One completed build in generation order.
struct Publication {
    generation: u64,
    build_id: Arc<BuildId>,
}

/// The single consumer for a writable GSYM cache session.
///
/// Each received [`GsymCacheRequest::Build`] stays pending until the consumer
/// passes it to [`Self::finish`]. Dropping a request without finishing it stops
/// that build ID from being queued again in the same session.
pub struct GsymBuildQueue {
    receiver: Receiver<GsymCacheRequest>,
    shared: Arc<SessionShared>,
}

#[derive(Debug)]
#[must_use]
/// Work that the owner of a build queue must process.
pub enum GsymCacheRequest {
    /// Build and verify one image, then report the outcome with `finish`.
    Build(GsymBuildRequest),
    /// Flush all access records currently coalesced by the session.
    RecordAccess,
}

/// Outcome of processing a queued GSYM build.
#[derive(Debug)]
pub enum GsymBuildOutcome {
    /// A verified cache entry was published or already exists.
    Published,
    /// The build did not produce a usable cache entry.
    Failed,
}

/// Inputs for one deduplicated GSYM build.
///
/// The build ID is the cache key. The image path is the file from which the
/// consumer must build the entry.
#[derive(Debug)]
pub struct GsymBuildRequest {
    build_id: Arc<BuildId>,
    image: PathBuf,
}

#[derive(Debug)]
/// Failure to enqueue a build, retaining the request when the queue is full.
pub(super) enum BuildRequestError {
    Full(GsymBuildRequest),
    Disconnected,
}

/// Publication changes since a caller's last observed generation.
pub(super) enum PublishedBuilds {
    Incremental(FxHashSet<Arc<BuildId>>),
    RecheckCache,
}

impl SessionShared {
    fn new(cache: Cache) -> Self {
        Self {
            cache,
            generation: AtomicU64::new(0),
            state: Mutex::new(SessionState::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl GsymCacheSession {
    /// Creates a writable session and its single consumer queue.
    ///
    /// The consumer must call [`GsymBuildQueue::finish`] once for every build
    /// request that it receives.
    #[must_use]
    pub fn new(cache: Cache, queue_capacity: NonZeroUsize) -> (Self, GsymBuildQueue) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(queue_capacity.get());
        let shared = Arc::new(SessionShared::new(cache));
        let session = Self {
            shared: Arc::clone(&shared),
            requests: Some(RequestSender {
                sender,
                capacity: queue_capacity.get(),
            }),
        };
        let queue = GsymBuildQueue { receiver, shared };
        (session, queue)
    }

    #[must_use]
    /// Creates a session that can read entries but cannot request builds.
    pub fn read_only(cache: Cache) -> Self {
        Self {
            shared: Arc::new(SessionShared::new(cache)),
            requests: None,
        }
    }

    pub(super) fn builds_enabled(&self) -> bool {
        self.requests.is_some()
    }

    /// Installs the process-wide cache session, returning `self` if one exists.
    pub fn install(self) -> Result<(), Self> {
        INSTALLED_SESSION.set(self)
    }

    pub(crate) fn installed() -> Option<Self> {
        INSTALLED_SESSION.get().cloned()
    }

    #[must_use]
    pub(super) fn cache(&self) -> &Cache {
        &self.shared.cache
    }

    pub(super) fn request_build(&self, request: GsymBuildRequest) -> Result<(), BuildRequestError> {
        let Some(requests) = &self.requests else {
            return Err(BuildRequestError::Disconnected);
        };
        let mut state = self.shared.state();
        // Keep at most one queued or active build for each build ID.
        if !state.pending.insert(Arc::clone(&request.build_id)) {
            return Ok(());
        }
        let build_id = Arc::clone(&request.build_id);
        match requests.sender.try_send(GsymCacheRequest::Build(request)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(GsymCacheRequest::Build(request))) => {
                // A rejected request must be eligible for a later retry.
                state.pending.remove(request.build_id.as_ref());
                Err(BuildRequestError::Full(request))
            }
            Err(TrySendError::Disconnected(GsymCacheRequest::Build(request))) => {
                state.pending.remove(request.build_id.as_ref());
                Err(BuildRequestError::Disconnected)
            }
            Err(
                TrySendError::Full(GsymCacheRequest::RecordAccess)
                | TrySendError::Disconnected(GsymCacheRequest::RecordAccess),
            ) => {
                state.pending.remove(build_id.as_ref());
                Err(BuildRequestError::Disconnected)
            }
        }
    }

    pub(crate) fn record_access(&self, build_id: &Arc<BuildId>) {
        let Some(requests) = &self.requests else {
            return;
        };
        let mut state = self.shared.state();
        if state.pending_access.len() == requests.capacity
            || !state.pending_access.insert(Arc::clone(build_id))
        {
            return;
        }
        if !state.access_wake_pending {
            // One queue item wakes the consumer for all coalesced access updates.
            state.access_wake_pending = requests
                .sender
                .try_send(GsymCacheRequest::RecordAccess)
                .is_ok();
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    pub(super) fn published_after(&self, generation: u64) -> PublishedBuilds {
        let state = self.shared.state();
        // The fixed-size log cannot answer an older incremental query safely.
        if state
            .published
            .front()
            .is_some_and(|first| generation.saturating_add(1) < first.generation)
        {
            return PublishedBuilds::RecheckCache;
        }
        PublishedBuilds::Incremental(
            state
                .published
                .iter()
                .filter(|published| published.generation > generation)
                .map(|published| Arc::clone(&published.build_id))
                .collect(),
        )
    }
}

impl fmt::Debug for GsymCacheSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GsymCacheSession")
            .field("root", &self.cache().root())
            .field("epoch", &self.cache().epoch())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl GsymBuildQueue {
    /// Waits for the next build or access request.
    pub fn recv(&self) -> Result<GsymCacheRequest, std::sync::mpsc::RecvError> {
        self.receiver.recv()
    }

    /// Releases the build ID and publishes it only after a usable entry exists.
    pub fn finish(&self, request: GsymBuildRequest, outcome: GsymBuildOutcome) {
        let mut state = self.shared.state();
        state.pending.remove(request.build_id.as_ref());
        match outcome {
            GsymBuildOutcome::Failed => {}
            GsymBuildOutcome::Published => {
                // Store the publication before the release write exposes its generation.
                let generation = self
                    .shared
                    .generation
                    .load(Ordering::Relaxed)
                    .saturating_add(1);
                if state.published.len() == PUBLICATION_CAPACITY {
                    state.published.pop_front();
                }
                state.published.push_back(Publication {
                    generation,
                    build_id: request.build_id,
                });
                self.shared.generation.store(generation, Ordering::Release);
            }
        }
    }

    /// Takes all access updates represented by the current wake request.
    pub fn take_pending_access(&self) -> Vec<Arc<BuildId>> {
        let mut state = self.shared.state();
        state.access_wake_pending = false;
        state.pending_access.drain().collect()
    }

    #[must_use]
    /// Return the cache that the consumer must update before `Published`.
    pub fn cache(&self) -> &Cache {
        &self.shared.cache
    }
}

impl GsymBuildRequest {
    pub(crate) fn new(build_id: Arc<BuildId>, image: PathBuf) -> Self {
        Self { build_id, image }
    }

    #[must_use]
    pub fn build_id(&self) -> &BuildId {
        self.build_id.as_ref()
    }

    #[must_use]
    pub fn image(&self) -> &Path {
        &self.image
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn duplicate_build_requests_share_one_publication() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache"), 1_u32.into()).unwrap();
        let (session, queue) = GsymCacheSession::new(cache, NonZeroUsize::new(2).unwrap());
        let build_id = Arc::new(BuildId::new([0x12, 0x34]).unwrap());

        session
            .request_build(GsymBuildRequest::new(
                Arc::clone(&build_id),
                PathBuf::from("/first"),
            ))
            .unwrap();
        session
            .request_build(GsymBuildRequest::new(
                Arc::clone(&build_id),
                PathBuf::from("/duplicate"),
            ))
            .unwrap();
        let GsymCacheRequest::Build(request) = queue.recv().unwrap() else {
            panic!("expected build request");
        };
        assert_eq!(request.build_id(), build_id.as_ref());
        assert_eq!(request.image(), Path::new("/first"));
        assert!(matches!(
            queue.receiver.recv_timeout(Duration::from_millis(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));

        queue.finish(request, GsymBuildOutcome::Published);
        assert_eq!(session.generation(), 1);
        let PublishedBuilds::Incremental(published) = session.published_after(0) else {
            panic!("publication history should be complete");
        };
        assert_eq!(published.len(), 1);
        assert!(published.contains(&build_id));
    }

    #[test]
    fn rejected_build_requests_do_not_block() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache"), 1_u32.into()).unwrap();
        let (session, queue) = GsymCacheSession::new(cache, NonZeroUsize::new(1).unwrap());
        let first = Arc::new(BuildId::new([1]).unwrap());
        let second = Arc::new(BuildId::new([2]).unwrap());

        session
            .request_build(GsymBuildRequest::new(first, PathBuf::from("/first")))
            .unwrap();
        assert!(matches!(
            session.request_build(GsymBuildRequest::new(second, PathBuf::from("/second"))),
            Err(BuildRequestError::Full(_))
        ));
        let GsymCacheRequest::Build(request) = queue.recv().unwrap() else {
            panic!("expected build request");
        };
        assert_eq!(request.image(), Path::new("/first"));
        queue.finish(request, GsymBuildOutcome::Failed);
        assert_eq!(session.generation(), 0);
    }

    #[test]
    fn disconnected_build_queue_rejects_requests() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache"), 1_u32.into()).unwrap();
        let (session, queue) = GsymCacheSession::new(cache, NonZeroUsize::MIN);
        drop(queue);
        let after_disconnect = Arc::new(BuildId::new([4]).unwrap());
        assert!(matches!(
            session.request_build(GsymBuildRequest::new(
                after_disconnect,
                PathBuf::from("/after-disconnect")
            )),
            Err(BuildRequestError::Disconnected)
        ));
    }

    #[test]
    fn access_updates_are_coalesced() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache"), 1_u32.into()).unwrap();
        let (session, queue) = GsymCacheSession::new(cache, NonZeroUsize::new(2).unwrap());
        let build_id = Arc::new(BuildId::new([0x12, 0x34]).unwrap());

        session.record_access(&build_id);
        session.record_access(&build_id);

        assert!(matches!(
            queue.recv().unwrap(),
            GsymCacheRequest::RecordAccess
        ));
        assert_eq!(queue.take_pending_access(), [build_id]);
        assert!(matches!(
            queue.receiver.recv_timeout(Duration::from_millis(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
    }
}
