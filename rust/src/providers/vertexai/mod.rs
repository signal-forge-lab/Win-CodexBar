//! Vertex AI provider implementation
//!
//! Fetches usage data from Google Cloud Vertex AI
//! Uses Google Cloud credentials for authentication

mod budget_poller;
mod token_refresher;

// Re-exports for OAuth token refresh
#[allow(
    unused_imports,
    reason = "imports needed for future VertexAI provider wiring"
)]
pub use token_refresher::{RefreshError, VertexAIOAuthCredentials, VertexAITokenRefresher};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Utc};
use std::path::PathBuf;

use crate::core::{
    CostSnapshot, FetchContext, Provider, ProviderError, ProviderFetchResult, ProviderId,
    RateWindow, SourceMode, UsageSnapshot,
};

/// Sanitized, project-scoped Cloud Billing budget observation produced by the
/// built-in CodexBar Pub/Sub consumer. A stale reading is NOT a zero-percent
/// budget, and tokens or raw notifications never enter this file.
fn parse_budget_observation(
    raw: &str,
    project_id: &str,
    now: DateTime<Utc>,
) -> Option<ProviderFetchResult> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    if value.get("version")?.as_u64()? != 1
        || value.get("provider")?.as_str()? != "vertex-ai"
        || value.get("source")?.as_str()? != "google-cloud-budget-pubsub"
        || value.get("scope")?.as_str()? != "single_project"
        || value.get("projectId")?.as_str()? != project_id
        || value.get("live_eligibility")?.as_bool()?
    {
        return None;
    }
    let observed = DateTime::<Utc>::from_timestamp(value.get("observed_at")?.as_i64()?, 0)?;
    let age = now.signed_duration_since(observed).num_seconds();
    if !(-60..=48 * 3600).contains(&age) {
        return None;
    }
    let period = DateTime::parse_from_rfc3339(value.get("period_start")?.as_str()?)
        .ok()?
        .with_timezone(&Utc);
    if period.year() != now.year() || period.month() != now.month() || period.day() > 2 {
        return None;
    }
    let currency = value.get("currency")?.as_str()?;
    if !matches!(currency, "JPY" | "USD" | "EUR" | "GBP") {
        return None;
    }
    let used = value.get("used")?.as_f64()?;
    let limit = value.get("limit")?.as_f64()?;
    if !used.is_finite() || used < 0.0 || !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let mut usage = UsageSnapshot::new(RateWindow::new(used / limit * 100.0))
        .with_login_method("Vertex AI: Cloud Billing budget (delayed)");
    usage.updated_at = observed;
    let mut cost = CostSnapshot::new(used, currency, "Monthly").with_limit(limit);
    cost.updated_at = observed;
    cost.always_visible = true;
    Some(
        ProviderFetchResult::new(usage, "billing-budget")
            .with_cost(cost)
            .with_non_authoritative_pace(),
    )
}

fn read_budget_observation(project_id: &str) -> Option<ProviderFetchResult> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let path = PathBuf::from(local)
        .join("CodexBar")
        .join("vertex-ai-budget-observation.json");
    if std::fs::metadata(&path).ok()?.len() > 32 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    parse_budget_observation(&text, project_id, Utc::now())
}

/// Vertex AI provider
#[derive(Default)]
pub struct VertexAIProvider;

impl VertexAIProvider {
    pub fn new() -> Self {
        Self
    }

