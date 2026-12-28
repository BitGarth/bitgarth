//! CoinGecko HTTP client.
//!
//! Thin wrapper around `TracedBlockingClient` that builds URLs and decodes
//! responses for the CoinGecko REST API. Server-only.

use super::pacing::{KEYLESS_SCHEDULE, KeylessAccess};
use super::{
    CoinGeckoCredentialMode, CoingeckoCoinDetail, CoingeckoListCoin,
    CoingeckoMarketChartRangeResponse, SimplePriceResponse,
};
use crate::traces::client::{
    TracedBlockingClient, TransportErrorKind, TransportFailure, TransportFailureStage,
};
use std::time::Instant;
use url::Url;

const PUBLIC_BASE_URL: &str = "https://api.coingecko.com/api/v3/";
const PRO_BASE_URL: &str = "https://pro-api.coingecko.com/api/v3/";
const PRO_HEADER_NAME: &str = "x-cg-pro-api-key";
const FALLBACK_RETRY_SECS: i64 = 15 * 60;
const MAX_HISTORY_RETRY_SECS: i64 = 24 * 60 * 60;

#[cfg(feature = "dev-config")]
const COINGECKO_BASE_URL_ENV: &str = "BITGARTH_COINGECKO_BASE_URL";

/// Dev/test-only base URL override (e.g. the screenshot/e2e harness pointing at
/// a local mock CoinGecko). Gated behind `dev-config` so production builds never
/// read it. Mirrors `BITGARTH_CENTRAL_BASE_URL`.
#[cfg(feature = "dev-config")]
fn dev_base_url_override() -> Result<Option<Url>, CoingeckoError> {
    match std::env::var(COINGECKO_BASE_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => Url::parse(value.trim())
            .map(Some)
            .map_err(|err| CoingeckoError::Url(err.to_string())),
        _ => Ok(None),
    }
}

#[derive(Debug)]
pub(crate) enum CoingeckoError {
    Paced {
        retry_at: i64,
    },
    Cooldown {
        retry_at: i64,
    },
    ProviderCooldown {
        retry_at: i64,
    },
    ScheduleUnavailable,
    AccessRevoked,
    Url(String),
    Transport(TransportFailure),
    Decode(String),
    Api {
        status_code: u16,
        error_code: u32,
        error_message: String,
        retry_after: Option<String>,
    },
    UnexpectedResponse {
        status_code: u16,
        retry_after: Option<String>,
    },
}

impl std::fmt::Display for CoingeckoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(message) => write!(f, "coingecko url error: {message}"),
            Self::Transport(failure) => {
                write!(
                    f,
                    "coingecko transport error: {}",
                    failure.persistence_message()
                )
            }
            Self::Decode(message) => write!(f, "coingecko decode error: {message}"),
            Self::Cooldown { retry_at } | Self::ProviderCooldown { retry_at } => {
                write!(f, "CoinGecko cooldown until {retry_at} UTC (Unix seconds)")
            }
            Self::Paced { retry_at } => write!(
                f,
                "CoinGecko public request slot available at {retry_at} UTC (Unix seconds)"
            ),
            Self::ScheduleUnavailable => f.write_str("CoinGecko request schedule unavailable"),
            Self::AccessRevoked => f.write_str("CoinGecko price fetching disabled"),
            Self::Api {
                status_code,
                error_code,
                ..
            } => write!(
                f,
                "CoinGecko returned HTTP {status_code} (API code {error_code})"
            ),
            Self::UnexpectedResponse { status_code, .. } => {
                write!(f, "CoinGecko returned HTTP {status_code}")
            }
        }
    }
}

impl std::error::Error for CoingeckoError {}

impl CoingeckoError {
    pub(crate) fn from_http_response(
        status_code: u16,
        headers: reqwest::header::HeaderMap,
        body: String,
    ) -> Self {
        use super::CoingeckoApiErrorEnvelope::{Direct, Nested};

        let retry_after = headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if let Ok(Direct(api_error) | Nested { error: api_error }) = serde_json::from_str(&body) {
            Self::Api {
                status_code,
                error_code: api_error.status.error_code,
                error_message: api_error.status.error_message,
                retry_after,
            }
        } else {
            Self::UnexpectedResponse {
                status_code,
                retry_after,
            }
        }
    }

