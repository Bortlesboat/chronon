use std::io;

use reqwest::header::HeaderName;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PyroscopeError {
    #[error("{0}")]
    Configuration(#[from] PyroscopeConfigError),
    #[error("failed to create Pyroscope HTTP client: {0}")]
    HttpClient(#[source] reqwest::Error),
    #[error("Pyroscope pre-flight check failed: {0}")]
    Preflight(String),
    #[error("failed to start Pyroscope uploader: {0}")]
    UploaderThread(#[source] io::Error),
    #[error("failed to encode pprof profile: {0}")]
    Encode(#[source] prost::EncodeError),
    #[error("failed to gzip Pyroscope push request: {0}")]
    Compress(#[source] io::Error),
}

/// Everything rejected while turning `PyroscopeOptions` into a usable configuration.
#[derive(Debug, thiserror::Error)]
pub enum PyroscopeConfigError {
    #[error("Pyroscope basic authentication requires a non-empty username")]
    EmptyBasicAuthUsername,

    #[error("Pyroscope bearer token must not be empty")]
    EmptyBearerToken,

    #[error("invalid Pyroscope bearer token: {source}")]
    BearerToken {
        #[source]
        source: reqwest::header::InvalidHeaderValue,
    },

    #[error("invalid Pyroscope header name `{name}`: {source}")]
    InvalidHeaderName {
        name: String,
        #[source]
        source: reqwest::header::InvalidHeaderName,
    },

    #[error("invalid Pyroscope header value for `{name}`: {source}")]
    InvalidHeaderValue {
        name: HeaderName,
        #[source]
        source: reqwest::header::InvalidHeaderValue,
    },

    #[error("duplicate Pyroscope header `{name}`")]
    DuplicateHeader { name: HeaderName },

    #[error(
        "Pyroscope header `{name}` is managed by Chronon; remove its --pyroscope-header option"
    )]
    ManagedHeader { name: HeaderName },

    #[error("Pyroscope Authorization header cannot be combined with auth options")]
    AuthorizationHeaderConflict,

    #[error("Pyroscope X-Scope-OrgID header cannot be combined with --pyroscope-tenant-id")]
    TenantHeaderConflict,

    // `url::ParseError` is not nameable here: `url` reaches this crate only through `reqwest`.
    #[error("invalid --pyroscope-base-url: {0}")]
    Url(String),

    #[error("unsupported --pyroscope-base-url scheme `{scheme}`; use http:// or https://")]
    UrlScheme { scheme: String },

    #[error(
        "--pyroscope-base-url must not contain credentials; use a Pyroscope authentication option"
    )]
    UrlCredentials,

    #[error("Pyroscope URL cannot be used as a base URL")]
    UrlNotABase,

    #[error("--pyroscope-service-name must contain a non-whitespace character")]
    EmptyServiceName,

    #[error("--pyroscope-upload-interval must be at least 1us")]
    UploadIntervalTooSmall,

    #[error("--pyroscope-upload-interval is too large")]
    UploadIntervalTooLarge,

    #[error("--pyroscope-upload-timeout must be greater than zero")]
    ZeroUploadTimeout,

    #[error("--pyroscope-upload-timeout must not exceed {max_secs}s")]
    UploadTimeoutTooLarge { max_secs: u64 },

    #[error("--pyroscope-queue-size must be greater than zero")]
    ZeroQueueSize,

    #[error("--pyroscope-max-retries must not exceed {max}")]
    TooManyRetries { max: u32 },

    #[error("Pyroscope sampling requires a rate between 1 Hz and 1 MHz")]
    SampleRateOutOfRange,

    #[error("--pyroscope-tenant-id must not be empty")]
    EmptyTenantId,

    #[error("invalid --pyroscope-tenant-id: {source}")]
    TenantId {
        #[source]
        source: reqwest::header::InvalidHeaderValue,
    },

    #[error("Pyroscope label names must not be empty")]
    EmptyLabelName,

    #[error("invalid Pyroscope label name `{name}`")]
    InvalidLabelName { name: String },

    #[error("`{name}` is managed by Chronon; pass a different `{flag}`")]
    ManagedLabelName { name: String, flag: &'static str },

    #[error("duplicate Pyroscope label `{name}` with values `{first}` and `{second}`")]
    DuplicateLabel {
        name: String,
        first: String,
        second: String,
    },

    #[error(
        "duplicate Pyroscope label `{name}` configured by both --pyroscope-label and --pyroscope-label-from-env"
    )]
    DuplicateLabelSource { name: String },

    #[error(
        "duplicate Pyroscope label `{name}` from target environment variables `{first}` and `{second}`"
    )]
    DuplicateEnvironmentLabel {
        name: String,
        first: String,
        second: String,
    },

    #[error("target environment variable names must not be empty")]
    EmptyEnvironmentVariableName,

    #[error("invalid target environment variable name `{name}` in --pyroscope-label-from-env")]
    InvalidEnvironmentVariableName { name: String },

    #[error("Pyroscope target environment labels must be resolved before creating the collector")]
    UnresolvedEnvironmentLabels,
}

pub(super) type Result<T> = std::result::Result<T, PyroscopeError>;
