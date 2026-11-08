//! Read-only Cloud Billing Budget Pub/Sub consumer owned by CodexBar.
//!
//! No Node.js, PowerShell, scheduled task or independent daemon is launched.
//! Notifications are validated before durable save and acknowledged only after
//! the write succeeds. The local observation intentionally contains no token,
//! billing-account ID, subscription name or raw Pub/Sub message.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{DateTime, Datelike, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::VertexAIProvider;

const POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
const ERROR_RETRY_INTERVAL: Duration = Duration::from_secs(3 * 60);
const NOTIFICATION_MAX_AGE_SECS: i64 = 48 * 3600;
const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const MAX_NOTIFICATION_BYTES: usize = 150_000;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

static LAST_POLL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BudgetConfig {
    project_id: String,
    billing_account_id: String,
    budget_id: String,
    budget_display_name: String,
    project_scoped: bool,
    service_id: String,
    currency: String,
    topic: String,
    subscription: String,
    monthly_cap: Option<f64>,
}

fn project_id_valid(project: &str) -> bool {
    let b = project.as_bytes();
    (6..=63).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && b.iter()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || *ch == b'-')
}

impl BudgetConfig {
    pub(super) fn project_id(&self) -> &str {
        &self.project_id
    }

    fn scoped(&self) -> bool {
        let billing = self.billing_account_id.as_bytes();
        let segments: Vec<&str> = self.billing_account_id.split('-').collect();
        let sub_prefix = format!("projects/{}/subscriptions/", self.project_id);
        let topic_prefix = format!("projects/{}/topics/", self.project_id);
        self.project_scoped
            && project_id_valid(&self.project_id)
            && billing.len() == 20
            && segments.len() == 3
            && segments
                .iter()
                .all(|s| s.len() == 6 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            && (8..=128).contains(&self.budget_id.len())
            && self
                .budget_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            && !self.budget_display_name.trim().is_empty()
            && self.budget_display_name.len() <= 256
            && self.service_id.starts_with("services/")
            && self.service_id.len() <= 100
            && self.currency.len() == 3
            && self.currency.bytes().all(|c| c.is_ascii_uppercase())
            && self.topic.starts_with(&topic_prefix)
            && self.topic.len() > topic_prefix.len()
            && self.subscription.starts_with(&sub_prefix)
            && self.subscription.len() > sub_prefix.len()
            && self.monthly_cap.is_none_or(|v| v.is_finite() && v > 0.0)
    }

    fn fingerprint(&self) -> String {
        let hash = Sha256::digest(format!("{}:{}", self.billing_account_id, self.budget_id));
        format!("{hash:x}")[..20].to_owned()
    }

    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self {
            project_id: "sample-project-123".into(),
            billing_account_id: "ABCDEF-123456-ABCDEF".into(),
            budget_id: "budget-demo-1234".into(),
            budget_display_name: "Vertex Budget".into(),
            project_scoped: true,
            service_id: "services/C7E2-9256-1C43".into(),
            currency: "JPY".into(),
            topic: "projects/sample-project-123/topics/billing-events".into(),
            subscription: "projects/sample-project-123/subscriptions/billing-pull".into(),
            monthly_cap: Some(3000.0),
        }
    }
}

fn app_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("CodexBar"))
}

pub(super) fn observation_path() -> Option<PathBuf> {
    Some(app_dir()?.join("vertex-ai-budget-observation.json"))
}

pub(super) fn load_config() -> Result<Option<BudgetConfig>, &'static str> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return Ok(None);
    };
    let canonical = PathBuf::from(&local)
        .join("CodexBar")
        .join("vertex-budget-config.json");
    let path = if canonical.exists() {
        canonical
    } else {
        return Ok(None);
    };
    if std::fs::metadata(&path)
        .map_err(|_| "budget_config_unreadable")?
        .len()
        > MAX_CONFIG_BYTES
    {
        return Err("budget_config_oversize");
    }
    let raw = std::fs::read(&path).map_err(|_| "budget_config_unreadable")?;
    let config: BudgetConfig =
        serde_json::from_slice(&raw).map_err(|_| "budget_config_malformed")?;
    if !config.scoped() {
        return Err("budget_scope_invalid");
    }
    Ok(Some(config))
}

