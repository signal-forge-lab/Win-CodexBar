//! b.ai funded-credit usage from the user's existing browser session.
//!
//! Automatic mode uses the existing CodexBar Browser Bridge. The bridge runs
//! inside the signed-in chat.b.ai page and persists only sanitized numeric
//! usage/funding totals. Cookies, account tokens, identity, and raw order
//! records never cross the browser boundary. Manual/Web mode retains the
//! direct cookie-authenticated API path as an explicit fallback.

mod web;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::{fs, path::PathBuf};

use crate::core::{
    CostSnapshot, FetchContext, LastGoodFailurePolicy, Provider, ProviderError,
    ProviderFetchResult, ProviderId, ProviderMetadata, RateWindow, SourceMode, UsageSnapshot,
};

const DASHBOARD_URL: &str = "https://chat.b.ai/usage";
const BROWSER_CACHE_FILENAME: &str = "bai-usage-browser.json";
const BROWSER_CACHE_MAX_AGE_SECONDS: i64 = 15 * 60;
const CLOCK_SKEW_SECONDS: i64 = 60;
const BROWSER_BRIDGE_UNAVAILABLE_MESSAGE: &str = "b.ai Browser Bridge has no recent snapshot yet. Keep a signed-in b.ai tab open and retry shortly.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaiBrowserCache {
    version: u32,
    provider: String,
    observed_at: i64,
    payload: BaiBrowserPayload,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaiBrowserPayload {
    balance: f64,
    bonus_remaining: f64,
    monthly_spent: f64,
    purchased_total: f64,
    bonus_total: f64,
    funded_total: f64,
    source: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CreditValues {
    pub(crate) balance: f64,
    pub(crate) bonus_remaining: f64,
    pub(crate) monthly_spent: f64,
    pub(crate) purchased_total: f64,
    pub(crate) bonus_total: f64,
    pub(crate) funded_total: f64,
}

pub struct BaiProvider {
    metadata: ProviderMetadata,
}

impl BaiProvider {
    pub fn new() -> Self {
        Self {
            metadata: ProviderMetadata {
                id: ProviderId::Bai,
                display_name: "b.ai",
                session_label: "Funded credits",
                weekly_label: "Purchased credits",
                supports_opus: false,
                supports_credits: true,
                default_enabled: false,
                is_primary: false,
                dashboard_url: Some(DASHBOARD_URL),
                status_page_url: None,
                tertiary_label_key: None,
            },
        }
    }
}

impl Default for BaiProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn format_points(value: f64) -> String {
    if value >= 1_000_000.0 {
        let millions = value / 1_000_000.0;
        if (millions.fract()).abs() < 1e-9 {
            format!("{millions:.0}M")
        } else {
            format!("{millions:.2}M")
        }
    } else if value >= 1_000.0 {
        let thousands = value / 1_000.0;
        if (thousands.fract()).abs() < 1e-9 {
            format!("{thousands:.0}K")
        } else {
            format!("{thousands:.2}K")
        }
    } else {
        format!("{value:.0}")
    }
}

fn validate(values: CreditValues) -> Result<CreditValues, ProviderError> {
    for (label, value) in [
        ("balance", values.balance),
        ("bonus remaining", values.bonus_remaining),
        ("monthly spent", values.monthly_spent),
        ("purchased total", values.purchased_total),
        ("bonus total", values.bonus_total),
        ("funded total", values.funded_total),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(ProviderError::Parse(format!(
                "b.ai {label} was not a finite non-negative number"
            )));
        }
    }
    if values.bonus_remaining > values.balance + 1e-9 {
        return Err(ProviderError::Parse(
            "b.ai bonus balance exceeded total balance".to_string(),
        ));
    }
    let expected_funded = values.purchased_total + values.bonus_total;
    if (values.funded_total - expected_funded).abs() > 0.5 {
        return Err(ProviderError::Parse(
            "b.ai funded total did not match purchase history".to_string(),
        ));
    }
    Ok(values)
}

fn browser_cache_path() -> Result<PathBuf, ProviderError> {
    dirs::data_local_dir()
        .map(|root| root.join("CodexBar").join(BROWSER_CACHE_FILENAME))
        .ok_or_else(|| {
            ProviderError::NotInstalled(
                "Could not locate LOCALAPPDATA for b.ai Browser Bridge cache.".into(),
            )
        })
}

