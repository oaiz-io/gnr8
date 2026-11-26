//! The errors an operation returns.

use std::fmt;
use std::sync::Arc;

/// An error preparing, sending, or reading the result of a call.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The API answered with a status the operation does not accept.
    Api(ApiError),
    /// The transport returned no response.
    Transport(TransportError),
    /// The response body is not what the operation returns: malformed JSON, or text that is not
    /// UTF-8.
    Decode(DecodeError),
    /// The request could not be encoded.
    Encode(EncodeError),
    /// The client has no credential the operation accepts.
    Auth(AuthConfigurationError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
            Self::Decode(error) => error.fmt(f),
            Self::Encode(error) => error.fmt(f),
            Self::Auth(error) => error.fmt(f),
        }
    }
}

/// `Display` prints the inner error, so the chain goes on from the inner error's own source: a
/// reporter that walks it prints each message once.
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(error) => std::error::Error::source(error),
            Self::Transport(error) => std::error::Error::source(error),
            Self::Decode(error) => std::error::Error::source(error),
            Self::Encode(error) => std::error::Error::source(error),
            Self::Auth(error) => std::error::Error::source(error),
        }
    }
}

/// A response with a status the operation does not accept, as the API sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ApiError {
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }

    /// The first value of the header `name`, matched case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The `X-Request-ID` response header.
    pub fn request_id(&self) -> Option<&str> {
        self.header("X-Request-ID")
    }

    /// The body as JSON, when it is JSON.
    pub fn json_body(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// The body decoded as `T`, such as the error model the operation declares for the status.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] when the body is not a JSON `T`.
    pub fn decode<T: serde::de::DeserializeOwned>(&self) -> Result<T, DecodeError> {
        serde_json::from_slice(&self.body).map_err(|error| DecodeError::new(error.to_string()))
    }

    /// The body's string field `message`.
    pub fn message(&self) -> Option<String> {
        self.string_field("message")
    }

    /// The body's string field `slug`.
    pub fn slug(&self) -> Option<String> {
        self.string_field("slug")
    }

    /// The strings of the body's array field `hints`.
    pub fn hints(&self) -> Vec<String> {
        self.json_body()
            .and_then(|body| {
                body.get("hints")
                    .and_then(|hints| hints.as_array().cloned())
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|hint| hint.as_str().map(str::to_owned))
            .collect()
    }

    fn string_field(&self, name: &str) -> Option<String> {
        self.json_body().and_then(|body| {
            body.get(name)
                .and_then(|value| value.as_str().map(str::to_owned))
        })
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the API answered with status {}", self.status)?;
        if let Some(message) = self.message() {
            write!(f, ": {message}")?;
        }
        if let Some(slug) = self.slug() {
            write!(f, " ({slug})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

/// The transport returned no response, and the error that stopped it when the transport kept one.
///
/// It is not `PartialEq`: two causes of any error type have no equality to compare. Match on
/// [`Error::Transport`], and read the cause through [`std::error::Error::source`].
#[derive(Debug, Clone)]
pub struct TransportError {
    message: String,
    source: Option<Arc<dyn std::error::Error + Send + Sync + 'static>>,
}

impl TransportError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    /// A transport error caused by `source`, such as an `io::Error` or an HTTP client's error.
    /// `message` says what failed; `source()` returns the cause, and `Display` prints `message`
    /// alone.
    pub fn with_source(
        message: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            message: message.into(),
            source: Some(Arc::new(source)),
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// A request that could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError {
    message: String,
}

impl EncodeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the request could not be encoded: {}", self.message)
    }
}

impl std::error::Error for EncodeError {}

/// A response body that is not what the operation returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    message: String,
}

impl DecodeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the response could not be decoded: {}", self.message)
    }
}

impl std::error::Error for DecodeError {}

/// The client has no credential the operation accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfigurationError {
    /// The operation that was not sent.
    pub operation_id: String,
}

impl fmt::Display for AuthConfigurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "no configured credentials satisfy operation {}",
            self.operation_id
        )
    }
}

impl std::error::Error for AuthConfigurationError {}