    fn keyless_cooldown(
        status: u16,
        header: Option<&str>,
        now: jiff::Timestamp,
    ) -> Option<(i64, &'static str)> {
        Self::parse_retry_after(status, header, now)
            .map(|deadline| (deadline, "retry_after"))
            .or_else(|| {
                (status == 429).then(|| (now.as_second() + FALLBACK_RETRY_SECS, "fallback"))
            })
    }

    pub(crate) fn explicit_history_retry_at(&self, now: jiff::Timestamp) -> Option<i64> {
        let (status, header) = match self {
            Self::Api {
                status_code,
                retry_after,
                ..
            }
            | Self::UnexpectedResponse {
                status_code,
                retry_after,
            } => (*status_code, retry_after.as_deref()),
            Self::Cooldown { retry_at } | Self::ProviderCooldown { retry_at } => {
                return Some(*retry_at);
            }
            _ => return None,
        };
        Self::parse_retry_after(status, header, now)
    }

    fn parse_retry_after(status: u16, header: Option<&str>, now: jiff::Timestamp) -> Option<i64> {
        if !matches!(status, 429 | 503) {
            return None;
        }
        let value = header?.trim();
        let earliest = now.as_second() + 1;
        if let Ok(seconds) = value.parse::<u64>() {
            // Round the relative deadline up when persisting whole seconds.
            let receipt_ceiling = now.as_second() + i64::from(now.subsec_nanosecond() != 0);
            let delay = seconds.min(MAX_HISTORY_RETRY_SECS as u64) as i64;
            return Some((receipt_ceiling + delay).max(earliest));
        }
        let absolute = jiff::fmt::rfc2822::DateTimeParser::new()
            .parse_timestamp(value)
            .ok()?
            .as_second();
        Some(absolute.clamp(earliest, now.as_second() + MAX_HISTORY_RETRY_SECS))
    }

    pub(crate) fn is_history_limit(&self) -> bool {
        matches!(
            self,
            CoingeckoError::Api {
                error_code: 10012,
                ..
            }
        )
    }

    /// A daily sample starts at midnight UTC. Keep the exact cutoff instant eligible.
    pub(crate) fn public_history_unavailable_through(
        &self,
        requested_at: jiff::Timestamp,
    ) -> Option<jiff::civil::Date> {
        const PUBLIC_WINDOW: &str =
            "Public API users are limited to querying historical data within the past 365 days.";
        match self {
            Self::Api {
                error_code: 10012,
                error_message,
                ..
            } if error_message.contains(PUBLIC_WINDOW) => {
                let cutoff = requested_at - jiff::SignedDuration::from_hours(24 * 365);
                Some(
                    (cutoff - jiff::SignedDuration::from_secs(1))
                        .to_zoned(jiff::tz::TimeZone::UTC)
                        .date(),
                )
            }
            _ => None,
        }
    }