fn values_from_browser_cache_raw(
    raw: &str,
    now: DateTime<Utc>,
) -> Result<Option<CreditValues>, ProviderError> {
    let cache: BaiBrowserCache = serde_json::from_str(raw).map_err(|error| {
        ProviderError::Parse(format!("Invalid b.ai Browser Bridge cache: {error}"))
    })?;
    if cache.version != 1 || cache.provider != "bai" {
        return Err(ProviderError::Parse(
            "Unsupported b.ai Browser Bridge cache version/provider".into(),
        ));
    }
    let observed_at = DateTime::<Utc>::from_timestamp(cache.observed_at, 0).ok_or_else(|| {
        ProviderError::Parse("Invalid b.ai Browser Bridge observation timestamp".into())
    })?;
    let age = (now - observed_at).num_seconds();
    if age < -CLOCK_SKEW_SECONDS {
        return Err(ProviderError::Other(
            "b.ai Browser Bridge snapshot is from the future; check the system clock.".into(),
        ));
    }
    if age > BROWSER_CACHE_MAX_AGE_SECONDS {
        return Ok(None);
    }
    if cache.payload.source != "network" {
        return Err(ProviderError::Parse(
            "Unknown b.ai Browser Bridge parser source".into(),
        ));
    }
    let values = CreditValues {
        balance: cache.payload.balance,
        bonus_remaining: cache.payload.bonus_remaining,
        monthly_spent: cache.payload.monthly_spent,
        purchased_total: cache.payload.purchased_total,
        bonus_total: cache.payload.bonus_total,
        funded_total: cache.payload.funded_total,
    };
    validate(values).map(Some)
}

fn read_browser_cache(now: DateTime<Utc>) -> Result<Option<CreditValues>, ProviderError> {
    let path = browser_cache_path()?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ProviderError::Other(format!(
                "Failed to read b.ai Browser Bridge cache {}: {error}",
                path.display()
            )));
        }
    };
    values_from_browser_cache_raw(&raw, now)
}

fn browser_bridge_unavailable_error() -> ProviderError {
    ProviderError::Other(BROWSER_BRIDGE_UNAVAILABLE_MESSAGE.to_string())
}

fn result_from_values(
    values: CreditValues,
    source: &'static str,
) -> Result<ProviderFetchResult, ProviderError> {
    let values = validate(values)?;
    let purchased_remaining = (values.balance - values.bonus_remaining).max(0.0);
    let primary = if values.funded_total > 0.0 && values.funded_total + 1e-9 >= values.balance {
        let funded_used = (values.funded_total - values.balance).clamp(0.0, values.funded_total);
        RateWindow::with_details(
            (funded_used / values.funded_total) * 100.0,
            None,
            None,
            Some(format!(
                "{} remaining of {} total",
                format_points(values.balance),
                format_points(values.funded_total)
            )),
        )
    } else {
        RateWindow::informational(format!("{} total balance", format_points(values.balance)))
    };
    let purchased =
        if values.purchased_total > 0.0 && values.purchased_total + 1e-9 >= purchased_remaining {
            let purchased_used =
                (values.purchased_total - purchased_remaining).clamp(0.0, values.purchased_total);
            RateWindow::with_details(
                (purchased_used / values.purchased_total) * 100.0,
                None,
                None,
                Some(format!(
                    "{} purchased remaining of {}",
                    format_points(purchased_remaining),
                    format_points(values.purchased_total)
                )),
            )
        } else {
            RateWindow::informational(format!(
                "{} purchased-credit balance",
                format_points(purchased_remaining)
            ))
        };

    let mut usage = UsageSnapshot::new(primary)
        .with_primary_label("Funded credits")
        .with_secondary(purchased)
        .with_secondary_label("Purchased credits");
    usage = usage
        .with_extra_rate_window(
            "bonus",
            "Bonus balance",
            RateWindow::informational(if values.bonus_total > 0.0 {
                format!(
                    "{} bonus remaining of {}",
                    format_points(values.bonus_remaining),
                    format_points(values.bonus_total)
                )
            } else {
                format!("{} bonus remaining", format_points(values.bonus_remaining))
            }),
        )
        .with_extra_rate_window(
            "funding",
            "Funding",
            RateWindow::informational(format!(
                "{} purchased + {} bonus",
                format_points(values.purchased_total),
                format_points(values.bonus_total)
            )),
        )
        .with_extra_rate_window(
            "monthly",
            "Used this month",
            RateWindow::informational(format!(
                "{} points used this month",
                format_points(values.monthly_spent)
            )),
        );

    let funded_used = if values.funded_total + 1e-9 >= values.balance {
        (values.funded_total - values.balance).max(0.0)
    } else {
        0.0
    };
    let mut cost =
        CostSnapshot::new(funded_used, "points", "Funded credits").with_balance(values.balance);
    if values.funded_total > 0.0 && values.funded_total + 1e-9 >= values.balance {
        cost = cost.with_limit(values.funded_total);
    }

    Ok(ProviderFetchResult::new(usage, source).with_cost(cost))
}

