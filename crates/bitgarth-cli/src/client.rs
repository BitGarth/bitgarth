use std::collections::BTreeMap;
use std::fmt;
use std::io::Read as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use reqwest::blocking::Response;
use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use url::Url;
use zeroize::Zeroizing;

use crate::profiles::{ProfileError, SecretClientKey, canonicalize_origin};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSACTIONS_TIMEOUT: Duration = Duration::from_secs(300);
const TRANSACTIONS_BODY_LIMIT: usize = 64 * 1024 * 1024;
const PAIRING_BODY_LIMIT: usize = 64 * 1024;
pub(crate) const RESPONSE_BODY_LIMIT: usize = 8 * 1024 * 1024;
const MINIMUM_POLL_DELAY: Duration = Duration::from_secs(5);
const VERIFIER_DOMAIN: &[u8] = b"bitgarth-client-key-verifier-v1\0";

pub(crate) struct ServerOrigin {
    url: Url,
    allow_insecure_http: bool,
}

impl ServerOrigin {
    pub(crate) fn parse(input: &str, allow_insecure_http: bool) -> Result<Self, ClientError> {
        let url = canonicalize_origin(input).map_err(ClientError::Profile)?;
        match (url.scheme(), allow_insecure_http) {
            ("https", false) | ("http", true) => Ok(Self {
                url,
                allow_insecure_http,
            }),
            ("http", false) => Err(ClientError::InvalidOrigin(
                "HTTP requires --allow-insecure-http for this exact origin",
            )),
            ("https", true) => Err(ClientError::InvalidOrigin(
                "--allow-insecure-http is only valid with an HTTP origin",
            )),
            _ => Err(ClientError::InvalidOrigin("unsupported server origin")),
        }
    }

    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    pub(crate) fn allows_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, ClientError> {
        let mut url = self.url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|()| ClientError::InvalidOrigin("server origin cannot be a base URL"))?;
            path.clear();
            path.extend(segments);
        }
        Ok(url)
    }
}

pub(crate) struct BitGarthClient {
    origin: ServerOrigin,
    client: reqwest::blocking::Client,
}

impl BitGarthClient {
    pub(crate) fn new(origin: ServerOrigin) -> Result<Self, ClientError> {
        Self::build(origin, None)
    }

    pub(crate) fn origin(&self) -> &Url {
        self.origin.url()
    }

    fn build(
        origin: ServerOrigin,
        test_root: Option<reqwest::Certificate>,
    ) -> Result<Self, ClientError> {
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if origin.allows_insecure_http() {
            builder = builder.no_proxy();
        }
        if let Some(root) = test_root {
            builder = builder.tls_certs_only([root]);
        }
        let client = builder
            .build()
            .map_err(|_| ClientError::Transport(origin.url().to_string()))?;
        Ok(Self { origin, client })
    }

    #[cfg(test)]
    fn with_test_root(origin: ServerOrigin, certificate_der: &[u8]) -> Result<Self, ClientError> {
        let certificate = reqwest::Certificate::from_der(certificate_der)
            .map_err(|_| ClientError::InvalidResponse("invalid test certificate"))?;
        Self::build(origin, Some(certificate))
    }

