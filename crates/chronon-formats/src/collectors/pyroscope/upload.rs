use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use prost::Message as _;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER, USER_AGENT,
};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use uuid::Uuid;

use super::config::{PyroscopeAuth, PyroscopeUploadConfig, TENANT_HEADER};
use super::error::{PyroscopeError, Result as PyroscopeResult};
use super::proto::{PushRequest, RawProfileSeries, RawSample};
use super::window::WindowSnapshot;
use crate::collectors::pprof::encode::{encode_pprof, ProfileData, ProfileStacks};

const USER_AGENT_VALUE: &str = concat!("chronon/", env!("CARGO_PKG_VERSION"));
const MAX_RESPONSE_BODY_BYTES: u64 = 16 * 1024;
const BASE_BACKOFF_MILLIS: u64 = 100;
// Kept short so a Ctrl-C during shutdown does not block on an unreachable server.
const FINAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Longest an upload backs off before retrying, so a hostile `Retry-After` cannot
/// stall the run indefinitely.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct UploadStats {
    pub(super) dropped_windows: u64,
    pub(super) dropped_samples: u64,
    pub(super) failed_windows: u64,
    pub(super) succeeded_windows: u64,
    pub(super) last_error: Option<String>,
}

/// Owns the upload queue and joins its worker during a bounded finish.
pub(super) struct Uploader {
    queue: Arc<UploadQueue>,
    worker: Option<JoinHandle<UploadStats>>,
}

impl Uploader {
    pub(super) fn new(queue: Arc<UploadQueue>, worker: Option<JoinHandle<UploadStats>>) -> Self {
        Self { queue, worker }
    }

    pub(super) fn enqueue(&self, snapshot: WindowSnapshot) {
        self.queue.enqueue(snapshot);
    }