    /// Get Google Cloud credentials path
    fn get_gcloud_config_path() -> Option<PathBuf> {
        // Check GOOGLE_APPLICATION_CREDENTIALS env var first
        if let Ok(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
            return Some(PathBuf::from(path));
        }

        // Default gcloud config location
        #[cfg(target_os = "windows")]
        {
            dirs::config_dir().map(|p| {
                p.join("gcloud")
                    .join("application_default_credentials.json")
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            dirs::home_dir().map(|p| {
                p.join(".config")
                    .join("gcloud")
                    .join("application_default_credentials.json")
            })
        }
    }

    /// Find gcloud CLI
    fn which_gcloud() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        let per_user = std::env::var_os("LOCALAPPDATA").map(|root| {
            PathBuf::from(root)
                .join("Google")
                .join("Cloud SDK")
                .join("google-cloud-sdk")
                .join("bin")
                .join("gcloud.cmd")
        });
        let possible_paths = [
            which::which("gcloud").ok(),
            #[cfg(target_os = "windows")]
            per_user,
            #[cfg(target_os = "windows")]
            Some(PathBuf::from(
                "C:\\Program Files (x86)\\Google\\Cloud SDK\\google-cloud-sdk\\bin\\gcloud.cmd",
            )),
            #[cfg(target_os = "windows")]
            Some(PathBuf::from(
                "C:\\Users\\Public\\google-cloud-sdk\\bin\\gcloud.cmd",
            )),
            #[cfg(not(target_os = "windows"))]
            None,
        ];

        possible_paths.into_iter().flatten().find(|p| p.exists())
    }

    /// Read access token from gcloud config
    async fn get_access_token(&self) -> Result<String, ProviderError> {
        let creds_path = Self::get_gcloud_config_path().ok_or_else(|| {
            ProviderError::NotInstalled("Google Cloud credentials not found".to_string())
        })?;

        if creds_path.exists() {
            let content = tokio::fs::read_to_string(&creds_path)
                .await
                .map_err(|e| ProviderError::Other(e.to_string()))?;

            let json: serde_json::Value =
                serde_json::from_str(&content).map_err(|e| ProviderError::Parse(e.to_string()))?;

            // Check for refresh token flow
            if let Some(refresh_token) = json.get("refresh_token").and_then(|v| v.as_str()) {
                let client_id = json
                    .get("client_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let client_secret = json
                    .get("client_secret")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                return self
                    .refresh_access_token(refresh_token, client_id, client_secret)
                    .await;
            }
        }

        // Try running gcloud auth print-access-token
        if let Some(gcloud) = Self::which_gcloud() {
            #[cfg(windows)]
            const CREATE_NO_WINDOW: u32 = 0x08000000;

            let mut cmd = tokio::process::Command::new(gcloud);
            cmd.args(["auth", "print-access-token"]);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);

            let output = cmd
                .output()
                .await
                .map_err(|e| ProviderError::Other(e.to_string()))?;

            if output.status.success() {
                let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !token.is_empty() {
                    return Ok(token);
                }
            }
        }

        Err(ProviderError::AuthRequired)
    }

    async fn refresh_access_token(
        &self,
        refresh_token: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<String, ProviderError> {
        let client = reqwest::Client::new();

        let resp = client
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("refresh_token", refresh_token),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(ProviderError::AuthRequired);
        }

        let body = resp
            .bytes()
            .await
            .map_err(|e| ProviderError::Parse(e.to_string()))?;
        parse_access_token_response(&body)
    }

    /// Fetch usage via Vertex AI API
    async fn fetch_via_web(&self) -> Result<UsageSnapshot, ProviderError> {
        let token = self.get_access_token().await?;

        let client = crate::core::credentialed_http_client_builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ProviderError::Other(e.to_string()))?;

        // Get project ID from config
        let project_id = self
            .get_project_id()
            .await
            .unwrap_or_else(|_| "unknown".to_string());

        // Vertex AI billing/quota API
        let resp = client
            .get(format!(
                "https://cloudresourcemanager.googleapis.com/v1/projects/{}",
                project_id
            ))
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await?;

        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ProviderError::AuthRequired);
        }
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(ProviderError::Other(
                "Vertex AI request was forbidden.".to_string(),
            ));
        }
        if resp.status().is_success() {
            let json: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| ProviderError::Parse(e.to_string()))?;
            self.parse_usage_response(&json, &project_id)
        } else {
            // Preserve the existing non-transport fallback for HTTP responses;
            // only request transport failures reach last-good retention.
            Ok(
                UsageSnapshot::new(RateWindow::informational("Billing not observed"))
                    .with_login_method(format!("Vertex AI ({})", project_id)),
            )
        }
    }

    async fn get_project_id(&self) -> Result<String, ProviderError> {
        // Check GOOGLE_CLOUD_PROJECT env var
        if let Ok(project) = std::env::var("GOOGLE_CLOUD_PROJECT") {
            return Ok(project);
        }

        // Current Cloud SDK stores named configurations under
        // %APPDATA%/gcloud/configurations rather than a root properties file.
        // Ask the CLI for the active project before consulting legacy paths.
        if let Some(gcloud) = Self::which_gcloud() {
            #[cfg(windows)]
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            let mut cmd = tokio::process::Command::new(gcloud);
            cmd.args(["config", "get-value", "project"]);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(output) = cmd.output().await
                && output.status.success()
            {
                let project = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !project.is_empty()
                    && project != "(unset)"
                    && project
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Ok(project);
                }
            }
        }

        // Try to read from gcloud config
        #[cfg(target_os = "windows")]
        let config_path = dirs::config_dir().map(|p| p.join("gcloud").join("properties"));
        #[cfg(not(target_os = "windows"))]
        let config_path =
            dirs::home_dir().map(|p| p.join(".config").join("gcloud").join("properties"));

        if let Some(path) = config_path
            && path.exists()
        {
            let content = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| ProviderError::Other(e.to_string()))?;

            for line in content.lines() {
                if line.starts_with("project")
                    && let Some(proj) = line.split('=').nth(1)
                {
                    return Ok(proj.trim().to_string());
                }
            }
        }

        Err(ProviderError::Other("Project ID not found".to_string()))
    }

    fn parse_usage_response(
        &self,
        json: &serde_json::Value,
        project_id: &str,
    ) -> Result<UsageSnapshot, ProviderError> {
        // Parse project info - actual usage would require Cloud Billing API
        let project_name = json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(project_id);

        let usage = UsageSnapshot::new(RateWindow::informational("Billing not observed"))
            .with_login_method(format!("Vertex AI ({})", project_name));

        Ok(usage)
    }

    /// Probe CLI for detection
    async fn probe_cli(&self) -> Result<UsageSnapshot, ProviderError> {
        let gcloud = Self::which_gcloud().ok_or_else(|| {
            ProviderError::NotInstalled(
                "gcloud CLI not found. Install from https://cloud.google.com/sdk".to_string(),
            )
        })?;

        if gcloud.exists() {
            let project = self.get_project_id().await.ok();
            let label = if let Some(p) = project {
                format!("Vertex AI ({})", p)
            } else {
                "Vertex AI (installed)".to_string()
            };

            let usage = UsageSnapshot::new(RateWindow::informational("Billing not observed"))
                .with_login_method(&label);
            Ok(usage)
        } else {
            Err(ProviderError::NotInstalled("gcloud not found".to_string()))
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct TokenRefreshResponse {
    access_token: Option<String>,
}

fn parse_access_token_response(body: &[u8]) -> Result<String, ProviderError> {
    let response: TokenRefreshResponse =
        serde_json::from_slice(body).map_err(|e| ProviderError::Parse(e.to_string()))?;
    response
        .access_token
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| ProviderError::Parse("No access_token in response".to_string()))
}

#[async_trait]
impl Provider for VertexAIProvider {
    fn id(&self) -> ProviderId {
        ProviderId::VertexAI
    }

    fn retains_last_good_on_transport_failure(&self) -> bool {
        true
    }

    async fn fetch_usage(&self, ctx: &FetchContext) -> Result<ProviderFetchResult, ProviderError> {
        tracing::debug!("Fetching Vertex AI usage");

        if matches!(ctx.source_mode, SourceMode::Auto | SourceMode::Web) {
            match budget_poller::load_config() {
                Ok(Some(config)) => {
                    let polling = budget_poller::refresh_budget(self, &config).await;
                    if let Some(result) = read_budget_observation(config.project_id()) {
                        return Ok(result);
                    }
                    let status = match polling {
                        Err(
                            "cloud_auth_expired"
                            | "adc_not_configured"
                            | "adc_refresh_token_missing"
                            | "adc_refresh_failed",
                        ) => "Cloud Billing authentication unavailable".to_string(),
                        Err("cloud_project_permission_denied") => {
                            "Cloud project access denied".to_string()
                        }
                        Err("cloud_budget_permission_denied") => {
                            "Cloud Billing budget access denied".to_string()
                        }
                        Err("cloud_pubsub_permission_denied") => {
                            "Cloud Billing subscription access denied".to_string()
                        }
                        Err("cloud_permission_denied") => {
                            "Cloud Billing permission denied".to_string()
                        }
                        Err("live_budget_scope_mismatch") => {
                            "Cloud Billing budget scope mismatch".to_string()
                        }
                        Err(_) => "Cloud Billing sync unavailable".to_string(),
                        Ok(_) => {
                            match budget_poller::last_observation_age_hours(config.project_id()) {
                                Some(hours) => {
                                    format!("Cloud Billing observation stale ({hours}h ago)")
                                }
                                None => "Awaiting Cloud Billing budget notification".to_string(),
                            }
                        }
                    };
                    let usage = UsageSnapshot::new(RateWindow::informational(status))
                        .with_login_method("Vertex AI: Cloud Billing budget (delayed)");
                    return Ok(ProviderFetchResult::new(usage, "billing-pending")
                        .with_non_authoritative_pace());
                }
                Err(_) => {
                    let usage = UsageSnapshot::new(RateWindow::informational(
                        "Cloud Billing budget configuration invalid",
                    ))
                    .with_login_method("Vertex AI: Cloud Billing");
                    return Ok(ProviderFetchResult::new(usage, "billing-config"));
                }
                Ok(None) => {}
            }
        }
        match ctx.source_mode {
            SourceMode::Auto => {
                match self.fetch_via_web().await {
                    Ok(usage) => return Ok(ProviderFetchResult::new(usage, "web")),
                    Err(error) if error.is_transport_failure() => return Err(error),
                    Err(_) => {}
                }
                let usage = self.probe_cli().await?;
                Ok(ProviderFetchResult::new(usage, "cli"))
            }
            SourceMode::Web => {
                let usage = self.fetch_via_web().await?;
                Ok(ProviderFetchResult::new(usage, "web"))
            }
            SourceMode::Cli => {
                let usage = self.probe_cli().await?;
                Ok(ProviderFetchResult::new(usage, "cli"))
            }
            SourceMode::OAuth => Err(ProviderError::UnsupportedSource(SourceMode::OAuth)),
        }
    }

    fn available_sources(&self) -> Vec<SourceMode> {
        vec![SourceMode::Auto, SourceMode::Web, SourceMode::Cli]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::LastGoodFailurePolicy;

    #[test]
    fn embedded_budget_poller_rejects_out_of_scope_notifications() {
        let config = budget_poller::BudgetConfig::for_test();
        let message = serde_json::json!({"attributes":{"schemaVersion":"1.0","budgetId":"another-budget"},"data":"e30=","publishTime":"2026-11-09T00:00:00Z"});
        assert!(budget_poller::parse_notification(&message, &config, Utc::now()).is_err());
    }

    #[test]
    fn project_scoped_budget_observation_supports_spend_and_limit() {
        let now = DateTime::parse_from_rfc3339("2026-10-29T13:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let value = serde_json::json!({
            "version": 1,
            "provider": "vertex-ai",
            "source": "google-cloud-budget-pubsub",
            "scope": "single_project",
            "projectId": "sample-project-123",
            "live_eligibility": false,
            "observed_at": now.timestamp() - 1200,
            "period_start": "2026-10-01T08:00:00Z",
            "currency": "JPY",
            "used": 420.0,
            "limit": 1500.0
        });
        let raw = value.to_string();
        let result = parse_budget_observation(&raw, "sample-project-123", now).unwrap();
        let cost = result.cost.unwrap();
        assert_eq!(cost.used, 420.0);
        assert_eq!(cost.limit, Some(1500.0));
        assert_eq!(cost.currency_code, "JPY");
        assert!(!result.pace_authoritative);
        assert!(parse_budget_observation(&raw, "different-project-12", now).is_none());
        let stale = now + chrono::Duration::hours(50);
        assert!(parse_budget_observation(&raw, "sample-project-123", stale).is_none());
        assert!(
            parse_budget_observation(&raw, "sample-project-123", now - chrono::Duration::days(31))
                .is_none()
        );
        let invalid = value
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, val)| (key.to_string(), val.clone()))
            .collect::<serde_json::Map<String, serde_json::Value>>();
        let mut invalid = serde_json::Value::Object(invalid);
        invalid["used"] = serde_json::json!(-1);
        assert!(
            parse_budget_observation(&invalid.to_string(), "sample-project-123", now).is_none()
        );
    }

    #[test]
    fn access_token_response_accepts_usable_token() {
        let token = parse_access_token_response(br#"{"access_token":"new-token"}"#)
            .expect("valid token response");
        assert_eq!(token, "new-token");
    }

    #[test]
    fn access_token_response_rejects_missing_token() {
        let result = parse_access_token_response(br#"{"expires_in":600}"#);
        assert!(matches!(
            result,
            Err(ProviderError::Parse(message)) if message == "No access_token in response"
        ));
    }

    #[test]
    fn access_token_response_rejects_empty_or_whitespace_token() {
        for body in [
            br#"{"access_token":""}"#.as_slice(),
            br#"{"access_token":" \t\n "}"#.as_slice(),
        ] {
            let result = parse_access_token_response(body);
            assert!(matches!(
                result,
                Err(ProviderError::Parse(message)) if message == "No access_token in response"
            ));
        }
    }

    #[test]
    fn access_token_response_rejects_malformed_json() {
        assert!(matches!(
            parse_access_token_response(b"not-json"),
            Err(ProviderError::Parse(message)) if !message.is_empty()
        ));
    }

    #[test]
    fn transport_policy_replaces_free_form_wrappers() {
        let provider = VertexAIProvider::new();
        assert_eq!(
            provider.last_good_failure_policy_for_error(&ProviderError::Timeout),
            LastGoodFailurePolicy::Preserve
        );
        assert_eq!(
            provider.last_good_failure_policy_for_error(&ProviderError::Other(
                "Network error: arbitrary wrapper".to_string(),
            )),
            LastGoodFailurePolicy::Replace
        );
    }
}