    pub(crate) fn start_pairing(
        &self,
        profile_name: &str,
        verifier: &str,
        permission: &str,
    ) -> Result<PairingStartResponse, ClientError> {
        let url = self.origin.endpoint(&["api", "v1", "pairings"])?;
        let request = PairingStartRequest {
            client_name: profile_name,
            key_verifier: verifier,
            permissions: [permission],
        };
        let response = self
            .client
            .post(url)
            .json(&request)
            .send()
            .map_err(|_| ClientError::Transport(self.origin.url().to_string()))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(ClientError::PairingUnsupported(
                self.origin.url().to_string(),
            ));
        }
        decode_success(response, PAIRING_BODY_LIMIT, self.origin.url())
    }

    pub(crate) fn claim_pairing(
        &self,
        pairing_id: &str,
        client_key: &SecretClientKey,
        permission: &str,
    ) -> Result<PairingClaim, ClientError> {
        let url = self
            .origin
            .endpoint(&["api", "v1", "pairings", pairing_id, "claim"])?;
        let header = authorization_header(client_key)?;
        let response = self
            .client
            .post(url)
            .header(AUTHORIZATION, header)
            .send()
            .map_err(|_| ClientError::Transport(self.origin.url().to_string()))?;
        let retry_after = parse_retry_after(response.headers().get(RETRY_AFTER), Timestamp::now());
        let status = response.status();
        let claim: PairingClaimResponse =
            decode_success(response, PAIRING_BODY_LIMIT, self.origin.url())?;
        match (status, claim) {
            (StatusCode::ACCEPTED, PairingClaimResponse::Pending) => Ok(PairingClaim::Pending {
                retry_after: retry_after.max(MINIMUM_POLL_DELAY),
            }),
            (
                StatusCode::OK,
                PairingClaimResponse::Active {
                    remote_user_id,
                    permissions,
                },
            ) if !remote_user_id.is_empty() && permissions.as_slice() == [permission] => {
                Ok(PairingClaim::Active { remote_user_id })
            }
            _ => Err(ClientError::InvalidResponse(
                "incompatible pairing claim response",
            )),
        }
    }

    /// Send an authenticated `/api/v1` request and decode the JSON reply.
    /// `path` is relative to `/api/v1/` and its segments are percent-encoded.
    pub(crate) fn request(
        &self,
        client_key: &SecretClientKey,
        method: Method,
        path: &[&str],
        query: &[(&str, String)],
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, ClientError> {
        let mut segments = vec!["api", "v1"];
        segments.extend_from_slice(path);
        let mut url = self.origin.endpoint(&segments)?;
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|(name, value)| (*name, value.as_str())));
        }
        let transactions = method == Method::POST && path == ["exports", "transactions"];
        let mut request = self
            .client
            .request(method, url)
            .header(AUTHORIZATION, authorization_header(client_key)?);
        if transactions {
            request = request.timeout(TRANSACTIONS_TIMEOUT);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .map_err(|_| ClientError::Transport(self.origin.url().to_string()))?;
        // A wallet archive contains up to 10 MiB before base64 and summary fields.
        let limit = if transactions {
            TRANSACTIONS_BODY_LIMIT
        } else if path == ["exports", "wallet-data"] {
            14 * 1024 * 1024
        } else {
            RESPONSE_BODY_LIMIT
        };
        match decode_success(response, limit, self.origin.url()) {
            Err(ClientError::ResponseTooLarge(_)) if transactions => Err(
                ClientError::InvalidResponse("Export too large. Choose a shorter period."),
            ),
            result => result,
        }
    }
}