fn observed_at(value: &Value) -> Option<i64> {
    value.get("observed_at")?.as_i64()
}

pub(super) fn last_observation_age_hours(project_id: &str) -> Option<i64> {
    let path = observation_path()?;
    let raw = std::fs::read(path).ok()?;
    if raw.len() > 32 * 1024 {
        return None;
    }
    let value: Value = serde_json::from_slice(&raw).ok()?;
    if value.get("projectId")?.as_str()? != project_id
        || value.get("source")?.as_str()? != "google-cloud-budget-pubsub"
    {
        return None;
    }
    let age = Utc::now().timestamp() - observed_at(&value)?;
    Some(age.max(0) / 3600)
}

fn parse_rfc3339(value: Option<&str>) -> Result<DateTime<Utc>, &'static str> {
    DateTime::parse_from_rfc3339(value.ok_or("timestamp_missing")?)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|_| "timestamp_invalid")
}

pub(super) fn parse_notification(
    message: &Value,
    config: &BudgetConfig,
    now: DateTime<Utc>,
) -> Result<Value, &'static str> {
    if !config.scoped() {
        return Err("scope_not_verified");
    }
    let attributes = message.get("attributes").ok_or("attributes_missing")?;
    if attributes.get("schemaVersion").and_then(Value::as_str) != Some("1.0")
        || attributes.get("billingAccountId").and_then(Value::as_str)
            != Some(config.billing_account_id.as_str())
        || attributes.get("budgetId").and_then(Value::as_str) != Some(config.budget_id.as_str())
    {
        return Err("notification_scope_mismatch");
    }
    let data = message
        .get("data")
        .and_then(Value::as_str)
        .ok_or("data_missing")?;
    if data.len() > 400_000 {
        return Err("data_oversize");
    }
    let publish = parse_rfc3339(message.get("publishTime").and_then(Value::as_str))?;
    let age = now.signed_duration_since(publish).num_seconds();
    if !(-60..=NOTIFICATION_MAX_AGE_SECS).contains(&age) {
        return Err("notification_stale");
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| "data_invalid_base64")?;
    if decoded.len() > MAX_NOTIFICATION_BYTES {
        return Err("payload_oversize");
    }
    let payload: Value = serde_json::from_slice(&decoded).map_err(|_| "payload_invalid_json")?;
    if payload.get("budgetAmountType").and_then(Value::as_str) != Some("SPECIFIED_AMOUNT")
        || payload.get("budgetDisplayName").and_then(Value::as_str)
            != Some(config.budget_display_name.as_str())
        || payload.get("currencyCode").and_then(Value::as_str) != Some(config.currency.as_str())
    {
        return Err("budget_identity_mismatch");
    }
    let used = payload
        .get("costAmount")
        .and_then(Value::as_f64)
        .ok_or("cost_missing")?;
    let announced = payload
        .get("budgetAmount")
        .and_then(Value::as_f64)
        .ok_or("budget_amount_missing")?;
    let limit = config.monthly_cap.unwrap_or(announced);
    if !used.is_finite()
        || used < 0.0
        || !announced.is_finite()
        || announced <= 0.0
        || !limit.is_finite()
        || limit <= 0.0
    {
        return Err("amount_invalid");
    }
    let start = parse_rfc3339(payload.get("costIntervalStart").and_then(Value::as_str))?;
    if start > publish
        || start.year() != publish.year()
        || start.month() != publish.month()
        || start.day() > 2
    {
        return Err("period_invalid");
    }
    Ok(json!({
        "version": 1,
        "provider": "vertex-ai",
        "source": "google-cloud-budget-pubsub",
        "projectId": config.project_id,
        "scope": "single_project",
        "budgetFingerprint": config.fingerprint(),
        "observed_at": publish.timestamp(),
        "period_start": start.to_rfc3339(),
        "currency": config.currency,
        "used": used,
        "limit": limit,
        "budget_amount": announced,
        "usedPercent": (used / limit * 10000.0).round() / 100.0,
        "remaining": (limit - used).max(0.0),
        "live_eligibility": false
    }))
}