    pub(crate) fn is_rate_limited(&self) -> bool {
        matches!(
            self,
            CoingeckoError::Api {
                status_code: 429,
                ..
            } | CoingeckoError::UnexpectedResponse {
                status_code: 429,
                ..
            }
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CoinGeckoRequestConfig {
    pub(crate) base_url: Url,
    pub(crate) header: Option<(String, String)>,
    pub(crate) license_scope: &'static str,
}

impl std::fmt::Debug for CoinGeckoRequestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header = self
            .header
            .as_ref()
            .map(|(name, _value)| (name.as_str(), "***REDACTED***"));
        f.debug_struct("CoinGeckoRequestConfig")
            .field("base_url", &self.base_url)
            .field("header", &header)
            .field("license_scope", &self.license_scope)
            .finish()
    }
}

impl CoinGeckoCredentialMode {
    pub(crate) fn request_config(&self) -> Result<CoinGeckoRequestConfig, CoingeckoError> {
        let config = match self {
            Self::PublicKeyless => CoinGeckoRequestConfig {
                base_url: Url::parse(PUBLIC_BASE_URL)
                    .map_err(|err| CoingeckoError::Url(err.to_string()))?,
                header: None,
                license_scope: "public_keyless",
            },
            Self::Pro { api_key } => CoinGeckoRequestConfig {
                base_url: Url::parse(PRO_BASE_URL)
                    .map_err(|err| CoingeckoError::Url(err.to_string()))?,
                header: Some((PRO_HEADER_NAME.to_string(), api_key.as_str().to_string())),
                license_scope: "coingecko_pro_key",
            },
        };
        #[cfg(feature = "dev-config")]
        let config = match dev_base_url_override()? {
            Some(base_url) => CoinGeckoRequestConfig { base_url, ..config },
            None => config,
        };
        Ok(config)
    }
}

pub(crate) struct CoingeckoClient {
    client: TracedBlockingClient,
    access: KeylessAccess,
    base_url: Url,
    header: Option<(String, String)>,
    license_scope: &'static str,
}

pub(super) fn simple_price_path(ids: &[&str], vs_currency: &str) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("ids", &ids.join(","));
    query.append_pair("vs_currencies", vs_currency);
    query.append_pair("include_last_updated_at", "false");
    format!("simple/price?{}", query.finish())
}

pub(super) fn coins_list_path(include_platform: bool) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair(
        "include_platform",
        if include_platform { "true" } else { "false" },
    );
    format!("coins/list?{}", query.finish())
}

pub(super) fn coin_detail_path(id: &str) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("localization", "false");
    query.append_pair("tickers", "false");
    query.append_pair("market_data", "false");
    query.append_pair("community_data", "false");
    query.append_pair("developer_data", "false");
    query.append_pair("sparkline", "false");
    query.append_pair("include_categories_details", "false");
    format!("coins/{id}?{}", query.finish())
}

pub(super) fn market_chart_range_path(
    id: &str,
    vs_currency: &str,
    from_unix_seconds: i64,
    to_unix_seconds: i64,
) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("vs_currency", vs_currency);
    query.append_pair("from", &from_unix_seconds.to_string());
    query.append_pair("to", &to_unix_seconds.to_string());
    query.append_pair("interval", "daily");
    format!("coins/{id}/market_chart/range?{}", query.finish())
}

impl CoingeckoClient {
    pub(crate) fn new(
        client: TracedBlockingClient,
        base_url: Url,
        api_key: Option<String>,
    ) -> Self {
        let header = api_key.map(|api_key| ("x-cg-demo-api-key".to_string(), api_key));
        let license_scope = if header.is_some() {
            "public_demo_key"
        } else {
            "public_keyless"
        };
        Self {
            client,
            access: KeylessAccess::CatalogGenerator,
            base_url,
            header,
            license_scope,
        }
    }

    pub(crate) fn from_credential_mode(
        client: TracedBlockingClient,
        mode: CoinGeckoCredentialMode,
        access: KeylessAccess,
    ) -> Result<Self, CoingeckoError> {
        let config = mode.request_config()?;
        Ok(Self {
            client,
            access,
            base_url: config.base_url,
            header: config.header,
            license_scope: config.license_scope,
        })
    }