fn authorization_header(client_key: &SecretClientKey) -> Result<HeaderValue, ClientError> {
    let mut authorization = Zeroizing::new(String::with_capacity(7 + client_key.as_str().len()));
    authorization.push_str("Bearer ");
    authorization.push_str(client_key.as_str());
    let mut header = HeaderValue::from_str(authorization.as_str())
        .map_err(|_| ClientError::InvalidResponse("invalid Client Key header"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub(crate) fn generate_client_key() -> Result<Zeroizing<[u8; 32]>, ClientError> {
    let mut key = Zeroizing::new([0_u8; 32]);
    getrandom::fill(key.as_mut()).map_err(|_| ClientError::RandomnessUnavailable)?;
    Ok(key)
}

pub(crate) fn key_verifier(key: &[u8; 32]) -> Zeroizing<String> {
    let mut hasher = Sha256::new();
    hasher.update(VERIFIER_DOMAIN);
    hasher.update(key);
    let digest = Zeroizing::new(<[u8; 32]>::from(hasher.finalize()));
    Zeroizing::new(URL_SAFE_NO_PAD.encode(digest.as_slice()))
}

#[derive(Serialize)]
struct PairingStartRequest<'a> {
    client_name: &'a str,
    key_verifier: &'a str,
    permissions: [&'a str; 1],
}

#[derive(Deserialize)]
pub(crate) struct PairingStartResponse {
    pub(crate) pairing_id: String,
    pub(crate) code: String,
    pub(crate) approval_url: String,
    pub(crate) expires_at: String,
}

impl PairingStartResponse {
    pub(crate) fn validate(&self, expected: &Url) -> Result<(Timestamp, Url), ClientError> {
        let pairing_id = URL_SAFE_NO_PAD
            .decode(&self.pairing_id)
            .map_err(|_| ClientError::InvalidResponse("invalid pairing ID"))?;
        if pairing_id.len() != 32 || URL_SAFE_NO_PAD.encode(pairing_id) != self.pairing_id {
            return Err(ClientError::InvalidResponse("invalid pairing ID"));
        }
        let valid_code = self.code.len() == 9
            && self.code.as_bytes().get(4) == Some(&b'-')
            && self.code.chars().enumerate().all(|(index, character)| {
                index == 4 || "0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(character)
            });
        if !valid_code {
            return Err(ClientError::InvalidResponse("invalid pairing code"));
        }
        let expires_at = self
            .expires_at
            .parse::<Timestamp>()
            .map_err(|_| ClientError::InvalidResponse("invalid pairing expiry"))?;

        let approval = Url::parse(&self.approval_url)
            .map_err(|_| ClientError::InvalidResponse("invalid pairing approval URL"))?;
        if !approval.username().is_empty() || approval.password().is_some() {
            return Err(ClientError::InvalidResponse("invalid pairing approval URL"));
        }
        if approval.scheme() != expected.scheme()
            || approval.host_str() != expected.host_str()
            || approval.port_or_known_default() != expected.port_or_known_default()
        {
            return Err(ClientError::ApprovalOriginMismatch {
                expected: expected.origin().ascii_serialization(),
                returned: approval.origin().ascii_serialization(),
            });
        }
        let matching_codes = approval
            .query_pairs()
            .filter(|(name, value)| name == "code" && value.as_ref() == self.code.as_str())
            .count();
        if approval.path() != "/pair" || matching_codes != 1 {
            return Err(ClientError::InvalidResponse("invalid pairing approval URL"));
        }
        Ok((expires_at, approval))
    }
}

pub(crate) enum PairingClaim {
    Pending { retry_after: Duration },
    Active { remote_user_id: String },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PairingClaimResponse {
    Pending,
    Active {
        remote_user_id: String,
        permissions: Vec<String>,
    },
}

#[derive(Deserialize)]
pub(crate) struct PublicErrorEnvelope {
    code: String,
    message: String,
    #[serde(default)]
    field_errors: Option<BTreeMap<String, Vec<String>>>,
}

impl PublicErrorEnvelope {
    fn is_safe(&self) -> bool {
        !self.code.is_empty()
            && self.code.len() <= 64
            && self
                .code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            && !self.message.is_empty()
            && self.message.len() <= 1024
            && !self.message.chars().any(char::is_control)
    }

    /// Field-level validation messages, such as `label: must not be empty`.
    pub(crate) fn field_messages(&self) -> Vec<String> {
        self.field_errors
            .iter()
            .flatten()
            .flat_map(|(field, messages)| {
                messages
                    .iter()
                    .filter(|message| !message.chars().any(char::is_control))
                    .map(move |message| format!("{field}: {message}"))
            })
            .collect()
    }
}

fn decode_success<T: DeserializeOwned>(
    response: Response,
    limit: usize,
    origin: &Url,
) -> Result<T, ClientError> {
    let status = response.status();
    let bytes = read_limited(response, limit, origin)?;
    if !status.is_success() {
        let public = serde_json::from_slice::<PublicErrorEnvelope>(&bytes)
            .ok()
            .filter(PublicErrorEnvelope::is_safe);
        if status == StatusCode::UNAUTHORIZED {
            return Err(ClientError::Unauthorized);
        }
        return Err(ClientError::Http {
            origin: origin.to_string(),
            status,
            public,
        });
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ClientError::InvalidResponse("invalid server response"))
}

fn read_limited(
    mut response: Response,
    limit: usize,
    origin: &Url,
) -> Result<Vec<u8>, ClientError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ClientError::ResponseTooLarge(origin.to_string()));
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ClientError::Transport(origin.to_string()))?;
    if bytes.len() > limit {
        return Err(ClientError::ResponseTooLarge(origin.to_string()));
    }
    Ok(bytes)
}

fn parse_retry_after(value: Option<&HeaderValue>, now: Timestamp) -> Duration {
    let Some(value) = value.and_then(|value| value.to_str().ok()) else {
        return MINIMUM_POLL_DELAY;
    };
    if let Ok(seconds) = value.parse::<u64>() {
        return Duration::from_secs(seconds);
    }
    jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(value)
        .ok()
        .and_then(|date| {
            let seconds = date.duration_since(now).as_secs();
            u64::try_from(seconds).ok()
        })
        .map(Duration::from_secs)
        .unwrap_or(MINIMUM_POLL_DELAY)
}

impl ClientError {
    /// HTTP status of a server-side rejection, if this was one.
    pub(crate) fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(status.as_u16()),
            Self::Unauthorized => Some(401),
            _ => None,
        }
    }

    pub(crate) fn field_messages(&self) -> Vec<String> {
        match self {
            Self::Http {
                public: Some(public),
                ..
            } => public.field_messages(),
            _ => Vec::new(),
        }
    }
}