    pub(super) fn enqueue_preserving(&self, snapshot: WindowSnapshot) {
        self.queue.enqueue_preserving(snapshot);
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.queue.close(FINAL_DRAIN_TIMEOUT);
        let Some(uploader) = self.worker.take() else {
            return Ok(());
        };
        let stats = uploader
            .join()
            .map_err(|_| io::Error::other("Pyroscope uploader panicked"))?;
        if stats.dropped_windows > 0 {
            tracing::warn!(
                target: "chronon::pyroscope",
                dropped_windows = stats.dropped_windows,
                dropped_samples = stats.dropped_samples,
                "Pyroscope upload queue dropped windows under backpressure"
            );
        }
        // A single transient upload failure should not fail a run that otherwise
        // delivered its profile; only error out when nothing reached the server.
        if stats.succeeded_windows == 0 && (stats.failed_windows > 0 || stats.dropped_windows > 0) {
            return Err(io::Error::other(stats.last_error.unwrap_or_else(|| {
                format!(
                    "Pyroscope delivered no windows: {} failed and {} were dropped before upload",
                    stats.failed_windows, stats.dropped_windows
                )
            })));
        }
        if stats.failed_windows > 0 {
            tracing::warn!(
                target: "chronon::pyroscope",
                failed_windows = stats.failed_windows,
                succeeded_windows = stats.succeeded_windows,
                error = stats.last_error.as_deref().unwrap_or(""),
                "Some Pyroscope upload windows failed after retries"
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn queued_weight(&self) -> crate::collectors::pprof::units::Nanos {
        self.queue.queued_weight()
    }
}

impl Drop for Uploader {
    fn drop(&mut self) {
        if self.worker.is_none() {
            return;
        }
        self.queue.abort();
        self.worker.take();
    }
}

/// A bounded queue of windows awaiting upload. When full it drops the oldest window
/// so a slow or unreachable server applies backpressure to storage, not to sampling.
pub(super) struct UploadQueue {
    state: Mutex<UploadQueueState>,
    ready: Condvar,
    capacity: usize,
}

#[derive(Default)]
struct UploadQueueState {
    items: VecDeque<(WindowSnapshot, bool)>,
    drain_deadline: Option<Instant>,
    aborted: bool,
    dropped_windows: u64,
    dropped_samples: u64,
}

impl UploadQueue {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(UploadQueueState::default()),
            ready: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    pub(super) fn enqueue(&self, snapshot: WindowSnapshot) {
        self.enqueue_inner(snapshot, false);
    }

    pub(super) fn enqueue_preserving(&self, snapshot: WindowSnapshot) {
        self.enqueue_inner(snapshot, true);
    }

    fn enqueue_inner(&self, snapshot: WindowSnapshot, preserve: bool) {
        let mut state = recover_poison(self.state.lock());
        if state.drain_deadline.is_some() || state.aborted {
            return;
        }
        let ordinary_count = state
            .items
            .iter()
            .filter(|(_, protected)| !protected)
            .count();
        let full = state.items.len() >= self.capacity.saturating_add(1);
        if full || (!preserve && ordinary_count >= self.capacity) {
            let ordinary = state.items.iter().position(|(_, protected)| !protected);
            let dropped = ordinary
                .and_then(|index| state.items.remove(index))
                .or_else(|| preserve.then(|| state.items.pop_front()).flatten());
            let Some((dropped, _)) = dropped else {
                state.dropped_windows += 1;
                state.dropped_samples += snapshot.sample_count;
                return;
            };
            state.dropped_windows += 1;
            state.dropped_samples += dropped.sample_count;
        }
        state.items.push_back((snapshot, preserve));
        self.ready.notify_one();
    }

    pub(super) fn pop(&self) -> Option<WindowSnapshot> {
        let mut state = recover_poison(self.state.lock());
        loop {
            if state.aborted {
                return None;
            }
            if state
                .drain_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                discard_pending(&mut state);
                return None;
            }
            if let Some((snapshot, _)) = state.items.pop_front() {
                return Some(snapshot);
            }
            if state.drain_deadline.is_some() {
                return None;
            }
            state = recover_poison(self.ready.wait(state));
        }
    }

    pub(super) fn close(&self, timeout: Duration) {
        let mut state = recover_poison(self.state.lock());
        state.drain_deadline = Some(Instant::now() + timeout);
        self.ready.notify_all();
    }

    pub(super) fn abort(&self) {
        let mut state = recover_poison(self.state.lock());
        state.aborted = true;
        discard_pending(&mut state);
        self.ready.notify_all();
    }

    fn request_timeout(&self, configured: Duration) -> Result<Duration, String> {
        let state = recover_poison(self.state.lock());
        if state.aborted {
            return Err("Pyroscope upload aborted during shutdown".to_string());
        }
        let Some(deadline) = state.drain_deadline else {
            return Ok(configured);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Pyroscope final upload deadline expired".to_string());
        }
        Ok(configured.min(remaining))
    }

    fn wait_retry(&self, duration: Duration) -> bool {
        let retry_at = Instant::now() + duration;
        let mut state = recover_poison(self.state.lock());
        loop {
            if state.aborted {
                return false;
            }
            let now = Instant::now();
            if state.drain_deadline.is_some_and(|deadline| now >= deadline) {
                return false;
            }
            if now >= retry_at {
                return true;
            }
            let wait_until = state
                .drain_deadline
                .map_or(retry_at, |deadline| deadline.min(retry_at));
            state = recover_poison(
                self.ready
                    .wait_timeout(state, wait_until.saturating_duration_since(now)),
            )
            .0;
        }
    }

    fn dropped(&self) -> (u64, u64) {
        let state = recover_poison(self.state.lock());
        (state.dropped_windows, state.dropped_samples)
    }

    #[cfg(test)]
    pub(super) fn queued_weight(&self) -> crate::collectors::pprof::units::Nanos {
        let state = recover_poison(self.state.lock());
        state
            .items
            .iter()
            .flat_map(|(snapshot, _)| snapshot.stacks.weights())
            .sum()
    }
}

fn recover_poison<T>(result: std::sync::LockResult<T>) -> T {
    match result {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn discard_pending(state: &mut UploadQueueState) {
    state.dropped_windows += state.items.len() as u64;
    state.dropped_samples += state
        .items
        .drain(..)
        .map(|(snapshot, _)| snapshot.sample_count)
        .sum::<u64>();
}

pub(super) fn build_client(timeout: Duration, mut headers: HeaderMap) -> PyroscopeResult<Client> {
    headers
        .entry(USER_AGENT)
        .or_insert(HeaderValue::from_static(USER_AGENT_VALUE));
    Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .default_headers(headers)
        .build()
        .map_err(PyroscopeError::HttpClient)
}

pub(super) fn preflight(
    ready_url: Url,
    timeout: Duration,
    headers: HeaderMap,
    auth: Option<&PyroscopeAuth>,
    tenant_id: Option<&HeaderValue>,
) -> PyroscopeResult<()> {
    let client = build_client(timeout, headers)?;
    let request = apply_credentials(client.get(ready_url.clone()), auth, tenant_id);
    let response = request
        .send()
        .map_err(|err| PyroscopeError::Preflight(format!("could not reach {ready_url}: {err}")))?;
    if response.status().is_success() {
        discard_response_body(response);
        return Ok(());
    }

    let status = response.status();
    let body = read_error_body(response);
    Err(PyroscopeError::Preflight(http_failure_detail(
        &format!("{ready_url} returned"),
        status,
        &body,
    )))
}

fn http_failure_detail(context: &str, status: StatusCode, body: &str) -> String {
    if body.is_empty() {
        format!("{context} HTTP {status}")
    } else {
        format!("{context} HTTP {status}: {body}")
    }
}

fn apply_credentials(
    mut request: reqwest::blocking::RequestBuilder,
    auth: Option<&PyroscopeAuth>,
    tenant_id: Option<&HeaderValue>,
) -> reqwest::blocking::RequestBuilder {
    match auth {
        Some(PyroscopeAuth::Basic(auth)) => {
            request = request.basic_auth(auth.username(), Some(auth.password()));
        }
        Some(PyroscopeAuth::Bearer(token)) => {
            request = request.header(AUTHORIZATION, token.authorization());
        }
        None => {}
    }
    if let Some(tenant_id) = tenant_id {
        request = request.header(TENANT_HEADER, tenant_id);
    }
    request
}

pub(super) fn uploader_loop(
    queue: Arc<UploadQueue>,
    config: PyroscopeUploadConfig,
    client: Client,
) -> UploadStats {
    let mut stats = UploadStats::default();
    while let Some(snapshot) = queue.pop() {
        match upload_snapshot(&client, &config, &queue, snapshot) {
            Ok(()) => stats.succeeded_windows += 1,
            Err(err) => {
                stats.failed_windows += 1;
                stats.last_error = Some(err);
            }
        }
    }
    let (dropped_windows, dropped_samples) = queue.dropped();
    stats.dropped_windows = dropped_windows;
    stats.dropped_samples = dropped_samples;
    stats
}

fn upload_snapshot(
    client: &Client,
    config: &PyroscopeUploadConfig,
    queue: &UploadQueue,
    snapshot: WindowSnapshot,
) -> Result<(), String> {
    let body = encode_push_body(&snapshot, config).map_err(|err| err.to_string())?;

    for attempt in 0..=config.max_retries {
        let request_timeout = queue.request_timeout(config.upload_timeout)?;
        let request = client
            .post(config.push_url.clone())
            .timeout(request_timeout)
            .header(CONTENT_TYPE, "application/proto")
            .header(CONTENT_ENCODING, "gzip");
        let request = apply_credentials(request, config.auth.as_ref(), config.tenant_id.as_ref());

        let mut retry_after = None;
        match request.body(body.clone()).send() {
            Ok(response) if response.status().is_success() => {
                discard_response_body(response);
                return Ok(());
            }
            Ok(response) => {
                let status = response.status();
                let retry = matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                ) || status.is_server_error();
                if retry {
                    retry_after = parse_retry_after(response.headers());
                }
                let body = read_error_body(response);
                let err = http_failure_detail("Pyroscope upload failed with", status, &body);
                if !retry || attempt == config.max_retries {
                    return Err(err);
                }
            }
            Err(err) => {
                let retry = err.is_timeout() || err.is_connect();
                let err = format!("Pyroscope upload request failed: {err}");
                if !retry || attempt == config.max_retries {
                    return Err(err);
                }
            }
        }
        // Retry connection failures, timeouts, 408, 429, and 5xx responses.
        // Both generated delays and server Retry-After values are capped.
        let backoff = retry_after.unwrap_or_else(|| retry_backoff(attempt));
        if !queue.wait_retry(backoff.min(MAX_BACKOFF)) {
            return Err("Pyroscope final upload deadline expired during retry".to_string());
        }
    }
    Err("Pyroscope upload exhausted retries without a terminal result".to_string())
}

fn encode_push_body(
    snapshot: &WindowSnapshot,
    config: &PyroscopeUploadConfig,
) -> PyroscopeResult<Bytes> {
    let raw_profile = encode_pprof(
        ProfileData {
            start: snapshot.start,
            duration: snapshot.duration,
            sample_interval: snapshot.sample_interval,
            frames: &snapshot.frames,
            stacks: ProfileStacks::Weighted(&snapshot.stacks),
        },
        config.profile_kind.sample_type(),
    );
    let request = PushRequest {
        series: vec![RawProfileSeries {
            labels: config.labels.clone(),
            samples: vec![RawSample {
                raw_profile,
                id: Uuid::new_v4().to_string(),
            }],
        }],
    };
    let body = request.encode_to_vec();
    gzip_bytes(&body)
        .map(Bytes::from)
        .map_err(PyroscopeError::Compress)
}

fn discard_response_body(response: Response) {
    let _ = io::copy(
        &mut response.take(MAX_RESPONSE_BODY_BYTES + 1),
        &mut io::sink(),
    );
}

fn read_error_body(response: Response) -> String {
    let mut bytes = Vec::new();
    match response
        .take(MAX_RESPONSE_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        Ok(_) if bytes.len() > MAX_RESPONSE_BODY_BYTES as usize => {
            bytes.truncate(MAX_RESPONSE_BODY_BYTES as usize);
            format!("{}... [truncated]", display_response_body(&bytes))
        }
        Ok(_) => display_response_body(&bytes),
        Err(err) => format!("failed to read response body: {err}"),
    }
}

fn display_response_body(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).escape_debug().to_string()
}

fn retry_backoff(attempt: u32) -> Duration {
    let ceiling = BASE_BACKOFF_MILLIS.saturating_mul(1_u64 << attempt.min(8));
    Duration::from_millis(fastrand::u64(0..=ceiling))
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_at(headers, SystemTime::now())
}

fn parse_retry_after_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    Some(retry_at.duration_since(now).unwrap_or_default())
}

fn gzip_bytes(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(input.len() / 2), Compression::fast());
    encoder.write_all(input)?;
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use flate2::read::GzDecoder;

