//! Hildebrand Glow (Glowmarkt) cloud API client (`https://api.glowmarkt.com/api/v0-1`).
//!
//! Authentication is `POST /auth` with the public Bright consumer `applicationId` header and
//! username/password JSON body, returning a session token (`token`) and Unix expiry (`exp`).
//! Subsequent calls pass `applicationId` and `token` headers to discover virtual entities
//! (`GET /virtualentity`) and fetch hourly readings (`GET /resource/{id}/readings?period=PT1H`).

use std::time::Duration;

use irori_cloud::reqwest::{self, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::settings::Account;

/// Glowmarkt v0-1 API base URL.
pub const API_BASE: &str = "https://api.glowmarkt.com/api/v0-1";

/// Public Glowmarkt consumer application ID used by the Bright app and community integrations.
pub const APPLICATION_ID: &str = "b0f1b774-a586-4f72-9edd-27ead8aa7a8d";

/// Default token lifetime when the server omits `exp`: 7 days.
const DEFAULT_TOKEN_TTL_SECS: u64 = 7 * 86_400;

/// Refresh a session when fewer than 5 minutes remain before expiry.
const EXPIRY_MARGIN_SECS: u64 = 300;

/// Maximum span per `PT1H` readings request: 7 days stays safely within Glowmarkt's 10-day cap.
pub const MAX_CHUNK_SECS: u64 = 7 * 86_400;

/// Sentinel message for connection failures where the request never reached Glowmarkt.
const NO_CONNECTION: &str = "no connection";

/// What went wrong talking to Glowmarkt, in terms of what Irori does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudError {
    /// Session token was rejected (HTTP 401): re-authenticate and retry once.
    Unauthorized,
    /// Username or password was rejected on `/auth`.
    BadLogin,
    /// HTTP 429, with how long Glowmarkt asked to wait, when it said.
    TooMany(Option<Duration>),
    /// Server error (HTTP 500–504).
    Busy,
    /// Another HTTP refusal.
    Refused { status: u16, message: String },
    /// Network failure or unreadable response.
    Unreachable(String),
}

impl CloudError {
    /// Whether the request never reached Glowmarkt (no connection was established).
    pub fn never_reached(&self) -> bool {
        matches!(self, CloudError::Unreachable(why) if why == NO_CONNECTION)
    }

    pub fn describe(&self) -> String {
        match self {
            CloudError::Unauthorized => "Hildebrand Glow session expired".into(),
            CloudError::BadLogin => "Hildebrand Glow rejected the username or password".into(),
            CloudError::TooMany(_) => "Hildebrand Glow rate limit reached".into(),
            CloudError::Busy => "Hildebrand Glow server busy".into(),
            CloudError::Refused { status, message } if message.is_empty() => {
                format!("Hildebrand Glow rejected the request (HTTP {status})")
            }
            CloudError::Refused { status, message } => {
                format!("Hildebrand Glow rejected the request: {message} (HTTP {status})")
            }
            CloudError::Unreachable(why) => format!("Hildebrand Glow unreachable: {why}"),
        }
    }
}

/// A signed-in Glowmarkt session. Stored in private extension storage across restarts so Irori
/// does not log in on every restart. Never printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    token: String,
    /// Unix timestamp (seconds) when the token expires.
    pub expires_at: u64,
}

impl Session {
    pub fn new(token: impl Into<String>, expires_at: u64) -> Self {
        Self {
            token: token.into(),
            expires_at,
        }
    }

    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at <= now.saturating_add(EXPIRY_MARGIN_SECS)
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("token", &"…")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// One Glowmarkt virtual entity (typically one home / meter installation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualEntity {
    pub id: String,
    pub name: String,
    pub postal_code: Option<String>,
    pub resources: Vec<Resource>,
}

/// One metered resource under a virtual entity (e.g. `electricity.consumption`, `gas.consumption`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub id: String,
    pub name: String,
    pub classifier: String,
    pub base_unit: Option<String>,
    pub active: bool,
    pub data_source_type: Option<String>,
}

/// One hourly consumption reading from Glowmarkt (`period=PT1H&function=sum`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HourlyReading {
    /// Start of the hour, Unix seconds UTC.
    pub timestamp: u64,
    /// Energy consumed during this hour, in kWh.
    pub kwh: f64,
}