pub(crate) enum ClientError {
    Profile(ProfileError),
    InvalidOrigin(&'static str),
    Transport(String),
    Http {
        origin: String,
        status: StatusCode,
        public: Option<PublicErrorEnvelope>,
    },
    PairingUnsupported(String),
    ResponseTooLarge(String),
    InvalidResponse(&'static str),
    ApprovalOriginMismatch {
        expected: String,
        returned: String,
    },
    RandomnessUnavailable,
    Unauthorized,
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(error) => write!(formatter, "{error}"),
            Self::InvalidOrigin(message) | Self::InvalidResponse(message) => {
                formatter.write_str(message)
            }
            Self::ApprovalOriginMismatch { expected, returned } => write!(
                formatter,
                "Pairing stopped: you connected to {expected}, but the server asked you to approve pairing at {returned}. BitGarth will not open an approval link at a different address or security level. If you entered the correct BitGarth URL, this is a server configuration problem."
            ),
            Self::Transport(origin) => write!(formatter, "request to {origin} failed"),
            Self::Http {
                origin,
                status,
                public,
            } => match public {
                Some(public) => formatter.write_str(&public.message),
                None if status.is_redirection() => write!(
                    formatter,
                    "{origin} redirected the request (HTTP {status}), usually to a sign-in page. If a reverse proxy such as Umbrel's sits in front of BitGarth, let requests to /api/ through without its sign-in."
                ),
                None => write!(formatter, "request to {origin} failed with HTTP {status}"),
            },
            Self::PairingUnsupported(origin) => {
                write!(formatter, "server {origin} does not support CLI pairing")
            }
            Self::ResponseTooLarge(origin) => {
                write!(formatter, "response from {origin} exceeded the size limit")
            }
            Self::RandomnessUnavailable => formatter.write_str("OS randomness is unavailable"),
            Self::Unauthorized => formatter.write_str(
                "the server rejected this profile's Client Key; it was revoked, expired, or the account was deleted",
            ),
        }
    }
}