fn should_replace(previous: &Value, next: &Value) -> Result<bool, &'static str> {
    if previous.get("projectId") != next.get("projectId")
        || previous.get("budgetFingerprint") != next.get("budgetFingerprint")
    {
        return Err("existing_budget_scope_mismatch");
    }
    let previous_time = observed_at(previous).ok_or("previous_observation_invalid")?;
    Ok(observed_at(next).ok_or("observation_invalid")? >= previous_time)
}

async fn save_observation(next: &Value, path: &Path) -> Result<(), &'static str> {
    match tokio::fs::read(path).await {
        Ok(previous) => {
            if previous.len() > 32 * 1024 {
                return Err("existing_observation_oversize");
            }
            let old: Value =
                serde_json::from_slice(&previous).map_err(|_| "existing_observation_malformed")?;
            if !should_replace(&old, next)? {
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("existing_observation_read_failed"),
    }
    let parent = path.parent().ok_or("observation_path_invalid")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|_| "observation_directory_failed")?;
    let temp_path = parent.join(format!(".vertex-budget-{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(next).map_err(|_| "observation_serialize_failed")?;
    tokio::fs::write(&temp_path, bytes)
        .await
        .map_err(|_| "observation_write_failed")?;
    let result = tokio::fs::rename(&temp_path, path).await;
    if result.is_err() {
        drop(tokio::fs::remove_file(&temp_path).await);
    }
    result.map_err(|_| "observation_replace_failed")
}

async fn google_json(
    client: &reqwest::Client,
    token: &str,
    quota_project: Option<&str>,
    method: reqwest::Method,
    url: &str,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Value, &'static str> {
    let mut request = client
        .request(method, url)
        .bearer_auth(token)
        .timeout(timeout);
    if let Some(project_id) = quota_project {
        request = request.header("x-goog-user-project", project_id);
    }
    if let Some(value) = body {
        request = request.json(&value);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "cloud_poll_request_timeout"
        } else {
            "cloud_http_unavailable"
        }
    })?;
    match response.status() {
        reqwest::StatusCode::UNAUTHORIZED => return Err("cloud_auth_expired"),
        reqwest::StatusCode::FORBIDDEN => return Err("cloud_permission_denied"),
        status if !status.is_success() => return Err("cloud_http_failed"),
        _ => {}
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err("cloud_response_oversize");
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| "cloud_response_unavailable")?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err("cloud_response_oversize");
    }
    serde_json::from_slice(&bytes).map_err(|_| "cloud_response_invalid_json")
}

fn verify_live_budget(
    budget: &Value,
    config: &BudgetConfig,
    project_number: &str,
) -> Result<(), &'static str> {
    let projects = budget
        .pointer("/budgetFilter/projects")
        .and_then(Value::as_array)
        .ok_or("live_budget_project_missing")?;
    let services = budget
        .pointer("/budgetFilter/services")
        .and_then(Value::as_array)
        .ok_or("live_budget_service_missing")?;
    if budget.get("name").and_then(Value::as_str)
        != Some(
            format!(
                "billingAccounts/{}/budgets/{}",
                config.billing_account_id, config.budget_id
            )
            .as_str(),
        )
        || budget.get("displayName").and_then(Value::as_str)
            != Some(config.budget_display_name.as_str())
        || budget
            .pointer("/budgetFilter/calendarPeriod")
            .and_then(Value::as_str)
            != Some("MONTH")
        || projects.len() != 1
        || projects[0].as_str() != Some(format!("projects/{project_number}").as_str())
        || services.len() != 1
        || services[0].as_str() != Some(config.service_id.as_str())
        || budget
            .pointer("/amount/specifiedAmount/currencyCode")
            .and_then(Value::as_str)
            != Some(config.currency.as_str())
        || budget
            .pointer("/notificationsRule/pubsubTopic")
            .and_then(Value::as_str)
            != Some(config.topic.as_str())
    {
        return Err("live_budget_scope_mismatch");
    }
    Ok(())
}

