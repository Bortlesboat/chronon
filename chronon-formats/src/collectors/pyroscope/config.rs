use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_TYPE, TRANSFER_ENCODING,
};
use reqwest::Url;

use super::error::{PyroscopeConfigError, Result as PyroscopeResult};
use super::proto::LabelPair;
use crate::collectors::capture_env::{current_host, current_user};

const DEFAULT_URL: &str = "http://127.0.0.1:4040";
const DEFAULT_UPLOAD_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_QUEUE_SIZE: usize = 6;
const DEFAULT_MAX_RETRIES: u32 = 3;
const MAX_UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MAX_RETRIES: u32 = 10;
const PUSH_SERVICE: &str = "push.v1.PusherService";
const PUSH_METHOD: &str = "Push";
const READY_PATH: &str = "ready";
const MANAGED_HEADERS: [HeaderName; 4] = [
    CONTENT_TYPE,
    CONTENT_ENCODING,
    CONTENT_LENGTH,
    TRANSFER_ENCODING,
];
pub(super) const TENANT_HEADER: HeaderName = HeaderName::from_static("x-scope-orgid");

#[derive(Clone)]
pub struct PyroscopeBasicAuth {
    username: String,
    password: String,
}

impl PyroscopeBasicAuth {
    /// Validate and store a nonempty username and its password.
    ///
    /// Passwords may be empty because some servers allow that form.
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, PyroscopeConfigError> {
        let username = username.into();
        if username.trim().is_empty() {
            return Err(PyroscopeConfigError::EmptyBasicAuthUsername);
        }
        Ok(Self {
            username,
            password: password.into(),
        })
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }
}

#[derive(Clone)]
/// A bearer token with its validated HTTP Authorization value.
pub struct PyroscopeBearerToken {
    token: String,
    authorization: HeaderValue,
}

impl PyroscopeBearerToken {
    /// Validate a nonempty token and build its `Bearer` header value.
    pub fn new(token: impl AsRef<str>) -> Result<Self, PyroscopeConfigError> {
        let token = token.as_ref();
        if token.trim().is_empty() {
            return Err(PyroscopeConfigError::EmptyBearerToken);
        }
        let authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|source| PyroscopeConfigError::BearerToken { source })?;
        Ok(Self {
            token: token.to_string(),
            authorization,
        })
    }

    /// Return the token without the `Bearer ` prefix.
    pub fn expose(&self) -> &str {
        &self.token
    }

    pub(super) fn authorization(&self) -> HeaderValue {
        self.authorization.clone()
    }
}

#[derive(Clone)]
pub enum PyroscopeAuth {
    Basic(PyroscopeBasicAuth),
    Bearer(PyroscopeBearerToken),
}

#[derive(Clone, PartialEq, Eq)]
/// A validated custom HTTP header.
///
/// Names follow HTTP case-insensitive normalization. Duplicate and managed
/// headers are rejected when options are validated.
pub struct PyroscopeHeader {
    name: HeaderName,
    value: HeaderValue,
    visible_value: String,
}

impl PyroscopeHeader {
    /// Parse an HTTP header name and value.
    pub fn new(
        name: impl AsRef<str>,
        value: impl AsRef<str>,
    ) -> Result<Self, PyroscopeConfigError> {
        let raw_name = name.as_ref();
        let name = HeaderName::from_bytes(raw_name.as_bytes()).map_err(|source| {
            PyroscopeConfigError::InvalidHeaderName {
                name: raw_name.to_string(),
                source,
            }
        })?;
        let visible_value = value.as_ref().to_string();
        let value = HeaderValue::from_str(&visible_value).map_err(|source| {
            PyroscopeConfigError::InvalidHeaderValue {
                name: name.clone(),
                source,
            }
        })?;
        Ok(Self {
            name,
            value,
            visible_value,
        })
    }

    /// Return the normalized header name.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Return the header value exactly as supplied to [`Self::new`].
    pub fn value(&self) -> &str {
        &self.visible_value
    }
}