    use super::super::config::{PyroscopeConfig, PyroscopeOptions, PyroscopeProfileKind};
    use super::super::proto::PushRequest;
    use super::*;
    use crate::collectors::pprof::frames::ProfileFrame;
    use crate::collectors::pprof::units::{Micros, Nanos};
    use crate::collectors::pprof::weighted::WeightedStacks;

    fn snapshot(start: u64) -> WindowSnapshot {
        let mut stacks = WeightedStacks::default();
        stacks.add(&[], None, Nanos(1));
        WindowSnapshot {
            start: Micros(start),
            duration: Micros(1),
            sample_interval: Nanos(1),
            frames: Vec::<ProfileFrame>::new(),
            stacks,
            sample_count: 1,
        }
    }

    #[test]
    fn drops_oldest_window_when_full() {
        let queue = UploadQueue::new(1);
        queue.enqueue(snapshot(1));
        queue.enqueue(snapshot(2));
        queue.close(FINAL_DRAIN_TIMEOUT);

        let snapshot = queue.pop().unwrap();
        assert_eq!(snapshot.start, Micros(2));
        assert!(queue.pop().is_none());
        assert_eq!(queue.dropped(), (1, 1));
    }

    #[test]
    fn keeps_multiple_corrections_within_the_bounded_queue() {
        let queue = UploadQueue::new(2);
        queue.enqueue_preserving(snapshot(1));
        queue.enqueue_preserving(snapshot(2));

        assert_eq!(queue.pop().unwrap().start, Micros(1));
        assert_eq!(queue.pop().unwrap().start, Micros(2));
        assert_eq!(queue.dropped(), (0, 0));
    }

