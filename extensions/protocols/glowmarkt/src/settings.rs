//! Settings for the Hildebrand Glow (Glowmarkt) extension: account credentials, polling
//! interval, and daily API call budget.
//!
//! The password is a [`Secret`] (`writeOnly`): kept in `secrets.toml`, never echoed back to the
//! UI, never printed. Nothing is required so the extension starts before setup; username and
//! password must be entered together.

use irori_cloud::Secret;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};

/// Allowed polling interval range, in minutes. UK DCC data settles every 30 minutes; 15 minutes
/// is the floor so polling stays comfortably inside Glowmarkt's rate limits.
pub const SHORTEST_POLL_MINUTES: u32 = 15;
pub const LONGEST_POLL_MINUTES: u32 = 180;

/// Allowed daily call budget range.
pub const FEWEST_DAILY_CALLS: u32 = 50;
pub const MOST_DAILY_CALLS: u32 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, JsonSchema)]
pub struct Settings {
    /// Username or email address of your Hildebrand Glow / Bright account.
    #[schemars(title = "Username", with = "String", default = "blank")]
    pub username: Option<String>,
    /// Password of your Hildebrand Glow / Bright account.
    #[schemars(title = "Password")]
    pub password: Option<Secret>,
    /// How often to check Glowmarkt for new hourly readings, in minutes. UK DCC data updates
    /// roughly every 30 minutes.
    #[schemars(
        title = "Poll interval (minutes)",
        default = "default_poll_interval_minutes",
        range(min = 15, max = 180)
    )]
    pub poll_interval_minutes: u32,
    /// Maximum Glowmarkt API calls per day. Each poll uses one call per meter resource
    /// (electricity and gas).
    #[schemars(
        title = "Calls a day",
        default = "default_daily_calls",
        range(min = 50, max = 1_000)
    )]
    pub daily_calls: u32,
}

/// Complete credentials needed to sign in to Glowmarkt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub username: String,
    pub password: Secret,
}

impl Settings {
    pub fn account(&self) -> Option<Account> {
        Some(Account {
            username: self.username.clone()?,
            password: self.password.clone()?,
        })
    }
}

fn blank() -> String {
    String::new()
}

fn default_poll_interval_minutes() -> u32 {
    30
}

fn default_daily_calls() -> u32 {
    240
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<Secret>,
    #[serde(default = "default_poll_interval_minutes")]
    poll_interval_minutes: u32,
    #[serde(default = "default_daily_calls")]
    daily_calls: u32,
}

impl<'de> Deserialize<'de> for Settings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Raw::deserialize(deserializer)?;
        let username = raw
            .username
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let password = raw.password.filter(|secret| !secret.expose().is_empty());
        if username.is_some() != password.is_some() {
            return Err(serde::de::Error::custom(
                "enter both the username and password together, or leave both empty",
            ));
        }
        if !(SHORTEST_POLL_MINUTES..=LONGEST_POLL_MINUTES).contains(&raw.poll_interval_minutes) {
            return Err(serde::de::Error::custom(format!(
                "poll interval must be between {SHORTEST_POLL_MINUTES} and {LONGEST_POLL_MINUTES} minutes"
            )));
        }
        if !(FEWEST_DAILY_CALLS..=MOST_DAILY_CALLS).contains(&raw.daily_calls) {
            return Err(serde::de::Error::custom(format!(
                "calls a day must be between {FEWEST_DAILY_CALLS} and {MOST_DAILY_CALLS}"
            )));
        }
        Ok(Settings {
            username,
            password,
            poll_interval_minutes: raw.poll_interval_minutes,
            daily_calls: raw.daily_calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load(value: serde_json::Value) -> Result<Settings, String> {
        serde_json::from_value(value).map_err(|error| error.to_string())
    }

    #[test]
    fn nothing_is_required_so_the_extension_starts_without_setup() {
        let schema = serde_json::to_value(schemars::schema_for!(Settings)).expect("a schema");
        assert_eq!(schema.get("required"), None, "{schema:#}");
        assert_eq!(schema["properties"]["username"]["type"], json!("string"));
        let settings = load(json!({})).expect("valid");
        assert_eq!(settings.account(), None);
        assert_eq!(settings.poll_interval_minutes, 30);
        assert_eq!(settings.daily_calls, 240);
    }

    #[test]
    fn account_requires_both_fields_and_redacts_password() {
        let settings = load(json!({
            "username": " meter@example.com ",
            "password": "s3cr3t\n",
        }))
        .expect("valid");
        let account = settings.account().expect("an account");
        assert_eq!(account.username, "meter@example.com");
        assert_eq!(account.password.expose(), "s3cr3t");
        assert!(!format!("{account:?}").contains("s3cr3t"));

        let error = load(json!({ "username": "meter@example.com" })).expect_err("no password");
        assert!(error.contains("together"), "{error}");
        assert!(!error.contains("example.com"), "{error}");

        let error = load(json!({ "password": "secret" })).expect_err("no username");
        assert!(error.contains("together"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn poll_interval_and_daily_calls_stay_in_range() {
        assert!(load(json!({ "poll_interval_minutes": 5 })).is_err());
        assert!(load(json!({ "poll_interval_minutes": 300 })).is_err());
        assert!(load(json!({ "daily_calls": 10 })).is_err());
        assert!(load(json!({ "daily_calls": 5_000 })).is_err());

        let valid = load(json!({
            "poll_interval_minutes": 45,
            "daily_calls": 120,
        }))
        .expect("valid");
        assert_eq!(valid.poll_interval_minutes, 45);
        assert_eq!(valid.daily_calls, 120);
    }
}