async fn adc_token(provider: &VertexAIProvider) -> Result<String, &'static str> {
    // Require ADC's in-process OAuth refresh; no gcloud subprocess fallback.
    let path = VertexAIProvider::get_gcloud_config_path().ok_or("adc_not_configured")?;
    let contents = tokio::fs::read(&path)
        .await
        .map_err(|_| "adc_not_configured")?;
    if contents.len() > 128 * 1024 {
        return Err("adc_config_oversize");
    }
    let value: Value = serde_json::from_slice(&contents).map_err(|_| "adc_config_invalid")?;
    if value.get("refresh_token").and_then(Value::as_str).is_none() {
        return Err("adc_refresh_token_missing");
    }
    provider
        .get_access_token()
        .await
        .map_err(|_| "adc_refresh_failed")
}

/// Called only by the existing provider refresh path. Fifteen-minute
/// single-flight pacing avoids a separate timer or daemon.
pub(super) async fn refresh_budget(
    provider: &VertexAIProvider,
    config: &BudgetConfig,
) -> Result<&'static str, &'static str> {
    let gate = LAST_POLL.get_or_init(|| Mutex::new(None));
    let mut last = gate.lock().await;
    let now = Instant::now();
    if last.is_some_and(|at| now.duration_since(at) < POLL_INTERVAL) {
        return Ok("recently_polled");
    }
    // Keep the lock across I/O. A second refresh waits for this attempt
    // rather than starting its own Pub/Sub pull.
    let result = tokio::time::timeout(
        Duration::from_secs(28),
        refresh_budget_once(provider, config),
    )
    .await
    .map_err(|_| "cloud_poll_timed_out")
    .and_then(|value| value);
    let next_interval = if result.is_ok() {
        POLL_INTERVAL
    } else {
        ERROR_RETRY_INTERVAL
    };
    *last = Instant::now().checked_sub(POLL_INTERVAL - next_interval);
    result
}