    pub(crate) fn license_scope(&self) -> &'static str {
        self.license_scope
    }

    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        operation: &'static str,
        path: &str,
    ) -> Result<T, CoingeckoError> {
        let url = self
            .base_url
            .join(path)
            .map_err(|err| CoingeckoError::Url(err.to_string()))?;
        let request = self.client.get(url.as_str());
        let request = match &self.header {
            Some((name, value)) => request.header(name.as_str(), value.as_str()),
            None => request,
        };
        let send = || self.send(operation, request);
        let response = self.dispatch(&KEYLESS_SCHEDULE, send)?;
        let status = response.status();
        let error_headers = (!status.is_success()).then(|| response.headers().clone());
        let body = response.text().map_err(|err| {
            CoingeckoError::Transport(TransportFailure::new(
                TransportFailureStage::ResponseBodyReadFailed,
                err.to_string(),
                TransportErrorKind::Decode,
            ))
        })?;

        if let Some(headers) = error_headers {
            return Err(CoingeckoError::from_http_response(
                status.as_u16(),
                headers,
                body,
            ));
        }

        serde_json::from_str(&body)
            .map_err(|err| CoingeckoError::Decode(format!("{:?}", err.classify())))
    }

    fn dispatch<T>(
        &self,
        schedule: &std::sync::Mutex<super::pacing::KeylessSchedule>,
        send: impl FnOnce() -> Result<T, CoingeckoError>,
    ) -> Result<T, CoingeckoError> {
        if self.header.is_some() {
            return send();
        }
        let conn = self.access.cooldown_db()?;
        self.access.dispatch(schedule, conn.as_ref(), send)
    }

    fn send(
        &self,
        operation: &'static str,
        request: crate::traces::client::TracedBlockingRequestBuilder<'_>,
    ) -> Result<crate::traces::client::TracedBlockingResponse, CoingeckoError> {
        let started = Instant::now();
        let response = request.send().map_err(|err| {
            let failure = TransportFailure::from_reqwest_error(
                TransportFailureStage::SendFailed,
                &err.without_url(),
            );
            dioxus::logger::tracing::debug!(
                provider = "coingecko",
                operation,
                duration_ms = started.elapsed().as_millis(),
                failure_kind = failure.kind_label(),
                "provider request failed"
            );
            CoingeckoError::Transport(failure)
        })?;
        let status = response.status();
        let http_status = status.as_u16();
        let now = jiff::Timestamp::now();
        let header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok());
        if self.header.is_none()
            && let Some((retry_at, delay_source)) =
                CoingeckoError::keyless_cooldown(http_status, header, now)
        {
            dioxus::logger::tracing::warn!(
                provider = "coingecko",
                operation,
                http_status,
                delay_source,
                delay_seconds = retry_at - now.as_second(),
                "keyless provider cooldown"
            );
            return Err(CoingeckoError::ProviderCooldown { retry_at });
        }
        dioxus::logger::tracing::debug!(
            provider = "coingecko",
            operation,
            http_status,
            duration_ms = started.elapsed().as_millis(),
            "provider response"
        );
        Ok(response)
    }

    /// GET /coins/{id} with lean detail flags.
    pub(crate) fn coin_detail(&self, id: &str) -> Result<CoingeckoCoinDetail, CoingeckoError> {
        self.get_json("detail", &coin_detail_path(id))
    }

    /// GET /coins/list for the public CoinGecko discovery catalog.
    pub(crate) fn coins_list(
        &self,
        include_platform: bool,
    ) -> Result<Vec<CoingeckoListCoin>, CoingeckoError> {
        self.get_json("catalog", &coins_list_path(include_platform))
    }

    /// GET /simple/price for the given ids in `vs_currency` (already lowercased).
    pub(crate) fn simple_price(
        &self,
        ids: &[&str],
        vs_currency: &str,
    ) -> Result<SimplePriceResponse, CoingeckoError> {
        self.get_json("current_price", &simple_price_path(ids, vs_currency))
    }

    /// GET /coins/{id}/market_chart/range for historical market prices.
    pub(crate) fn market_chart_range(
        &self,
        id: &str,
        vs_currency: &str,
        from_unix_seconds: i64,
        to_unix_seconds: i64,
    ) -> Result<CoingeckoMarketChartRangeResponse, CoingeckoError> {
        self.get_json(
            "history",
            &market_chart_range_path(id, vs_currency, from_unix_seconds, to_unix_seconds),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::pacing::KeylessSchedule;
    use super::*;
    use crate::integrations::coingecko::CoinGeckoCredentialMode;
    use crate::models::SimpleApiKey;
    use crate::models::UserId;
    use crate::traces::client::IntegrationLabel;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[test]
    fn keyless_schedule_respects_spacing_and_existing_cooldown() {
        use std::time::{Duration, Instant};
        let mut schedule = KeylessSchedule::default();
        let start = Instant::now();
        assert_eq!(schedule.wait_time(start, 100, 0).unwrap(), Duration::ZERO);
        schedule.record_dispatch(start);
        assert_eq!(
            schedule
                .wait_time(start + Duration::from_secs(4), 104, 0)
                .unwrap(),
            Duration::from_secs(8)
        );
        assert!(matches!(
            schedule.wait_time(start + Duration::from_secs(12), 112, 160),
            Err(CoingeckoError::Cooldown { retry_at: 160 })
        ));
        schedule.retry_at = 200;
        assert!(matches!(
            schedule.wait_time(start + Duration::from_secs(60), 160, 0),
            Err(CoingeckoError::Cooldown { retry_at: 200 })
        ));
        assert_eq!(
            schedule
                .wait_time(start + Duration::from_secs(100), 200, 0)
                .unwrap(),
            Duration::ZERO
        );
    }

    #[test]
    fn paid_credentials_bypass_another_clients_public_cooldown() {
        let make_client = || {
            TracedBlockingClient::instance_builder(IntegrationLabel::new("coingecko"))
                .build()
                .unwrap()
        };
        let url = Url::parse(PUBLIC_BASE_URL).unwrap();
        let public = CoingeckoClient::new(make_client(), url.clone(), None);
        let other = CoingeckoClient::new(make_client(), url, None);
        let paid = CoingeckoClient::from_credential_mode(
            make_client(),
            CoinGeckoCredentialMode::Pro {
                api_key: SimpleApiKey::new("test-key".into()).unwrap(),
            },
            KeylessAccess::ExplicitLookup,
        )
        .unwrap();
        let schedule = std::sync::Mutex::new(KeylessSchedule::default());
        let retry_at = jiff::Timestamp::now().as_second() + 900;
        let limited = public.dispatch::<()>(&schedule, || {
            Err(CoingeckoError::ProviderCooldown { retry_at })
        });
        assert!(matches!(
            limited,
            Err(CoingeckoError::ProviderCooldown { .. })
        ));
        assert!(
            matches!(other.dispatch::<()>(&schedule, || panic!("request sent during cooldown")), Err(CoingeckoError::Cooldown { retry_at: deadline }) if deadline == retry_at)
        );
        assert_eq!(paid.dispatch(&schedule, || Ok(7)).unwrap(), 7);
    }

    #[test]
    fn provider_error_display_omits_private_response_fields() {
        let error = CoingeckoError::from_http_response(
            403,
            reqwest::header::HeaderMap::new(),
            "private-body".into(),
        );
        assert_eq!(error.to_string(), "CoinGecko returned HTTP 403");
    }

    #[test]
    fn both_history_limit_envelopes_preserve_the_provider_error() {
        let message = concat!(
            "Your request exceeds the allowed time range. Public API users are limited to ",
            "querying historical data within the past 365 days. Upgrade to a paid plan to ",
            "enjoy full historical data access: https://www.coingecko.com/en/api/pricing. ",
        );
        let direct = serde_json::json!({"status": {"error_code": 10012, "error_message": message}});
        for body in [serde_json::json!({"error": direct}), direct] {
            let err = CoingeckoError::from_http_response(401, Default::default(), body.to_string());
            assert!(err.is_history_limit(), "{err:?}");
            let midnight = jiff::civil::Date::new(2026, 11, 10)
                .unwrap()
                .at(0, 0, 0, 0)
                .to_zoned(jiff::tz::TimeZone::UTC)
                .unwrap()
                .timestamp();
            assert_eq!(
                err.public_history_unavailable_through(midnight),
                jiff::civil::Date::new(2025, 11, 9).ok()
            );
            assert_eq!(
                err.public_history_unavailable_through(
                    midnight + jiff::SignedDuration::from_hours(1)
                ),
                jiff::civil::Date::new(2025, 11, 10).ok()
            );
            assert!(
                matches!(err, CoingeckoError::Api { status_code: 401, error_message, .. }
                if error_message == message)
            );
        }
    }

    #[test]
    fn keyless_cooldown_logs_only_the_delay_actually_selected() {
        let now = jiff::Timestamp::new(1_800_000_000, 0).unwrap();
        let cooldown = |status, value| CoingeckoError::keyless_cooldown(status, value, now);
        for invalid in [None, Some("private-provider-value")] {
            assert_eq!(
                cooldown(429, invalid),
                Some((now.as_second() + 900, "fallback"))
            );
            assert_eq!(cooldown(503, invalid), None);
        }
        for status in [429, 503] {
            assert_eq!(
                cooldown(status, Some("60")),
                Some((now.as_second() + 60, "retry_after"))
            );
            let date = (now + jiff::SignedDuration::from_secs(20))
                .strftime("%a, %d %b %Y %T +0000")
                .to_string();
            assert_eq!(
                CoingeckoError::keyless_cooldown(status, Some(&date), now),
                Some((now.as_second() + 20, "retry_after"))
            );
        }
        assert_eq!(cooldown(200, Some("60")), None);
    }

    #[test]
    fn numeric_retry_after_rounds_fractional_receipt_up_to_the_next_dispatch_second() {
        let now = jiff::Timestamp::new(1_800_000_000, 836_658_000).expect("time");
        let limited = CoingeckoError::UnexpectedResponse {
            status_code: 429,
            retry_after: Some("60".into()),
        };
        assert_eq!(limited.explicit_history_retry_at(now), Some(1_800_000_061));
    }

    #[test]
    fn history_retry_after_is_capped_at_one_day() {
        let now = jiff::Timestamp::new(1_800_000_000, 0).expect("time");
        let limited = |value: &str| CoingeckoError::UnexpectedResponse {
            status_code: 429,
            retry_after: Some(value.into()),
        };
        assert_eq!(
            limited("31536000").explicit_history_retry_at(now),
            Some(now.as_second() + MAX_HISTORY_RETRY_SECS)
        );
        assert_eq!(
            limited("Fri, 01 Jan 2100 00:00:00 GMT").explicit_history_retry_at(now),
            Some(now.as_second() + MAX_HISTORY_RETRY_SECS)
        );
        assert_eq!(
            limited("120").explicit_history_retry_at(now),
            Some(now.as_second() + 120)
        );
    }

    #[test]
    fn credential_mode_selects_public_request_config() {
        let mode = CoinGeckoCredentialMode::PublicKeyless;
        let config = mode.request_config().expect("public config");

        assert_eq!(
            config.base_url.as_str(),
            "https://api.coingecko.com/api/v3/"
        );
        assert!(config.header.is_none());
        assert_eq!(config.license_scope, "public_keyless");
    }

    #[test]
    fn credential_mode_selects_pro_request_config() {
        let mode = CoinGeckoCredentialMode::Pro {
            api_key: SimpleApiKey::new("PRO_KEY".to_string()).expect("key"),
        };
        let config = mode.request_config().expect("pro config");

        assert_eq!(
            config.base_url.as_str(),
            "https://pro-api.coingecko.com/api/v3/"
        );
        assert_eq!(
            config
                .header
                .as_ref()
                .map(|(name, value)| (name.as_str(), value.as_str())),
            Some(("x-cg-pro-api-key", "PRO_KEY"))
        );
        assert_eq!(config.license_scope, "coingecko_pro_key");
    }

    #[test]
    fn request_config_debug_redacts_header_value() {
        let mode = CoinGeckoCredentialMode::Pro {
            api_key: SimpleApiKey::new("PRO_KEY".to_string()).expect("key"),
        };
        let config = mode.request_config().expect("pro config");
        let debug = format!("{config:?}");

        assert!(debug.contains("x-cg-pro-api-key"));
        assert!(debug.contains("***REDACTED***"));
        assert!(!debug.contains("PRO_KEY"));
    }

    #[test]
    fn error_helper_treats_api_and_unexpected_429_as_rate_limited() {
        let api_error = CoingeckoError::Api {
            status_code: 429,
            error_code: 0,
            error_message: "rate limited".to_string(),
            retry_after: None,
        };
        let unexpected_error = CoingeckoError::UnexpectedResponse {
            status_code: 429,
            retry_after: None,
        };

        assert!(api_error.is_rate_limited());
        assert!(unexpected_error.is_rate_limited());
    }

    #[test]
    fn simple_price_parses_decimal_without_f64() {
        let body = r#"{"bitcoin":{"usd":0.123456789123456789},"ethereum":{"usd":2701.5}}"#;
        let parsed: super::super::SimplePriceResponse = serde_json::from_str(body).unwrap();
        let btc = parsed.get("bitcoin").unwrap().get("usd").unwrap();
        assert_eq!(
            Decimal::from_str(btc.get()).unwrap(),
            Decimal::from_str("0.123456789123456789").unwrap()
        );
    }

    #[test]
    fn simple_price_path_joins_ids_and_currency() {
        let path = super::simple_price_path(&["bitcoin", "ethereum"], "eur");
        assert_eq!(
            path,
            "simple/price?ids=bitcoin%2Cethereum&vs_currencies=eur&include_last_updated_at=false"
        );
    }

    #[test]
    fn coins_list_path_encodes_platform_flag() {
        assert_eq!(
            super::coins_list_path(true),
            "coins/list?include_platform=true"
        );
        assert_eq!(
            super::coins_list_path(false),
            "coins/list?include_platform=false"
        );
    }

    #[test]
    fn coin_detail_path_uses_lean_flags() {
        assert_eq!(
            super::coin_detail_path("usd-coin"),
            "coins/usd-coin?localization=false&tickers=false&market_data=false&community_data=false&developer_data=false&sparkline=false&include_categories_details=false"
        );
    }

    #[test]
    fn coins_list_response_decodes() {
        let body = r#"[{
            "id": "cardano",
            "symbol": "ada",
            "name": "Cardano",
            "platforms": {}
        }]"#;
        let parsed: Vec<CoingeckoListCoin> = serde_json::from_str(body).expect("decode");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "cardano");
        assert_eq!(parsed[0].symbol, "ada");
        assert!(parsed[0].platforms.is_empty());
    }

    #[test]
    fn client_surface_is_constructible_without_network() {
        let traced_client = TracedBlockingClient::builder(
            IntegrationLabel::new("coingecko-catalog-gen"),
            UserId::new(),
        )
        .build()
        .expect("traced client");
        let base_url = Url::parse("https://api.coingecko.com/api/v3/").expect("base url");
        let client = CoingeckoClient::new(traced_client, base_url, None);
        assert_eq!(client.license_scope(), "public_keyless");

        let traced_client = TracedBlockingClient::builder(
            IntegrationLabel::new("coingecko-simple-price"),
            UserId::new(),
        )
        .build()
        .expect("traced client");
        let credential_client = CoingeckoClient::from_credential_mode(
            traced_client,
            CoinGeckoCredentialMode::PublicKeyless,
            KeylessAccess::SharedHistory,
        )
        .expect("credential client");
        assert_eq!(credential_client.license_scope(), "public_keyless");

        let coin_detail: fn(&CoingeckoClient, &str) -> Result<CoingeckoCoinDetail, CoingeckoError> =
            CoingeckoClient::coin_detail;
        let simple_price: fn(
            &CoingeckoClient,
            &[&str],
            &str,
        ) -> Result<SimplePriceResponse, CoingeckoError> = CoingeckoClient::simple_price;
        let coins_list: fn(
            &CoingeckoClient,
            bool,
        ) -> Result<Vec<CoingeckoListCoin>, CoingeckoError> = CoingeckoClient::coins_list;

        let _ = (client, coin_detail, simple_price, coins_list);
    }
}