#[async_trait]
impl Provider for BaiProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Bai
    }

    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    async fn fetch_usage(&self, ctx: &FetchContext) -> Result<ProviderFetchResult, ProviderError> {
        if !matches!(ctx.source_mode, SourceMode::Auto | SourceMode::Web) {
            return Err(ProviderError::UnsupportedSource(ctx.source_mode));
        }
        let manual_cookie = ctx
            .manual_cookie_header
            .as_deref()
            .filter(|cookie| !cookie.trim().is_empty());

        if let Some(cookie_header) = manual_cookie {
            let values = web::fetch_from_browser_session(cookie_header, ctx.web_timeout).await?;
            return result_from_values(values, "web-manual");
        }

        if ctx.source_mode == SourceMode::Auto {
            let values =
                read_browser_cache(Utc::now())?.ok_or_else(browser_bridge_unavailable_error)?;
            return result_from_values(values, "browser-bridge");
        }

        let cookie_header = crate::providers::browser_cookie_header(&["chat.b.ai"])?;
        let values = web::fetch_from_browser_session(&cookie_header, ctx.web_timeout).await?;
        result_from_values(values, "web")
    }

    fn available_sources(&self) -> Vec<SourceMode> {
        vec![SourceMode::Auto, SourceMode::Web]
    }

    fn supports_web(&self) -> bool {
        true
    }

    fn owns_browser_cookie_resolution(&self) -> bool {
        true
    }

    fn last_good_failure_policy_for_error(&self, error: &ProviderError) -> LastGoodFailurePolicy {
        if matches!(
            error,
            ProviderError::Other(message) if message == BROWSER_BRIDGE_UNAVAILABLE_MESSAGE
        ) {
            LastGoodFailurePolicy::PreserveOnceThenSurface
        } else {
            LastGoodFailurePolicy::Replace
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn current_values() -> CreditValues {
        CreditValues {
            balance: 15_000_000.0,
            bonus_remaining: 5_000_000.0,
            monthly_spent: 0.0,
            purchased_total: 10_000_000.0,
            bonus_total: 5_000_000.0,
            funded_total: 15_000_000.0,
        }
    }

    #[test]
    fn funded_credit_usage_drives_primary_percentage() {
        let initial = result_from_values(current_values(), "test").unwrap();
        assert_eq!(initial.usage.primary.used_percent, 0.0);
        assert_eq!(
            initial.usage.primary_label.as_deref(),
            Some("Funded credits")
        );
        assert_eq!(
            initial.usage.secondary_label.as_deref(),
            Some("Purchased credits")
        );
        assert_eq!(initial.usage.secondary.as_ref().unwrap().used_percent, 0.0);
        assert_eq!(initial.cost.as_ref().unwrap().limit, Some(15_000_000.0));
        assert_eq!(initial.cost.as_ref().unwrap().balance, Some(15_000_000.0));

        let mut later = current_values();
        later.balance = 8_000_000.0;
        later.bonus_remaining = 0.0;
        later.monthly_spent = 7_000_000.0;
        let result = result_from_values(later, "test").unwrap();
        assert!(
            (result.usage.primary.used_percent - (7_000_000.0 / 15_000_000.0 * 100.0)).abs() < 1e-9
        );
        assert_eq!(result.cost.as_ref().unwrap().used, 7_000_000.0);
        assert!((result.usage.secondary.as_ref().unwrap().used_percent - 20.0).abs() < 1e-9);
    }

    #[test]
    fn funding_breakdown_and_monthly_usage_stay_informational() {
        let result = result_from_values(current_values(), "test").unwrap();
        let funding = result
            .usage
            .extra_rate_windows
            .iter()
            .find(|window| window.id == "funding")
            .unwrap();
        assert!(funding.window.is_informational);
        assert_eq!(
            funding.window.reset_description.as_deref(),
            Some("10M purchased + 5M bonus")
        );
        let bonus = result
            .usage
            .extra_rate_windows
            .iter()
            .find(|window| window.id == "bonus")
            .unwrap();
        assert!(bonus.window.is_informational);
        assert_eq!(
            bonus.window.reset_description.as_deref(),
            Some("5M bonus remaining of 5M")
        );
        assert!(!result.usage.secondary.as_ref().unwrap().is_informational);
    }

    #[test]
    fn funded_credit_usage_drives_floatbar_while_bonus_is_spent_first() {
        let mut values = current_values();
        values.balance = 12_000_000.0;
        values.bonus_remaining = 2_000_000.0;
        values.monthly_spent = 3_000_000.0;
        let result = result_from_values(values, "test").unwrap();
        assert_eq!(
            result.usage.primary_label.as_deref(),
            Some("Funded credits")
        );
        assert!((result.usage.primary.used_percent - 20.0).abs() < 1e-9);
        assert_eq!(
            result.usage.secondary_label.as_deref(),
            Some("Purchased credits")
        );
        assert_eq!(result.usage.secondary.as_ref().unwrap().used_percent, 0.0);
    }

    #[test]
    fn invalid_or_incomplete_funding_fails_closed_to_balance_only() {
        let mut values = current_values();
        values.funded_total = 14_000_000.0;
        assert!(result_from_values(values, "test").is_err());

        let mut no_history = current_values();
        no_history.purchased_total = 0.0;
        no_history.bonus_total = 0.0;
        no_history.funded_total = 0.0;
        let result = result_from_values(no_history, "test").unwrap();
        assert!(result.usage.primary.is_informational);
        assert_eq!(result.cost.as_ref().unwrap().limit, None);
    }

    #[test]
    fn metadata_is_browser_session_specific() {
        let provider = BaiProvider::new();
        assert_eq!(provider.id(), ProviderId::Bai);
        assert_eq!(provider.metadata().display_name, "b.ai");
        assert_eq!(provider.metadata().session_label, "Funded credits");
        assert_eq!(provider.metadata().weekly_label, "Purchased credits");
        assert_eq!(provider.metadata().dashboard_url, Some(DASHBOARD_URL));
        assert!(provider.metadata().supports_credits);
        assert_eq!(
            provider.available_sources(),
            vec![SourceMode::Auto, SourceMode::Web]
        );
        assert_eq!(ProviderId::Bai.cookie_domain(), Some("chat.b.ai"));
    }

    #[test]
    fn compact_point_labels_match_bai_scale() {
        assert_eq!(format_points(15_000_000.0), "15M");
        assert_eq!(format_points(1_250_000.0), "1.25M");
        assert_eq!(format_points(25_000.0), "25K");
    }

    #[test]
    fn fresh_browser_bridge_cache_restores_sanitized_values() {
        let now = DateTime::parse_from_rfc3339("2026-09-20T06:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = r#"{
            "version":1,
            "provider":"bai",
            "observed_at":1789885500,
            "payload":{
                "balance":15000000,
                "bonus_remaining":5000000,
                "monthly_spent":0,
                "purchased_total":10000000,
                "bonus_total":5000000,
                "funded_total":15000000,
                "source":"network"
            }
        }"#;
        assert_eq!(
            values_from_browser_cache_raw(raw, now).unwrap(),
            Some(current_values())
        );
    }

    #[test]
    fn stale_browser_bridge_cache_is_ignored() {
        let now = DateTime::parse_from_rfc3339("2026-09-20T07:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = r#"{
            "version":1,
            "provider":"bai",
            "observed_at":1789885500,
            "payload":{
                "balance":15000000,
                "bonus_remaining":5000000,
                "monthly_spent":0,
                "purchased_total":10000000,
                "bonus_total":5000000,
                "funded_total":15000000,
                "source":"network"
            }
        }"#;
        assert_eq!(values_from_browser_cache_raw(raw, now).unwrap(), None);
    }

    #[test]
    fn auto_bridge_cache_miss_is_transient_not_authentication() {
        let provider = BaiProvider::new();
        let error = browser_bridge_unavailable_error();

        assert_eq!(
            provider.error_state_kind(&error),
            crate::core::ProviderStateKind::Unknown
        );
        assert_eq!(
            provider.last_good_failure_policy_for_error(&error),
            crate::core::LastGoodFailurePolicy::PreserveOnceThenSurface
        );
    }

    #[test]
    fn browser_bridge_cache_rejects_secret_or_unknown_fields() {
        let now = DateTime::parse_from_rfc3339("2026-09-20T06:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = r#"{
            "version":1,
            "provider":"bai",
            "observed_at":1789885500,
            "payload":{
                "balance":15000000,
                "bonus_remaining":5000000,
                "monthly_spent":0,
                "purchased_total":10000000,
                "bonus_total":5000000,
                "funded_total":15000000,
                "source":"network",
                "cookie":"must-not-cross-boundary"
            }
        }"#;
        assert!(values_from_browser_cache_raw(raw, now).is_err());
    }
}