async fn refresh_budget_once(
    provider: &VertexAIProvider,
    config: &BudgetConfig,
) -> Result<&'static str, &'static str> {
    let token = adc_token(provider).await?;
    let client = crate::core::credentialed_http_client_builder()
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|_| "cloud_client_failed")?;
    let project = google_json(
        &client,
        &token,
        None,
        reqwest::Method::GET,
        &format!(
            "https://cloudresourcemanager.googleapis.com/v1/projects/{}",
            config.project_id
        ),
        None,
        Duration::from_secs(12),
    )
    .await
    .map_err(|error| match error {
        "cloud_permission_denied" => "cloud_project_permission_denied",
        _ => error,
    })?;
    let number = project
        .get("projectNumber")
        .and_then(Value::as_str)
        .ok_or("cloud_project_number_missing")?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err("cloud_project_number_invalid");
    }
    let budget = google_json(
        &client,
        &token,
        Some(&config.project_id),
        reqwest::Method::GET,
        &format!(
            "https://billingbudgets.googleapis.com/v1/billingAccounts/{}/budgets/{}",
            config.billing_account_id, config.budget_id
        ),
        None,
        Duration::from_secs(12),
    )
    .await
    .map_err(|error| match error {
        "cloud_permission_denied" => "cloud_budget_permission_denied",
        _ => error,
    })?;
    verify_live_budget(&budget, config, number)?;

    let endpoint = format!("https://pubsub.googleapis.com/v1/{}", config.subscription);
    let pulled = google_json(
        &client,
        &token,
        Some(&config.project_id),
        reqwest::Method::POST,
        &format!("{endpoint}:pull"),
        Some(json!({"maxMessages":10})),
        Duration::from_secs(9),
    )
    .await;
    let pulled = match pulled {
        Ok(value) => value,
        // Synchronous pull may long-poll on an empty subscription.
        // A timeout without a response is not evidence of broken billing.
        Err("cloud_poll_request_timeout") => return Ok("awaiting_notification"),
        Err("cloud_permission_denied") => return Err("cloud_pubsub_permission_denied"),
        Err(error) => return Err(error),
    };
    let messages = match pulled.get("receivedMessages") {
        Some(value) => value.as_array().ok_or("pubsub_messages_invalid")?,
        None => return Ok("awaiting_notification"),
    };
    if messages.len() > 10 {
        return Err("pubsub_messages_oversize");
    }
    let output = observation_path().ok_or("observation_path_unavailable")?;
    let mut saved = false;
    for envelope in messages {
        let Some(ack_id) = envelope.get("ackId").and_then(Value::as_str) else {
            continue;
        };
        if ack_id.is_empty() || ack_id.len() > 4096 {
            continue;
        }
        let Some(message) = envelope.get("message") else {
            continue;
        };
        // Invalid and out-of-scope messages remain unacknowledged.
        let Ok(observation) = parse_notification(message, config, Utc::now()) else {
            continue;
        };
        save_observation(&observation, &output).await?;
        google_json(
            &client,
            &token,
            Some(&config.project_id),
            reqwest::Method::POST,
            &format!("{endpoint}:acknowledge"),
            Some(json!({"ackIds":[ack_id]})),
            Duration::from_secs(10),
        )
        .await?;
        saved = true;
    }
    Ok(if saved {
        "notification_processed"
    } else {
        "awaiting_notification"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_scope_rejects_other_projects_or_services() {
        let config = BudgetConfig::for_test();
        let valid = json!({
            "name": format!("billingAccounts/{}/budgets/{}",config.billing_account_id,config.budget_id),
            "displayName":config.budget_display_name,
            "budgetFilter":{"calendarPeriod":"MONTH","projects":["projects/123456789"],"services":[config.service_id]},
            "amount":{"specifiedAmount":{"currencyCode":"JPY"}},
            "notificationsRule":{"pubsubTopic":config.topic}
        });
        assert!(config.scoped());
        assert!(verify_live_budget(&valid, &config, "123456789").is_ok());
        let mut bad = valid;
        bad["budgetFilter"]["projects"][0] = json!("projects/another");
        assert!(verify_live_budget(&bad, &config, "123456789").is_err());
    }

    #[test]
    fn parses_scoped_pubsub_message_without_sensitive_fields() {
        let config = BudgetConfig::for_test();
        let now = DateTime::parse_from_rfc3339("2026-11-09T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = json!({"costAmount":420.0,"budgetAmount":3000.0,"budgetAmountType":"SPECIFIED_AMOUNT",
            "currencyCode":"JPY","costIntervalStart":"2026-11-01T08:00:00Z",
            "budgetDisplayName":config.budget_display_name});
        let msg = json!({"attributes":{"schemaVersion":"1.0","billingAccountId":config.billing_account_id,
             "budgetId":config.budget_id},
             "publishTime":"2026-11-09T00:30:00Z",
             "data":base64::engine::general_purpose::STANDARD.encode(raw.to_string())});
        let observation = parse_notification(&msg, &config, now).unwrap();
        assert_eq!(observation["used"], json!(420.0));
        assert_eq!(observation["limit"], json!(3000.0));
        assert_eq!(observation["usedPercent"], json!(14.0));
        let serialized = observation.to_string();
        assert!(!serialized.contains(&config.billing_account_id));
        assert!(!serialized.contains(&config.subscription));
        assert!(!serialized.contains("budget-demo-1234"));
        assert_eq!(should_replace(&observation, &observation), Ok(true));
        let mut older = observation.clone();
        older["observed_at"] = json!(now.timestamp() - 3600);
        assert_eq!(should_replace(&observation, &older), Ok(false));
    }
}
