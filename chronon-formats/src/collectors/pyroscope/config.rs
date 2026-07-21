use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_TYPE, TRANSFER_ENCODING,
};
use reqwest::Url;

use super::error::{PyroscopeError, Result as PyroscopeResult};
use super::proto::LabelPair;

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
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Result<Self, String> {
        let username = username.into();
        if username.trim().is_empty() {
            return Err("Pyroscope basic authentication requires a non-empty username".to_string());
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
pub struct PyroscopeBearerToken {
    authorization: HeaderValue,
}

impl PyroscopeBearerToken {
    pub fn new(token: impl AsRef<str>) -> Result<Self, String> {
        let token = token.as_ref();
        if token.trim().is_empty() {
            return Err("Pyroscope bearer token must not be empty".to_string());
        }
        let authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|err| format!("invalid Pyroscope bearer token: {err}"))?;
        Ok(Self { authorization })
    }

    pub fn expose(&self) -> &str {
        self.authorization
            .to_str()
            .expect("bearer tokens are created from visible strings")
            .strip_prefix("Bearer ")
            .expect("bearer authorization uses the Bearer scheme")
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
pub struct PyroscopeHeader {
    name: HeaderName,
    value: HeaderValue,
}

impl PyroscopeHeader {
    pub fn new(name: impl AsRef<str>, value: impl AsRef<str>) -> Result<Self, String> {
        let raw_name = name.as_ref();
        let name = HeaderName::from_bytes(raw_name.as_bytes())
            .map_err(|err| format!("invalid Pyroscope header name `{raw_name}`: {err}"))?;
        let value = HeaderValue::from_str(value.as_ref())
            .map_err(|err| format!("invalid Pyroscope header value for `{name}`: {err}"))?;
        Ok(Self { name, value })
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn value(&self) -> &str {
        self.value
            .to_str()
            .expect("Pyroscope headers are created from visible strings")
    }
}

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
pub enum PyroscopeProfileKind {
    ProcessCpu,
    Wall,
    Gil,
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

#[derive(Clone, Copy)]
pub(super) struct ProfileTypeSpec {
    pub(super) name: &'static str,
    pub(super) sample_type: &'static str,
}

#[derive(Clone)]
pub struct PyroscopeOptions {
    pub url: String,
    pub service_name: Option<String>,
    pub labels: Vec<(String, String)>,
    /// `(label name, target environment variable)` pairs resolved once the target PID is known.
    pub labels_from_env: Vec<(String, String)>,
    pub tenant_id: Option<String>,
    pub auth: Option<PyroscopeAuth>,
    pub headers: Vec<PyroscopeHeader>,
    pub upload_interval: Duration,
    pub upload_timeout: Duration,
    pub queue_size: usize,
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
    pub fn validate(&self) -> PyroscopeResult<()> {
        self.validate_inner()
            .map_err(PyroscopeError::InvalidConfiguration)
    }

    /// Verify that the configured Pyroscope server is ready before profiling starts.
    pub fn preflight(&self) -> PyroscopeResult<()> {
        self.validate()?;
        let ready_url = build_endpoint_url(&self.url, &[READY_PATH])
            .map_err(PyroscopeError::InvalidConfiguration)?;
        let headers = build_headers(&self.headers).map_err(PyroscopeError::InvalidConfiguration)?;
        let tenant_id = self
            .tenant_id
            .as_deref()
            .map(parse_tenant_id)
            .transpose()
            .map_err(PyroscopeError::InvalidConfiguration)?;
        super::upload::preflight(
            ready_url,
            self.upload_timeout,
            headers,
            self.auth.as_ref(),
            tenant_id.as_ref(),
        )
    }

    fn validate_inner(&self) -> Result<(), String> {
        build_push_url(&self.url)?;
        let headers = build_headers(&self.headers)?;
        validate_options(
            self,
            self.service_name.as_deref().unwrap_or("chronon"),
            &headers,
        )?;
        self.tenant_id.as_deref().map(parse_tenant_id).transpose()?;
        Ok(())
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
    pub fn new(
        options: PyroscopeOptions,
        fallback_service_name: String,
        profile_kind: PyroscopeProfileKind,
        runtime: Option<PyroscopeRuntime>,
    ) -> PyroscopeResult<Self> {
        Self::new_inner(options, fallback_service_name, profile_kind, runtime)
            .map_err(PyroscopeError::InvalidConfiguration)
    }

    fn new_inner(
        options: PyroscopeOptions,
        fallback_service_name: String,
        profile_kind: PyroscopeProfileKind,
        runtime: Option<PyroscopeRuntime>,
    ) -> Result<Self, String> {
        let service_name = options
            .service_name
            .as_deref()
            .unwrap_or(&fallback_service_name)
            .to_string();
        let push_url = build_push_url(&options.url)?;
        let headers = build_headers(&options.headers)?;
        validate_options(&options, &service_name, &headers)?;
        if !options.labels_from_env.is_empty() {
            return Err(
                "Pyroscope target environment labels must be resolved before creating the collector"
                    .to_string(),
            );
        }
        let tenant_id = options
            .tenant_id
            .as_deref()
            .map(parse_tenant_id)
            .transpose()?;
        let labels = build_labels(
            &options.labels,
            &service_name,
            profile_kind,
            runtime.as_ref(),
        );
        let PyroscopeOptions {
            auth,
            upload_interval,
            upload_timeout,
            queue_size,
            max_retries,
            ..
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

fn build_push_url(value: &str) -> Result<Url, String> {
    build_endpoint_url(value, &[PUSH_SERVICE, PUSH_METHOD])
}

fn build_endpoint_url(value: &str, path: &[&str]) -> Result<Url, String> {
    let mut url =
        Url::parse(value).map_err(|err| format!("invalid --pyroscope-base-url: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported --pyroscope-base-url scheme `{}`; use http:// or https://",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "--pyroscope-base-url must not contain credentials; use a Pyroscope authentication option"
                .to_string(),
        );
    }
    url.path_segments_mut()
        .map_err(|_| "Pyroscope URL cannot be used as a base URL".to_string())?
        .pop_if_empty()
        .extend(path);
    url.set_fragment(None);
    Ok(url)
}

fn validate_options(
    options: &PyroscopeOptions,
    service_name: &str,
    headers: &HeaderMap,
) -> Result<(), String> {
    if service_name.trim().is_empty() {
        return Err("--pyroscope-service-name must contain a non-whitespace character".to_string());
    }
    if options.upload_interval.is_zero() {
        return Err("--pyroscope-upload-interval must be greater than zero".to_string());
    }
    if options.upload_interval.as_micros() == 0 {
        return Err("--pyroscope-upload-interval must be at least 1us".to_string());
    }
    if options.upload_timeout.is_zero() {
        return Err("--pyroscope-upload-timeout must be greater than zero".to_string());
    }
    if options.upload_timeout > MAX_UPLOAD_TIMEOUT {
        return Err(format!(
            "--pyroscope-upload-timeout must not exceed {}s",
            MAX_UPLOAD_TIMEOUT.as_secs()
        ));
    }
    if options.queue_size == 0 {
        return Err("--pyroscope-queue-size must be greater than zero".to_string());
    }
    if options.max_retries > MAX_MAX_RETRIES {
        return Err(format!(
            "--pyroscope-max-retries must not exceed {MAX_MAX_RETRIES}"
        ));
    }
    if options
        .tenant_id
        .as_ref()
        .is_some_and(|tenant| tenant.trim().is_empty())
    {
        return Err("--pyroscope-tenant-id must not be empty".to_string());
    }
    if let Some(header) = MANAGED_HEADERS
        .iter()
        .find(|header| headers.contains_key(*header))
    {
        return Err(format!(
            "Pyroscope header `{header}` is managed by Chronon; remove its --pyroscope-header option"
        ));
    }
    if headers.contains_key(AUTHORIZATION) && options.auth.is_some() {
        return Err(
            "Pyroscope Authorization header cannot be combined with auth options".to_string(),
        );
    }
    if headers.contains_key(&TENANT_HEADER) && options.tenant_id.is_some() {
        return Err(
            "Pyroscope X-Scope-OrgID header cannot be combined with --pyroscope-tenant-id"
                .to_string(),
        );
    }

    let mut seen = BTreeMap::new();
    for (name, value) in &options.labels {
        validate_label_name(name, "--pyroscope-label")?;
        if let Some(prev) = seen.insert(name, value) {
            return Err(format!(
                "duplicate Pyroscope label `{name}` with values `{prev}` and `{value}`"
            ));
        }
    }
    let mut environment_labels = BTreeMap::new();
    for (name, variable) in &options.labels_from_env {
        validate_label_name(name, "--pyroscope-label-from-env")?;
        validate_environment_variable_name(variable)?;
        if seen.contains_key(name) {
            return Err(format!(
                "duplicate Pyroscope label `{name}` configured by both --pyroscope-label and --pyroscope-label-from-env"
            ));
        }
        if let Some(previous) = environment_labels.insert(name, variable) {
            return Err(format!(
                "duplicate Pyroscope label `{name}` from target environment variables `{previous}` and `{variable}`"
            ));
        }
    }
    Ok(())
}

fn validate_environment_variable_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("target environment variable names must not be empty".to_string());
    }
    if name.as_bytes().contains(&b'=') || name.as_bytes().contains(&0) {
        return Err(format!(
            "invalid target environment variable name `{name}` in --pyroscope-label-from-env"
        ));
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

fn build_headers(configured: &[PyroscopeHeader]) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::with_capacity(configured.len());
    for header in configured {
        if headers
            .insert(header.name.clone(), header.value.clone())
            .is_some()
        {
            return Err(format!("duplicate Pyroscope header `{}`", header.name));
        }
    }
    Ok(headers)
}

fn validate_label_name(name: &str, flag: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Pyroscope label names must not be empty".to_string());
    }
    if name
        .chars()
        .any(|c| !(c == '_' || c == '.' || c.is_ascii_alphanumeric()))
    {
        return Err(format!("invalid Pyroscope label name `{name}`"));
    }
    if name == "__name__" || name == "service_name" {
        return Err(format!(
            "`{name}` is managed by Chronon; pass a different `{flag}`"
        ));
    }
    Ok(())
}

fn parse_tenant_id(value: &str) -> Result<HeaderValue, String> {
    if value.trim().is_empty() {
        return Err("--pyroscope-tenant-id must not be empty".to_string());
    }
    HeaderValue::from_str(value).map_err(|err| format!("invalid --pyroscope-tenant-id: {err}"))
}

fn current_host() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown".to_string())
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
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