/// Builds an HTTPS client that never follows redirects (so credentials and tokens are never
/// forwarded to another host).
pub fn http_client(product: &str) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(product)
        .timeout(irori_cloud::REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// Glowmarkt cloud client for one account.
#[derive(Debug, Clone)]
pub struct Cloud {
    http: reqwest::Client,
    base_url: String,
    account: Account,
}

impl Cloud {
    pub fn new(http: reqwest::Client, base_url: impl Into<String>, account: Account) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        Self {
            http,
            base_url,
            account,
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    /// Signs in with username and password (`POST /auth`).
    pub async fn authenticate(&self, now: u64) -> Result<Session, CloudError> {
        let url = format!("{}/auth", self.base_url);
        let body = json!({
            "username": self.account.username,
            "password": self.account.password.expose(),
        });
        let response = self
            .http
            .post(&url)
            .header("applicationId", APPLICATION_ID)
            .json(&body)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(CloudError::BadLogin);
        }
        let value = read_json_response(response).await?;
        let valid = value.get("valid").and_then(Value::as_bool).unwrap_or(false);
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if !valid {
            return Err(CloudError::BadLogin);
        }
        let Some(token) = token else {
            return Err(CloudError::Unreachable(
                "auth response missing session token".into(),
            ));
        };
        let expires_at = value
            .get("exp")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| now.saturating_add(DEFAULT_TOKEN_TTL_SECS));
        Ok(Session::new(token, expires_at))
    }

    /// Discovers virtual entities and their resources (`GET /virtualentity`).
    /// If a virtual entity omits inline `resources`, fetches `GET /virtualentity/{id}/resources`.
    pub async fn virtual_entities(
        &self,
        session: &Session,
    ) -> Result<(Vec<VirtualEntity>, u64), CloudError> {
        let url = format!("{}/virtualentity", self.base_url);
        let value = self.get_json(&url, session).await?;
        let mut calls = 1u64;
        let items = value.as_array().ok_or_else(|| {
            CloudError::Unreachable("virtualentity response was not an array".into())
        })?;
        let mut entities = Vec::with_capacity(items.len());
        for item in items {
            let Some(id) = item
                .get("veId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Smart meter")
                .to_owned();
            let postal_code = item
                .get("postalCode")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            let resources = match item.get("resources").and_then(Value::as_array) {
                Some(arr) => parse_resources(arr),
                None => {
                    let res_url = format!("{}/virtualentity/{id}/resources", self.base_url);
                    let res_val = self.get_json(&res_url, session).await?;
                    calls += 1;
                    res_val
                        .get("resources")
                        .and_then(Value::as_array)
                        .or_else(|| res_val.as_array())
                        .map(|arr| parse_resources(arr))
                        .unwrap_or_default()
                }
            };
            entities.push(VirtualEntity {
                id: id.to_owned(),
                name,
                postal_code,
                resources,
            });
        }
        Ok((entities, calls))
    }

    /// Fetches hourly (`PT1H`) energy readings for `resource_id` in `[from_secs, to_secs]` UTC.
    /// Automatically splits ranges longer than [`MAX_CHUNK_SECS`] into multiple requests.
    /// Returns `(readings_sorted_oldest_first, api_calls_made)`.
    pub async fn hourly_readings(
        &self,
        session: &Session,
        resource_id: &str,
        from_secs: u64,
        to_secs: u64,
    ) -> Result<(Vec<HourlyReading>, u64), CloudError> {
        if to_secs < from_secs {
            return Ok((Vec::new(), 0));
        }
        let mut all = Vec::new();
        let mut calls = 0u64;
        let mut cursor = from_secs;
        while cursor <= to_secs {
            let chunk_end = cursor.saturating_add(MAX_CHUNK_SECS - 1).min(to_secs);
            let from_str = format_utc(cursor)?;
            let to_str = format_utc(chunk_end)?;
            let url = format!(
                "{}/resource/{resource_id}/readings?from={from_str}&to={to_str}&period=PT1H&offset=0&function=sum",
                self.base_url
            );
            let value = self.get_json(&url, session).await?;
            calls += 1;
            all.extend(parse_readings(&value));
            if chunk_end == to_secs {
                break;
            }
            cursor = chunk_end.saturating_add(1);
        }
        all.sort_by_key(|r| r.timestamp);
        all.dedup_by_key(|r| r.timestamp);
        Ok((all, calls))
    }

    async fn get_json(&self, url: &str, session: &Session) -> Result<Value, CloudError> {
        let response = self
            .http
            .get(url)
            .header("applicationId", APPLICATION_ID)
            .header("token", &session.token)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        read_json_response(response).await
    }
}