    #[test]
    fn final_drain_deadline_discards_pending_windows() {
        let queue = UploadQueue::new(2);
        queue.enqueue(snapshot(1));
        queue.enqueue(snapshot(2));
        queue.close(Duration::ZERO);

        assert!(queue.pop().is_none());
        assert_eq!(queue.dropped(), (2, 2));
        assert!(queue.request_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn push_samples_use_uuid_ids() {
        let config = PyroscopeConfig::new(
            PyroscopeOptions::default(),
            "svc".to_string(),
            PyroscopeProfileKind::ProcessCpu,
            None,
        )
        .unwrap();
        let body = encode_push_body(&snapshot(1), &config.upload).unwrap();
        let mut decoded = Vec::new();
        GzDecoder::new(body.as_ref())
            .read_to_end(&mut decoded)
            .unwrap();
        let request = PushRequest::decode(decoded.as_slice()).unwrap();
        let id = &request.series[0].samples[0].id;

        assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 4);
    }

    #[test]
    fn parses_both_retry_after_forms() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "12".parse().unwrap());
        assert_eq!(
            parse_retry_after_at(&headers, now),
            Some(Duration::from_secs(12))
        );

        let retry_at = now + Duration::from_secs(20);
        headers.insert(
            RETRY_AFTER,
            httpdate::fmt_http_date(retry_at).parse().unwrap(),
        );
        assert_eq!(
            parse_retry_after_at(&headers, now),
            Some(Duration::from_secs(20))
        );
    }

    #[test]
    fn escapes_control_characters_in_error_bodies() {
        assert_eq!(
            display_response_body(b"invalid\n\x1b[31mprofile"),
            r"invalid\n\u{1b}[31mprofile"
        );
    }
}