impl fmt::Debug for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for ClientError {}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use serde::Deserialize;

    const TEST_CERT_DER: &str = "MIIBvTCCAWOgAwIBAgIUdwz+Rwj2YxWVW/aPPEFcYEW/ncUwCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI2MDgwMTA4MzEzNloXDTM2MDcyOTA4MzEzNlowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEs+ZIKAZ3vPBs73cpIPUt6UO9G7z3Q+tJqP4ogo3OsLsGdekzxEYcbF0TzMq7Pp66n/Zb8OrS+FyMbHOih/F/HqOBkjCBjzAdBgNVHQ4EFgQUyJaPysVY9AKC3VXpJYapRH3VSwwwHwYDVR0jBBgwFoAUyJaPysVY9AKC3VXpJYapRH3VSwwwDAYDVR0TAQH/BAIwADAOBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMAoGCCqGSM49BAMCA0gAMEUCIHelae9oYQDnZzyMNNerOZPn1RVPUZ7FdxAqQoLg9dreAiEA9PhTsISw4hUZXNyQ+6AW0wzDJWxWzBIcsRm2hFfTJN0=";
    const TEST_KEY_DER: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgX0id8N+52fuXJD6O/Iv/9SGzvt7HDgSXiIHc37XTNV6hRANCAASz5kgoBne88Gzvdykg9S3pQ70bvPdD60mo/iiCjc6wuwZ16TPERhxsXRPMyrs+nrqf9lvw6tL4XIxsc6KH8X8e";

    use super::{
        BitGarthClient, ClientError, PairingClaim, ServerOrigin, key_verifier, parse_retry_after,
    };
    use crate::profiles::SecretClientKey;

    #[test]
    fn canonicalizes_scheme_host_and_effective_port() {
        let origin = ServerOrigin::parse("https://EXAMPLE.com:443", false);
        assert!(origin.is_ok());
        assert_eq!(
            origin.ok().map(|value| value.url().to_string()),
            Some("https://example.com/".to_owned())
        );
    }

    #[test]
    fn canonicalizes_browser_urls_and_rejects_invalid_origins_or_implicit_http_trust() {
        for input in [
            "https://example.com/path",
            "https://example.com/?query=yes",
            "https://example.com/#fragment",
        ] {
            assert_eq!(
                ServerOrigin::parse(input, false)
                    .ok()
                    .map(|origin| origin.url().to_string()),
                Some("https://example.com/".to_owned())
            );
        }

        for input in [
            "https://user@example.com/",
            "https:///missing-host",
            "ftp://example.com/",
        ] {
            assert!(
                ServerOrigin::parse(input, false).is_err(),
                "accepted {input}"
            );
        }
        assert!(ServerOrigin::parse("http://127.0.0.1/", false).is_err());
        assert!(ServerOrigin::parse("http://192.168.1.4/", false).is_err());
        assert!(ServerOrigin::parse("http://100.64.0.1/", false).is_err());
        assert!(ServerOrigin::parse("http://127.0.0.1/", true).is_ok());
        assert!(ServerOrigin::parse("https://example.com/", true).is_err());
    }

    #[test]
    fn key_and_verifier_match_shared_fixture() {
        #[derive(Deserialize)]
        struct Fixture {
            client_key: String,
            key_verifier: String,
        }

        let fixture: Result<Fixture, _> = serde_json::from_str(include_str!(
            "../../../tests/fixtures/client_api/client-key.json"
        ));
        assert!(fixture.is_ok());
        let Ok(fixture) = fixture else {
            return;
        };
        let bytes = std::array::from_fn(|index| index as u8);
        let key = SecretClientKey::from_bytes(&bytes);
        assert_eq!(key.as_str(), fixture.client_key);
        assert_eq!(key_verifier(&bytes).as_str(), fixture.key_verifier);
    }

    #[test]
    fn start_and_claim_match_shared_fixtures() {
        let start_fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/client_api/pairing-start.json"
        ))
        .unwrap_or(serde_json::Value::Null);
        let claim_fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/client_api/pairing-claim.json"
        ))
        .unwrap_or(serde_json::Value::Null);
        assert_ne!(start_fixture, serde_json::Value::Null);
        assert_ne!(claim_fixture, serde_json::Value::Null);

        let request = super::PairingStartRequest {
            client_name: "business",
            key_verifier: "geFJOqW5wsUi7LidS2OuPuOOylI2EV4fFLr5Rmaos_k",
            permissions: ["balances_read"],
        };
        assert_eq!(
            serde_json::to_value(request).ok(),
            Some(start_fixture["request"].clone())
        );
        let start: Result<super::PairingStartResponse, _> =
            serde_json::from_value(start_fixture["response"].clone());
        assert!(start.is_ok());
        let pending: Result<super::PairingClaimResponse, _> =
            serde_json::from_value(claim_fixture["pending_response"].clone());
        let active: Result<super::PairingClaimResponse, _> =
            serde_json::from_value(claim_fixture["active_response"].clone());
        assert!(matches!(pending, Ok(super::PairingClaimResponse::Pending)));
        assert!(matches!(
            active,
            Ok(super::PairingClaimResponse::Active { .. })
        ));
    }

    #[test]
    fn redirect_is_returned_without_following() {
        let (origin, requests, handle) = http_server([
            "HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\n\r\n".to_owned(),
        ]);
        let origin = ServerOrigin::parse(&origin, true);
        assert!(origin.is_ok());
        let Ok(origin) = origin else { return };
        let client = BitGarthClient::new(origin);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let result = client.start_pairing(
            "profile",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "full",
        );
        assert!(matches!(result, Err(ClientError::Http { status, .. }) if status.as_u16() == 302));
        assert!(handle.join().is_ok());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn claim_attaches_key_and_honors_longer_retry_after() {
        let body = r#"{"status":"pending"}"#;
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nRetry-After: 17\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );
        let (origin, _, handle) = http_server([response]);
        let origin = ServerOrigin::parse(&origin, true);
        assert!(origin.is_ok());
        let Ok(origin) = origin else { return };
        let client = BitGarthClient::new(origin);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let key = SecretClientKey::from_bytes(&[0; 32]);
        let claim =
            client.claim_pairing("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE", &key, "full");
        assert!(
            matches!(claim, Ok(PairingClaim::Pending { retry_after }) if retry_after.as_secs() == 17)
        );
        assert!(handle.join().is_ok());
    }

    #[test]
    fn retry_after_never_accelerates_polling() {
        let short = reqwest::header::HeaderValue::from_static("1");
        assert_eq!(
            parse_retry_after(Some(&short), jiff::Timestamp::now()).max(super::MINIMUM_POLL_DELAY),
            std::time::Duration::from_secs(5)
        );

        let now = "2026-08-01T08:00:00Z".parse::<jiff::Timestamp>();
        assert!(now.is_ok());
        let Ok(now) = now else { return };
        let later = reqwest::header::HeaderValue::from_static("Sat, 01 Aug 2026 08:00:19 GMT");
        assert_eq!(parse_retry_after(Some(&later), now).as_secs(), 19);
    }

    #[test]
    fn approval_url_must_keep_the_configured_origin() {
        let response = super::PairingStartResponse {
            pairing_id: "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE".to_owned(),
            code: "1111-1111".to_owned(),
            approval_url: "https://other.example:8443/pair?code=1111-1111".to_owned(),
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
        };
        let expected = url::Url::parse("https://example.com/");
        assert!(expected.is_ok());
        let Ok(expected) = expected else { return };
        let result = response.validate(&expected);
        assert!(result.is_err());
        let Err(error) = result else { return };
        assert_eq!(
            error.to_string(),
            "Pairing stopped: you connected to https://example.com, but the server asked you to approve pairing at https://other.example:8443. BitGarth will not open an approval link at a different address or security level. If you entered the correct BitGarth URL, this is a server configuration problem."
        );
    }

    #[test]
    fn start_404_has_pairing_specific_guidance() {
        let (origin, _, server) =
            http_server(["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned()]);
        let parsed = ServerOrigin::parse(&origin, true);
        assert!(parsed.is_ok());
        let Ok(parsed) = parsed else { return };
        let client = BitGarthClient::new(parsed);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let result = client.start_pairing(
            "profile",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "full",
        );
        assert!(matches!(result, Err(ClientError::PairingUnsupported(_))));
        assert!(server.join().is_ok());
    }

    #[test]
    fn test_root_constructor_rejects_invalid_certificate() {
        let origin = ServerOrigin::parse("https://localhost/", false);
        assert!(origin.is_ok());
        let Ok(origin) = origin else { return };
        assert!(BitGarthClient::with_test_root(origin, b"not a certificate").is_err());
    }

    #[test]
    fn trusted_https_works_and_default_roots_reject_test_certificate() {
        let body = r#"{"pairing_id":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE","code":"1111-1111","approval_url":"https://localhost/pair?code=1111-1111","expires_at":"2030-01-01T00:00:00Z"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );
        let (origin, certificate, trusted_server) = tls_server(response.clone());
        let parsed = ServerOrigin::parse(&origin, false);
        assert!(parsed.is_ok());
        let Ok(parsed) = parsed else { return };
        let client = BitGarthClient::with_test_root(parsed, &certificate);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let started = client.start_pairing(
            "profile",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "full",
        );
        assert!(
            started.is_ok(),
            "{}",
            started
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default()
        );
        assert!(trusted_server.join().is_ok());

        let (origin, _, untrusted_server) = tls_server(response);
        let parsed = ServerOrigin::parse(&origin, false);
        assert!(parsed.is_ok());
        let Ok(parsed) = parsed else { return };
        let client = BitGarthClient::new(parsed);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let failure = client.start_pairing(
            "profile",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "full",
        );
        assert!(matches!(failure, Err(ClientError::Transport(_))));
        assert!(untrusted_server.join().is_ok());
    }

    #[test]
    fn https_to_http_redirect_is_not_followed() {
        let response =
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/unsafe\r\nContent-Length: 0\r\n\r\n"
                .to_owned();
        let (origin, certificate, server) = tls_server(response);
        let parsed = ServerOrigin::parse(&origin, false);
        assert!(parsed.is_ok());
        let Ok(parsed) = parsed else { return };
        let client = BitGarthClient::with_test_root(parsed, &certificate);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let result = client.start_pairing(
            "profile",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "full",
        );
        assert!(
            matches!(&result, Err(ClientError::Http { status, .. }) if status.as_u16() == 302),
            "{}",
            result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default()
        );
        assert!(server.join().is_ok());
    }

    #[test]
    fn diagnostics_exclude_credentials_verifier_and_raw_body() {
        let body = "not-json Authorization raw-private-body";
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (origin, _, server) = http_server([response]);
        let parsed = ServerOrigin::parse(&origin, true);
        assert!(parsed.is_ok());
        let Ok(parsed) = parsed else { return };
        let client = BitGarthClient::new(parsed);
        assert!(client.is_ok());
        let Ok(client) = client else { return };
        let key = SecretClientKey::from_bytes(&[0; 32]);
        let result = client.claim_pairing("pairing", &key, "full");
        assert!(result.is_err());
        let Err(error) = result else { return };
        let diagnostic = error.to_string();
        assert!(!diagnostic.contains(key.as_str()));
        assert!(!diagnostic.contains("Authorization"));
        assert!(!diagnostic.contains("raw-private-body"));
        assert!(server.join().is_ok());
    }

    #[test]
    fn request_sends_key_path_query_and_body_and_decodes_json() {
        let body = r#"{"ok":true}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );
        let (origin, _, server) = http_server([response]);
        let Ok(parsed) = ServerOrigin::parse(&origin, true) else {
            return;
        };
        let Ok(client) = BitGarthClient::new(parsed) else {
            return;
        };
        let key = SecretClientKey::from_bytes(&[0; 32]);
        let result = client.request(
            &key,
            reqwest::Method::PATCH,
            &["wallets", "a b"],
            &[("from", "2026-01-01".to_owned())],
            Some(&serde_json::json!({"label": "Cold"})),
        );
        assert_eq!(result.ok(), Some(serde_json::json!({"ok": true})));
        assert!(server.join().is_ok());
    }

    #[test]
    fn request_errors_surface_safe_server_messages_but_never_raw_bodies() {
        let validation = r#"{"code":"validation","message":"Validation error","field_errors":{"label":["Label is required"]}}"#;
        for (status, body, expected, hidden) in [
            (
                401,
                "Authorization secret-private-response",
                "rejected this profile's Client Key",
                "secret-private-response",
            ),
            (
                403,
                r#"{"code":"forbidden","message":"This paired client does not have full permission."}"#,
                "does not have full permission",
                "Authorization",
            ),
            (422, validation, "Validation error", "Authorization"),
            (
                302,
                "raw-private-body",
                "redirected the request (HTTP 302 Found), usually to a sign-in page",
                "raw-private-body",
            ),
            (
                500,
                "raw-private-body",
                "failed with HTTP 500",
                "raw-private-body",
            ),
        ] {
            let response = format!(
                "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let (origin, _, server) = http_server([response]);
            let Ok(parsed) = ServerOrigin::parse(&origin, true) else {
                continue;
            };
            let Ok(client) = BitGarthClient::new(parsed) else {
                continue;
            };
            let key = SecretClientKey::from_bytes(&[0; 32]);
            let result = client.request(&key, reqwest::Method::GET, &["me"], &[], None);
            let Err(error) = result else {
                continue;
            };
            let diagnostic = error.to_string();
            assert!(diagnostic.contains(expected), "{diagnostic}");
            assert!(!diagnostic.contains(hidden));
            assert!(!diagnostic.contains(key.as_str()));
            if status == 422 {
                assert!(matches!(
                    &error,
                    ClientError::Http { public: Some(public), .. }
                        if public.field_messages() == ["label: Label is required"]
                ));
            }
            assert!(server.join().is_ok());
        }
    }

    #[test]
    fn transactions_response_limits() -> Result<(), Box<dyn std::error::Error>> {
        use reqwest::Method;
        let key = SecretClientKey::from_bytes(&[0; 32]);
        for (method, endpoint, mib) in [
            (Method::POST, "transactions", 64),
            (Method::GET, "transactions", 8),
            (Method::POST, "wallet-data", 14),
        ] {
            for extra in [0, 1] {
                let length = mib * 1024 * 1024 + extra;
                let (origin, _, server) = http_server([format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n"
                )]);
                let client = BitGarthClient::new(ServerOrigin::parse(&origin, true)?)?;
                let result =
                    client.request(&key, method.clone(), &["exports", endpoint], &[], None);
                assert!(server.join().is_ok());
                if extra == 0 {
                    // Header is acceptable but the download is truncated.
                    assert!(matches!(result, Err(ClientError::Transport(_))));
                } else if method == Method::POST && endpoint == "transactions" {
                    assert_eq!(
                        result.err().map(|e| e.to_string()).as_deref(),
                        Some("Export too large. Choose a shorter period.")
                    );
                } else {
                    assert!(matches!(result, Err(ClientError::ResponseTooLarge(_))));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn responses_are_bounded_to_eight_mebibytes() {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            super::RESPONSE_BODY_LIMIT + 1
        );
        let (origin, _, server) = http_server([response]);
        let Ok(parsed) = ServerOrigin::parse(&origin, true) else {
            return;
        };
        let Ok(client) = BitGarthClient::new(parsed) else {
            return;
        };
        let key = SecretClientKey::from_bytes(&[0; 32]);
        assert!(matches!(
            client.request(&key, reqwest::Method::GET, &["wallets"], &[], None),
            Err(ClientError::ResponseTooLarge(_))
        ));
        assert!(server.join().is_ok());
    }

    fn http_server<const N: usize>(
        responses: [String; N],
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0");
        assert!(listener.is_ok());
        let Ok(listener) = listener else {
            std::process::abort();
        };
        let address = listener.local_addr();
        assert!(address.is_ok());
        let address = match address {
            Ok(address) => address,
            Err(_) => std::process::abort(),
        };
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request_count = std::sync::Arc::clone(&requests);
        let handle = thread::spawn(move || {
            for response in responses {
                let accepted = listener.accept();
                assert!(accepted.is_ok());
                let Ok((mut stream, _)) = accepted else {
                    return;
                };
                let mut request = [0_u8; 4096];
                assert!(stream.read(&mut request).is_ok());
                request_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(stream.write_all(response.as_bytes()).is_ok());
            }
        });
        (format!("http://{address}/"), requests, handle)
    }

    fn tls_server(response: String) -> (String, Vec<u8>, thread::JoinHandle<()>) {
        use base64::Engine as _;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let certificate = base64::engine::general_purpose::STANDARD.decode(TEST_CERT_DER);
        let key = base64::engine::general_purpose::STANDARD.decode(TEST_KEY_DER);
        assert!(certificate.is_ok());
        assert!(key.is_ok());
        let Ok(certificate) = certificate else {
            std::process::abort();
        };
        let Ok(key) = key else {
            std::process::abort();
        };
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let config = rustls::ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .and_then(|builder| {
                builder.with_no_client_auth().with_single_cert(
                    vec![CertificateDer::from(certificate.clone())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
                )
            });
        assert!(config.is_ok());
        let Ok(config) = config else {
            std::process::abort();
        };
        let listener = TcpListener::bind("127.0.0.1:0");
        assert!(listener.is_ok());
        let Ok(listener) = listener else {
            std::process::abort();
        };
        let address = listener.local_addr();
        assert!(address.is_ok());
        let address = match address {
            Ok(address) => address,
            Err(_) => std::process::abort(),
        };
        let handle = thread::spawn(move || {
            let accepted = listener.accept();
            assert!(accepted.is_ok());
            let Ok((stream, _)) = accepted else { return };
            let connection = rustls::ServerConnection::new(std::sync::Arc::new(config));
            assert!(connection.is_ok());
            let Ok(connection) = connection else { return };
            let mut tls = rustls::StreamOwned::new(connection, stream);
            let mut request = [0_u8; 4096];
            if tls.read(&mut request).is_ok() {
                let _ = tls.write_all(response.as_bytes());
                let _ = tls.flush();
            }
        });
        (
            format!("https://localhost:{}/", address.port()),
            certificate,
            handle,
        )
    }
}