/// Runtime labels attached to each uploaded series.
pub struct PyroscopeRuntime {
    name: &'static str,
    version: String,
}

impl PyroscopeRuntime {
    pub fn python(version: impl Into<String>) -> Self {
        Self {
            name: "python",
            version: version.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// The Pyroscope series and sample type to upload.
///
/// This choice controls time weighting. The collector does not inspect thread
/// status bits when deciding whether to include a sample.
pub enum PyroscopeProfileKind {
    /// Bill one sample interval per sample and do not bridge gaps.
    ProcessCpu,
    /// Bill elapsed wall time between nearby samples.
    Wall,
    /// Use GIL series labels and bridge nearby sample gaps.
    Gil,
    /// Use exception series labels and bridge nearby sample gaps.
    Exception,
}

impl PyroscopeProfileKind {
    pub(super) fn bridges_gaps(self) -> bool {
        !matches!(self, Self::ProcessCpu)
    }

    pub(super) fn spec(self) -> ProfileTypeSpec {
        let name = match self {
            Self::ProcessCpu => "process_cpu",
            Self::Wall => "wall",
            Self::Gil => "gil",
            Self::Exception => "exception",
        };
        let sample_type = if matches!(self, Self::ProcessCpu) {
            "cpu"
        } else {
            name
        };
        ProfileTypeSpec { name, sample_type }
    }
}

pub(super) struct ProfileTypeSpec {
    pub(super) name: &'static str,
    pub(super) sample_type: &'static str,
}

#[derive(Clone)]
pub struct PyroscopeOptions {
    /// Base server URL. The default is `http://127.0.0.1:4040`.
    pub url: String,
    /// Series service name. The caller supplies a fallback when this is absent.
    pub service_name: Option<String>,
    /// Static series labels. Configured values can replace generated defaults
    /// except for the managed `__name__` and `service_name` labels.
    pub labels: Vec<(String, String)>,
    /// `(label name, target environment variable)` pairs resolved once the target PID is known.
    pub labels_from_env: Vec<(String, String)>,
    pub tenant_id: Option<String>,
    pub auth: Option<PyroscopeAuth>,
    /// Custom request headers. Content framing is managed by the uploader.
    pub headers: Vec<PyroscopeHeader>,
    /// Profile window length. The default is 10 seconds.
    pub upload_interval: Duration,
    /// Timeout for each request. The default is 10 seconds and the maximum is
    /// 30 seconds.
    pub upload_timeout: Duration,
    /// Number of ordinary completed windows retained for upload. The default is
    /// 6 and must be nonzero.
    pub queue_size: usize,
    /// Number of retries after the first request. The default is 3 and the
    /// maximum is 10.
    pub max_retries: u32,
}

impl Default for PyroscopeOptions {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_string(),
            service_name: None,
            labels: Vec::new(),
            labels_from_env: Vec::new(),
            tenant_id: None,
            auth: None,
            headers: Vec::new(),
            upload_interval: DEFAULT_UPLOAD_INTERVAL,
            upload_timeout: DEFAULT_UPLOAD_TIMEOUT,
            queue_size: DEFAULT_QUEUE_SIZE,
            max_retries: DEFAULT_MAX_RETRIES,
        }
    }
}

impl PyroscopeOptions {
    /// Validate syntax and option conflicts without making a network request.
    pub fn validate(&self) -> PyroscopeResult<()> {
        self.validated_endpoint(
            &[PUSH_SERVICE, PUSH_METHOD],
            self.service_name.as_deref().unwrap_or("chronon"),
        )?;
        self.tenant_id.as_deref().map(parse_tenant_id).transpose()?;
        Ok(())
    }

    /// Verify that the configured Pyroscope server is ready before profiling starts.
    pub fn preflight(&self) -> PyroscopeResult<()> {
        let (ready_url, headers) = self.validated_endpoint(
            &[READY_PATH],
            self.service_name.as_deref().unwrap_or("chronon"),
        )?;
        let tenant_id = self.tenant_id.as_deref().map(parse_tenant_id).transpose()?;
        super::upload::preflight(
            ready_url,
            self.upload_timeout,
            headers,
            self.auth.as_ref(),
            tenant_id.as_ref(),
        )
    }