fn parse_resources(arr: &[Value]) -> Vec<Resource> {
    arr.iter()
        .filter_map(|item| {
            let id = item
                .get("resourceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_owned();
            let classifier = item
                .get("classifier")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&classifier)
                .to_owned();
            let base_unit = item
                .get("baseUnit")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let active = item.get("active").and_then(Value::as_bool).unwrap_or(true);
            let data_source_type = item
                .get("dataSourceType")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            Some(Resource {
                id,
                name,
                classifier,
                base_unit,
                active,
                data_source_type,
            })
        })
        .collect()
}

/// Parses Glowmarkt's `{"data": [[epoch_secs, kwh_or_null], ...]}` payload.
pub(crate) fn parse_readings(value: &Value) -> Vec<HourlyReading> {
    let Some(rows) = value.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let pair = row.as_array()?;
            if pair.len() < 2 {
                return None;
            }
            let timestamp = pair[0].as_u64()?;
            let kwh = pair[1].as_f64()?;
            if !kwh.is_finite() || kwh < 0.0 {
                return None;
            }
            Some(HourlyReading { timestamp, kwh })
        })
        .collect()
}

/// Formats a Unix timestamp (seconds) as `YYYY-MM-DDTHH:MM:SS` in UTC for Glowmarkt query params.
pub(crate) fn format_utc(epoch_secs: u64) -> Result<String, CloudError> {
    let secs = i64::try_from(epoch_secs)
        .map_err(|_| CloudError::Unreachable("timestamp out of range".into()))?;
    let ts = jiff::Timestamp::from_second(secs)
        .map_err(|e| CloudError::Unreachable(format!("invalid timestamp: {e}")))?;
    let dt = ts.to_zoned(jiff::tz::TimeZone::UTC).datetime();
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    ))
}

async fn read_json_response(response: reqwest::Response) -> Result<Value, CloudError> {
    let status = response.status();
    let headers = response.headers().clone();
    if status == StatusCode::UNAUTHORIZED {
        return Err(CloudError::Unauthorized);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(CloudError::TooMany(irori_cloud::retry_after(&headers)));
    }
    if status.is_server_error() {
        return Err(CloudError::Busy);
    }
    let body = response
        .text()
        .await
        .map_err(|e| CloudError::Unreachable(format!("could not read response: {e}")))?;
    if !status.is_success() {
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default();
        return Err(CloudError::Refused {
            status: status.as_u16(),
            message,
        });
    }
    serde_json::from_str(&body)
        .map_err(|e| CloudError::Unreachable(format!("invalid JSON from Glowmarkt: {e}")))
}

fn map_reqwest_error(error: reqwest::Error) -> CloudError {
    if error.is_connect() {
        CloudError::Unreachable(NO_CONNECTION.into())
    } else if error.is_timeout() {
        CloudError::Unreachable("request timed out".into())
    } else {
        CloudError::Unreachable(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_formats_iso_without_zone_suffix() {
        assert_eq!(format_utc(0).expect("epoch"), "1970-01-01T00:00:00");
        assert_eq!(
            format_utc(1_735_689_600).expect("2025-01-01"),
            "2025-01-01T00:00:00"
        );
        assert_eq!(
            format_utc(1_735_689_600 + 3661).expect("01:01:01"),
            "2025-01-01T01:01:01"
        );
    }

    #[test]
    fn parse_readings_skips_null_and_negative_values() {
        let payload = json!({
            "status": "OK",
            "units": "kWh",
            "data": [
                [1735689600, 0.42],
                [1735693200, null],
                [1735696800, -0.5],
                [1735700400, 0.15]
            ]
        });
        let readings = parse_readings(&payload);
        assert_eq!(
            readings,
            vec![
                HourlyReading {
                    timestamp: 1_735_689_600,
                    kwh: 0.42,
                },
                HourlyReading {
                    timestamp: 1_735_700_400,
                    kwh: 0.15,
                },
            ]
        );
    }

    #[test]
    fn session_debug_never_prints_token() {
        let session = Session::new("super-secret-jwt-token", 1_800_000_000);
        let debug = format!("{session:?}");
        assert!(!debug.contains("super-secret-jwt-token"), "{debug}");
        assert!(session.is_expired(1_800_000_000 - 200));
        assert!(!session.is_expired(1_800_000_000 - 600));
    }
}