    fn validated_endpoint(
        &self,
        path: &[&str],
        service_name: &str,
    ) -> Result<(Url, HeaderMap), PyroscopeConfigError> {
        let url = build_endpoint_url(&self.url, path)?;
        let headers = build_headers(&self.headers)?;
        validate_options(self, service_name, &headers)?;
        Ok((url, headers))
    }
}

pub struct PyroscopeConfig {
    pub(super) upload_interval: Duration,
    pub(super) queue_size: usize,
    pub(super) headers: HeaderMap,
    pub(super) upload: PyroscopeUploadConfig,
}

pub(super) struct PyroscopeUploadConfig {
    pub(super) profile_kind: PyroscopeProfileKind,
    pub(super) push_url: Url,
    pub(super) labels: Vec<LabelPair>,
    pub(super) tenant_id: Option<HeaderValue>,
    pub(super) auth: Option<PyroscopeAuth>,
    pub(super) upload_timeout: Duration,
    pub(super) max_retries: u32,
}

impl PyroscopeConfig {
    /// Validate options and build a collector configuration.
    ///
    /// The push RPC path is appended to the base URL and any fragment is
    /// removed. Labels are sorted by name. Target environment labels must have
    /// been resolved and moved into `labels` before this call.
    pub fn new(
        options: PyroscopeOptions,
        fallback_service_name: String,
        profile_kind: PyroscopeProfileKind,
        runtime: Option<PyroscopeRuntime>,
    ) -> PyroscopeResult<Self> {
        let service_name = options
            .service_name
            .as_deref()
            .unwrap_or(&fallback_service_name);
        let (push_url, headers) =
            options.validated_endpoint(&[PUSH_SERVICE, PUSH_METHOD], service_name)?;
        if !options.labels_from_env.is_empty() {
            return Err(PyroscopeConfigError::UnresolvedEnvironmentLabels.into());
        }
        let tenant_id = options
            .tenant_id
            .as_deref()
            .map(parse_tenant_id)
            .transpose()?;
        let labels = build_labels(
            &options.labels,
            service_name,
            profile_kind,
            runtime.as_ref(),
        );
        let PyroscopeOptions {
            url: _,
            service_name: _,
            labels: _,
            labels_from_env: _,
            tenant_id: _,
            auth,
            headers: _,
            upload_interval,
            upload_timeout,
            queue_size,
            max_retries,
        } = options;
        Ok(Self {
            upload_interval,
            queue_size,
            headers,
            upload: PyroscopeUploadConfig {
                profile_kind,
                push_url,
                labels,
                tenant_id,
                auth,
                upload_timeout,
                max_retries,
            },
        })
    }
}

fn build_endpoint_url(value: &str, path: &[&str]) -> Result<Url, PyroscopeConfigError> {
    let mut url = Url::parse(value).map_err(|err| PyroscopeConfigError::Url(err.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(PyroscopeConfigError::UrlScheme {
            scheme: url.scheme().to_string(),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PyroscopeConfigError::UrlCredentials);
    }
    url.path_segments_mut()
        .map_err(|_| PyroscopeConfigError::UrlNotABase)?
        .pop_if_empty()
        .extend(path);
    url.set_fragment(None);
    Ok(url)
}

fn validate_options(
    options: &PyroscopeOptions,
    service_name: &str,
    headers: &HeaderMap,
) -> Result<(), PyroscopeConfigError> {
    if service_name.trim().is_empty() {
        return Err(PyroscopeConfigError::EmptyServiceName);
    }
    if options.upload_interval.as_micros() == 0 {
        return Err(PyroscopeConfigError::UploadIntervalTooSmall);
    }
    if options.upload_timeout.is_zero() {
        return Err(PyroscopeConfigError::ZeroUploadTimeout);
    }
    if options.upload_timeout > MAX_UPLOAD_TIMEOUT {
        return Err(PyroscopeConfigError::UploadTimeoutTooLarge {
            max_secs: MAX_UPLOAD_TIMEOUT.as_secs(),
        });
    }
    if options.queue_size == 0 {
        return Err(PyroscopeConfigError::ZeroQueueSize);
    }
    if options.max_retries > MAX_MAX_RETRIES {
        return Err(PyroscopeConfigError::TooManyRetries {
            max: MAX_MAX_RETRIES,
        });
    }
    if options
        .tenant_id
        .as_ref()
        .is_some_and(|tenant| tenant.trim().is_empty())
    {
        return Err(PyroscopeConfigError::EmptyTenantId);
    }
    if let Some(header) = MANAGED_HEADERS
        .iter()
        .find(|header| headers.contains_key(*header))
    {
        return Err(PyroscopeConfigError::ManagedHeader {
            name: header.clone(),
        });
    }
    if headers.contains_key(AUTHORIZATION) && options.auth.is_some() {
        return Err(PyroscopeConfigError::AuthorizationHeaderConflict);
    }
    if headers.contains_key(&TENANT_HEADER) && options.tenant_id.is_some() {
        return Err(PyroscopeConfigError::TenantHeaderConflict);
    }

    let mut seen = BTreeMap::new();
    for (name, value) in &options.labels {
        validate_label_name(name, "--pyroscope-label")?;
        if let Some(prev) = seen.insert(name, value) {
            return Err(PyroscopeConfigError::DuplicateLabel {
                name: name.clone(),
                first: prev.clone(),
                second: value.clone(),
            });
        }
    }
    let mut environment_labels = BTreeMap::new();
    for (name, variable) in &options.labels_from_env {
        validate_label_name(name, "--pyroscope-label-from-env")?;
        validate_environment_variable_name(variable)?;
        if seen.contains_key(name) {
            return Err(PyroscopeConfigError::DuplicateLabelSource { name: name.clone() });
        }
        if let Some(previous) = environment_labels.insert(name, variable) {
            return Err(PyroscopeConfigError::DuplicateEnvironmentLabel {
                name: name.clone(),
                first: previous.clone(),
                second: variable.clone(),
            });
        }
    }
    Ok(())
}

fn validate_environment_variable_name(name: &str) -> Result<(), PyroscopeConfigError> {
    if name.is_empty() {
        return Err(PyroscopeConfigError::EmptyEnvironmentVariableName);
    }
    if name.as_bytes().contains(&b'=') || name.as_bytes().contains(&0) {
        return Err(PyroscopeConfigError::InvalidEnvironmentVariableName {
            name: name.to_string(),
        });
    }
    Ok(())
}

fn build_labels(
    configured: &[(String, String)],
    service_name: &str,
    profile_kind: PyroscopeProfileKind,
    runtime: Option<&PyroscopeRuntime>,
) -> Vec<LabelPair> {
    let mut labels = BTreeMap::from([
        ("__name__".to_string(), profile_kind.spec().name.to_string()),
        ("host".to_string(), current_host()),
        ("otel.scope.name".to_string(), "chronon".to_string()),
        (
            "otel.scope.version".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
        ("service_name".to_string(), service_name.to_string()),
        ("user".to_string(), current_user()),
    ]);
    if let Some(runtime) = runtime {
        labels.insert("process.runtime.name".to_string(), runtime.name.to_string());
        labels.insert(
            "process.runtime.version".to_string(),
            runtime.version.clone(),
        );
    }
    for (name, value) in configured {
        labels.insert(name.clone(), value.clone());
    }
    labels
        .into_iter()
        .map(|(name, value)| LabelPair { name, value })
        .collect()
}

fn build_headers(configured: &[PyroscopeHeader]) -> Result<HeaderMap, PyroscopeConfigError> {
    let mut headers = HeaderMap::with_capacity(configured.len());
    for header in configured {
        if headers
            .insert(header.name.clone(), header.value.clone())
            .is_some()
        {
            return Err(PyroscopeConfigError::DuplicateHeader {
                name: header.name.clone(),
            });
        }
    }
    Ok(headers)
}

fn validate_label_name(name: &str, flag: &'static str) -> Result<(), PyroscopeConfigError> {
    if name.is_empty() {
        return Err(PyroscopeConfigError::EmptyLabelName);
    }
    if name
        .chars()
        .any(|c| !(c == '_' || c == '.' || c.is_ascii_alphanumeric()))
    {
        return Err(PyroscopeConfigError::InvalidLabelName {
            name: name.to_string(),
        });
    }
    if name == "__name__" || name == "service_name" {
        return Err(PyroscopeConfigError::ManagedLabelName {
            name: name.to_string(),
            flag,
        });
    }
    Ok(())
}

fn parse_tenant_id(value: &str) -> Result<HeaderValue, PyroscopeConfigError> {
    if value.trim().is_empty() {
        return Err(PyroscopeConfigError::EmptyTenantId);
    }
    HeaderValue::from_str(value).map_err(|source| PyroscopeConfigError::TenantId { source })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::thread;

    use super::super::proto::LabelPair;
    use super::*;

    fn label_map(labels: &[LabelPair]) -> BTreeMap<&str, &str> {
        labels
            .iter()
            .map(|label| (label.name.as_str(), label.value.as_str()))
            .collect()
    }

    fn test_config(
        options: PyroscopeOptions,
        kind: PyroscopeProfileKind,
    ) -> PyroscopeResult<PyroscopeConfig> {
        PyroscopeConfig::new(options, "svc".to_string(), kind, None)
    }

    fn serve_one(response: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/profiles/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let size = stream.read(&mut chunk).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..size]);
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (url, server)
    }

    #[test]
    fn each_kind_gets_a_distinct_profile_type_and_bridging() {
        assert_eq!(
            [
                PyroscopeProfileKind::ProcessCpu,
                PyroscopeProfileKind::Wall,
                PyroscopeProfileKind::Gil,
                PyroscopeProfileKind::Exception,
            ]
            .map(|kind| {
                let spec = kind.spec();
                (spec.name, spec.sample_type, kind.bridges_gaps())
            }),
            [
                ("process_cpu", "cpu", false),
                ("wall", "wall", true),
                ("gil", "gil", true),
                ("exception", "exception", true),
            ]
        );
    }

    #[test]
    fn labels_include_host_and_user() {
        let config = PyroscopeConfig::new(
            PyroscopeOptions::default(),
            "svc".to_string(),
            PyroscopeProfileKind::ProcessCpu,
            Some(PyroscopeRuntime::python("3.14.0")),
        )
        .unwrap();
        let labels = label_map(&config.upload.labels);

        assert_eq!(labels["__name__"], "process_cpu");
        assert_eq!(labels["service_name"], "svc");
        assert_eq!(labels["otel.scope.name"], "chronon");
        assert_eq!(labels["otel.scope.version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(labels["process.runtime.name"], "python");
        assert_eq!(labels["process.runtime.version"], "3.14.0");
        assert!(!labels["host"].is_empty());
        assert!(!labels["user"].is_empty());
        assert_eq!(labels.len(), 8);
    }

    #[test]
    fn explicit_host_and_user_labels_override_defaults() {
        let options = PyroscopeOptions {
            labels: vec![
                ("host".to_string(), "test-host".to_string()),
                ("user".to_string(), "test-user".to_string()),
            ],
            ..PyroscopeOptions::default()
        };
        let config = PyroscopeConfig::new(
            options,
            "svc".to_string(),
            PyroscopeProfileKind::ProcessCpu,
            Some(PyroscopeRuntime::python("3.14.0")),
        )
        .unwrap();
        let labels = label_map(&config.upload.labels);

        assert_eq!(
            labels,
            BTreeMap::from([
                ("__name__", "process_cpu"),
                ("host", "test-host"),
                ("otel.scope.name", "chronon"),
                ("otel.scope.version", env!("CARGO_PKG_VERSION")),
                ("process.runtime.name", "python"),
                ("process.runtime.version", "3.14.0"),
                ("service_name", "svc"),
                ("user", "test-user"),
            ])
        );
    }

    #[test]
    fn configured_service_name_overrides_the_fallback() {
        let options = PyroscopeOptions {
            service_name: Some("configured".to_string()),
            ..PyroscopeOptions::default()
        };
        let config = PyroscopeConfig::new(
            options,
            "fallback".to_string(),
            PyroscopeProfileKind::Wall,
            None,
        )
        .unwrap();

        assert_eq!(
            label_map(&config.upload.labels)["service_name"],
            "configured"
        );
    }

    #[test]
    fn accepts_dotted_label_names() {
        let options = PyroscopeOptions {
            labels: vec![("1st.deployment.environment".to_string(), "prod".to_string())],
            ..PyroscopeOptions::default()
        };
        let config = test_config(options, PyroscopeProfileKind::Wall).unwrap();
        let labels = label_map(&config.upload.labels);

        assert_eq!(labels["1st.deployment.environment"], "prod");
        assert!(!labels.contains_key("process.runtime.name"));
    }

    #[test]
    fn validates_target_environment_label_selectors() {
        let options = PyroscopeOptions {
            labels_from_env: vec![
                (
                    "deployment.environment".to_string(),
                    "DEPLOYMENT".to_string(),
                ),
                ("REGION".to_string(), "REGION".to_string()),
            ],
            ..PyroscopeOptions::default()
        };
        options.validate().unwrap();
        assert_eq!(
            test_config(options, PyroscopeProfileKind::Wall)
                .err()
                .unwrap()
                .to_string(),
            "Pyroscope target environment labels must be resolved before creating the collector"
        );
    }

    #[test]
    fn rejects_duplicate_static_and_environment_labels() {
        let options = PyroscopeOptions {
            labels: vec![("region".to_string(), "us-east".to_string())],
            labels_from_env: vec![("region".to_string(), "REGION".to_string())],
            ..PyroscopeOptions::default()
        };

        assert!(options
            .validate()
            .unwrap_err()
            .to_string()
            .contains("configured by both --pyroscope-label and --pyroscope-label-from-env"));
    }

    #[test]
    fn rejects_colon_in_label_name() {
        let options = PyroscopeOptions {
            labels: vec![("env:prod".to_string(), "1".to_string())],
            ..PyroscopeOptions::default()
        };
        let result = test_config(options, PyroscopeProfileKind::Wall);
        assert_eq!(
            result.err().unwrap().to_string(),
            "invalid Pyroscope label name `env:prod`"
        );
    }

    #[test]
    fn appends_push_path_to_base_path() {
        let options = PyroscopeOptions {
            url: "https://example.com/profiles/".to_string(),
            ..PyroscopeOptions::default()
        };
        let config = test_config(options, PyroscopeProfileKind::Wall).unwrap();

        assert_eq!(
            config.upload.push_url.as_str(),
            "https://example.com/profiles/push.v1.PusherService/Push"
        );
    }

    #[test]
    fn preflight_checks_ready_endpoint_with_request_context() {
        let (url, server) = serve_one("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nready");
        let options = PyroscopeOptions {
            url,
            tenant_id: Some("team-a".to_string()),
            auth: Some(PyroscopeAuth::Bearer(
                PyroscopeBearerToken::new("secret-token").unwrap(),
            )),
            headers: vec![PyroscopeHeader::new("X-Test", "present").unwrap()],
            upload_timeout: Duration::from_secs(2),
            ..PyroscopeOptions::default()
        };

        options.preflight().unwrap();
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /profiles/ready http/1.1\r\n"));
        assert!(request.contains("authorization: bearer secret-token\r\n"));
        assert!(request.contains("x-scope-orgid: team-a\r\n"));
        assert!(request.contains("x-test: present\r\n"));
    }

    #[test]
    fn preflight_rejects_unready_server_before_sampling() {
        let (url, server) =
            serve_one("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 9\r\n\r\nnot ready");
        let options = PyroscopeOptions {
            url,
            upload_timeout: Duration::from_secs(2),
            ..PyroscopeOptions::default()
        };

        let error = options.preflight().unwrap_err().to_string();
        server.join().unwrap();
        assert!(error.contains("pre-flight check failed"));
        assert!(error.contains("HTTP 503 Service Unavailable"));
        assert!(error.contains("not ready"));
    }

    #[test]
    fn rejects_non_http_urls() {
        let options = PyroscopeOptions {
            url: "file:///tmp/profiles".to_string(),
            ..PyroscopeOptions::default()
        };
        let result = test_config(options, PyroscopeProfileKind::Wall);

        assert_eq!(
            result.err().unwrap().to_string(),
            "unsupported --pyroscope-base-url scheme `file`; use http:// or https://"
        );
    }

    #[test]
    fn rejects_url_credentials() {
        let options = PyroscopeOptions {
            url: "https://user:secret@example.com".to_string(),
            ..PyroscopeOptions::default()
        };

        assert_eq!(
            test_config(options, PyroscopeProfileKind::Wall)
                .err()
                .unwrap()
                .to_string(),
            "--pyroscope-base-url must not contain credentials; use a Pyroscope authentication option"
        );
    }

    #[test]
    fn rejects_duplicate_headers_case_insensitively() {
        let options = PyroscopeOptions {
            headers: vec![
                PyroscopeHeader::new("X-Test", "one").unwrap(),
                PyroscopeHeader::new("x-test", "two").unwrap(),
            ],
            ..PyroscopeOptions::default()
        };
        let result = test_config(options, PyroscopeProfileKind::Wall);

        assert_eq!(
            result.err().unwrap().to_string(),
            "duplicate Pyroscope header `x-test`"
        );
    }

    #[test]
    fn rejects_request_framing_headers() {
        let options = PyroscopeOptions {
            headers: vec![PyroscopeHeader::new("Content-Length", "1").unwrap()],
            ..PyroscopeOptions::default()
        };
        let result = test_config(options, PyroscopeProfileKind::Wall);

        assert_eq!(
            result.err().unwrap().to_string(),
            "Pyroscope header `content-length` is managed by Chronon; remove its --pyroscope-header option"
        );
    }

    #[test]
    fn rejects_sub_microsecond_upload_intervals() {
        let options = PyroscopeOptions {
            upload_interval: Duration::from_nanos(999),
            ..PyroscopeOptions::default()
        };

        assert_eq!(
            test_config(options, PyroscopeProfileKind::Wall)
                .err()
                .unwrap()
                .to_string(),
            "--pyroscope-upload-interval must be at least 1us"
        );
    }

    #[test]
    fn rejects_unbounded_transport_settings() {
        let timeout = PyroscopeOptions {
            upload_timeout: MAX_UPLOAD_TIMEOUT + Duration::from_secs(1),
            ..PyroscopeOptions::default()
        };
        assert_eq!(
            test_config(timeout, PyroscopeProfileKind::Wall)
                .err()
                .unwrap()
                .to_string(),
            "--pyroscope-upload-timeout must not exceed 30s"
        );

        let retries = PyroscopeOptions {
            max_retries: MAX_MAX_RETRIES + 1,
            ..PyroscopeOptions::default()
        };
        assert_eq!(
            test_config(retries, PyroscopeProfileKind::Wall)
                .err()
                .unwrap()
                .to_string(),
            "--pyroscope-max-retries must not exceed 10"
        );
    }

    #[test]
    fn validates_auth_and_tenant_header_values_before_sampling() {
        assert!(PyroscopeBearerToken::new("bad\ntoken").is_err());
        let options = PyroscopeOptions {
            tenant_id: Some("bad\ntenant".to_string()),
            ..PyroscopeOptions::default()
        };
        assert!(test_config(options, PyroscopeProfileKind::Wall)
            .err()
            .unwrap()
            .to_string()
            .contains("invalid --pyroscope-tenant-id"));
    }
}
