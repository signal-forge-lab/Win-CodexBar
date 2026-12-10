//! Google Flow's experimental, read-only credit balance RPC.
//! Only a user-configured Flow session is accepted. No browser launch,
//! other provider credentials, redirects, or inferred quota percentages.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT, CONTENT_TYPE, COOKIE, HeaderValue, ORIGIN, REFERER},
};
use serde_json::{Value, json};
use std::time::Duration;

use crate::core::{
    FetchContext, ManualEmptyCookiePolicy, Provider, ProviderDisplayDetail, ProviderError,
    ProviderFetchResult, ProviderId, ProviderMetadata, RateWindow, SourceMode, UsageSnapshot,
};
use crate::providers::{BoundedBodyError, normalize_cookie_header, read_bounded_response};

const ORIGIN_URL: &str = "https://flow.google.com";
const DASHBOARD: &str = "https://flow.google.com/";
const RPC: &str = "nzlxg";
const ACTIVITY: &str = "https://one.google.com/ai/activity?utm_source=flow&hl=ja";
const ONE_COOKIE: &str = "CODEXBAR_FLOW_GOOGLE_ONE_COOKIE_HEADER";
const RPC_PATH: &str = "/_/AiSandboxAngularFrontend/data/batchexecute";
const MAX_BODY: usize = 1024 * 1024;

pub struct FlowProvider {
    metadata: ProviderMetadata,
    client: Option<Client>,
    base_url: String,
}

impl Default for FlowProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl FlowProvider {
    pub fn new() -> Self {
        Self::with_base_url(ORIGIN_URL)
    }

    fn with_base_url(base_url: &str) -> Self {
        Self {
            base_url: base_url.to_owned(),
            metadata: ProviderMetadata {
                id: ProviderId::Flow,
                display_name: "Google Flow",
                session_label: "Credits",
                weekly_label: "Balance",
                supports_opus: false,
                supports_credits: false,
                default_enabled: false,
                is_primary: false,
                dashboard_url: Some(ACTIVITY),
                status_page_url: None,
                tertiary_label_key: None,
            },
            client: crate::core::credentialed_http_client_builder()
                .cookie_store(false)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .ok(),
        }
    }
}

#[async_trait]
impl Provider for FlowProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Flow
    }
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }
    fn available_sources(&self) -> Vec<SourceMode> {
        vec![SourceMode::Auto, SourceMode::Web]
    }
    fn supports_web(&self) -> bool {
        true
    }
    fn manual_empty_cookie_policy(&self) -> ManualEmptyCookiePolicy {
        ManualEmptyCookiePolicy::FailClosedWeb
    }
    fn owns_browser_cookie_resolution(&self) -> bool {
        true
    }

    async fn fetch_usage(&self, ctx: &FetchContext) -> Result<ProviderFetchResult, ProviderError> {
        if !matches!(ctx.source_mode, SourceMode::Auto | SourceMode::Web) {
            return Err(ProviderError::UnsupportedSource(ctx.source_mode));
        }
        if let Ok(raw) = std::env::var(ONE_COOKIE) {
            return self.fetch_activity(ACTIVITY, &raw).await;
        }
        if ctx.manual_cookie_missing {
            return Err(missing_session());
        }
        let raw = ctx
            .manual_cookie_header
            .as_deref()
            .ok_or_else(missing_session)?;
        let cookie = normalize_cookie_header(raw).ok_or_else(missing_session)?;
        let mut cookie = HeaderValue::from_str(&cookie).map_err(|_| missing_session())?;
        cookie.set_sensitive(true);
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| ProviderError::Other("Could not initialize Flow HTTP client.".into()))?;
        let html = body(
            client
                .get(format!("{}/", self.base_url))
                .query(&[("authuser", "0")])
                .header(ACCEPT, "text/html")
                .header(COOKIE, cookie.clone())
                .send()
                .await?,
        )
        .await?;
        // Candidate bootstrap fields from Google Developer Program; Flow's
        // authenticated bootstrap remains unverified. Never guess a token.
        let token = page_value(&html, "SNlM0e").ok_or_else(bootstrap_error)?;
        let account = page_value(&html, "oPEP7c").ok_or_else(bootstrap_error)?;
        let request = json!([[[RPC, "[]", null, "generic"]]]).to_string();
        let response = client
            .post(format!("{}{RPC_PATH}", self.base_url))
            .query(&[
                ("rpcids", RPC),
                ("source-path", "/"),
                ("hl", "en"),
                ("authuser", "0"),
                ("rt", "c"),
            ])
            .header(ORIGIN, ORIGIN_URL)
            .header(REFERER, DASHBOARD)
            .header(COOKIE, cookie)
            .header(
                CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=UTF-8",
            )
            .form(&[("f.req", request.as_str()), ("at", token.as_str())])
            .send()
            .await?;
        let (remaining, reset) = parse_rpc(&body(response).await?)?;
        Ok(build_result(remaining, reset, &account))
    }
}

impl FlowProvider {
    async fn fetch_activity(
        &self,
        url: &str,
        raw: &str,
    ) -> Result<ProviderFetchResult, ProviderError> {
        let sign_in = || ProviderError::BrowserSignInRequired {
            message: "Configure a Google One activity session for Flow.".into(),
            sign_in_url: ACTIVITY.into(),
        };
        let header = normalize_cookie_header(raw).ok_or_else(sign_in)?;
        let mut header = HeaderValue::from_str(&header).map_err(|_| sign_in())?;
        header.set_sensitive(true);
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| ProviderError::Other("Could not initialize Flow HTTP client.".into()))?;
        let response = client
            .get(url)
            .header(ACCEPT, "text/html")
            .header(COOKIE, header)
            .send()
            .await?;
        if response.status().is_redirection()
            || matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
            )
        {
            return Err(sign_in());
        }
        let remaining = activity_balance(&bounded_body(response, 4 * MAX_BODY).await?)?;
        let primary = RateWindow::informational(format!("{remaining} credits remaining"))
            .hidden_on_card()
            .with_description_as_detail();
        let usage = UsageSnapshot::new(primary)
            .with_primary_label("Credits")
            .with_login_method("Google One session");
        Ok(
            ProviderFetchResult::new(usage, "web").with_display_details(
                ProviderDisplayDetail::new("remaining", "Remaining credits", remaining.to_string()),
            ),
        )
    }
}

fn activity_balance(html: &str) -> Result<u64, ProviderError> {
    let doc = scraper::Html::parse_document(html);
    let mut visible = String::new();
    for node in doc.root_element().descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        if node
            .ancestors()
            .filter_map(|n| n.value().as_element())
            .any(|e| {
                matches!(
                    e.name(),
                    "head" | "script" | "style" | "template" | "noscript"
                ) || e.attr("hidden").is_some()
            })
        {
            continue;
        }
        visible.push(' ');
        visible.push_str(text);
    }
    let normalized = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let pattern =
        regex_lite::Regex::new(r"Google Flow\s*(?:クレジット|credits)\s+([0-9][0-9,]*)(?:\s|$)")
            .expect("valid activity label");
    let mut balances = pattern.captures_iter(&normalized);
    let captures = balances.next().ok_or_else(parse_error)?;
    let digits = &captures[1];
    if balances.next().is_some()
        || (digits.contains(',')
            && !digits.split(',').enumerate().all(|(i, g)| {
                if i == 0 {
                    (1..=3).contains(&g.len())
                } else {
                    g.len() == 3
                }
            }))
    {
        return Err(parse_error());
    }
    digits.replace(',', "").parse().map_err(|_| parse_error())
}

fn missing_session() -> ProviderError {
    ProviderError::BrowserSignInRequired {
        message: "Google Flow requires an explicitly configured Flow session.".into(),
        sign_in_url: DASHBOARD.into(),
    }
}
fn bootstrap_error() -> ProviderError {
    ProviderError::Parse(
        "Google Flow authenticated bootstrap is unavailable or unrecognized.".into(),
    )
}
fn parse_error() -> ProviderError {
    ProviderError::Parse("Google Flow returned an unrecognized credit response.".into())
}
async fn body(response: reqwest::Response) -> Result<String, ProviderError> {
    bounded_body(response, MAX_BODY).await
}

async fn bounded_body(response: reqwest::Response, limit: usize) -> Result<String, ProviderError> {
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(missing_session()),
        status if status.is_redirection() => return Err(missing_session()),
        StatusCode::TOO_MANY_REQUESTS => {
            return Err(ProviderError::Other(
                "Google Flow is rate limiting requests.".into(),
            ));
        }
        _ => return Err(ProviderError::Other("Google Flow request failed.".into())),
    }
    let bytes = read_bounded_response(response, limit)
        .await
        .map_err(|error| match error {
            BoundedBodyError::Read(error) => ProviderError::Network(error),
            BoundedBodyError::TooLarge => parse_error(),
        })?;
    String::from_utf8(bytes).map_err(|_| parse_error())
}

fn page_value(html: &str, key: &str) -> Option<String> {
    let marker = format!("\"{key}\"");
    let mut found = None;
    for (index, _) in html.match_indices(&marker) {
        let Some(value) = html[index + marker.len()..].trim_start().strip_prefix(':') else {
            continue;
        };
        let value = value.trim_start();
        if !value.starts_with('"') {
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(value).into_iter::<String>();
        let v = stream.next()?.ok()?;
        if v.trim().is_empty() || found.is_some() {
            return None;
        }
        found = Some(v);
    }
    found
}

fn parse_rpc(body: &str) -> Result<(u64, DateTime<Utc>), ProviderError> {
    let body = body.strip_prefix(")]}'").ok_or_else(parse_error)?;
    let mut payload = None;
    for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if line.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let chunk: Value = serde_json::from_str(line).map_err(|_| parse_error())?;
        for entry in chunk.as_array().ok_or_else(parse_error)? {
            if entry.get(0).and_then(Value::as_str) == Some("wrb.fr")
                && entry.get(1).and_then(Value::as_str) == Some(RPC)
            {
                if payload.is_some() {
                    return Err(parse_error());
                }
                payload = Some(
                    entry
                        .get(2)
                        .and_then(Value::as_str)
                        .ok_or_else(parse_error)?
                        .to_owned(),
                );
            }
        }
    }
    let value: Value =
        serde_json::from_str(&payload.ok_or_else(parse_error)?).map_err(|_| parse_error())?;
    let parts = value.as_array().ok_or_else(parse_error)?;
    let remaining = parts
        .first()
        .and_then(Value::as_u64)
        .filter(|n| *n <= 9_007_199_254_740_991)
        .ok_or_else(parse_error)?;
    let timestamp = parts
        .get(6)
        .and_then(Value::as_array)
        .filter(|v| v.len() == 2)
        .ok_or_else(parse_error)?;
    let seconds = timestamp[0]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(parse_error)?;
    let nanos = timestamp[1]
        .as_u64()
        .filter(|n| *n < 1_000_000_000)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(parse_error)?;
    let reset = DateTime::from_timestamp(seconds, nanos).ok_or_else(parse_error)?;
    Ok((remaining, reset))
}

fn build_result(remaining: u64, reset: DateTime<Utc>, account: &str) -> ProviderFetchResult {
    let mut primary = RateWindow::informational(format!("{remaining} credits remaining"))
        .hidden_on_card()
        .with_description_as_detail();
    primary.resets_at = Some(reset);
    let usage = UsageSnapshot::new(primary)
        .with_primary_label("Credits")
        .with_login_method("Manual session")
        .with_email(account);
    let rows = [
        ProviderDisplayDetail::new("remaining", "Remaining credits", remaining.to_string()),
        ProviderDisplayDetail::new("reset", "Resets at", reset.to_rfc3339()),
    ];
    ProviderFetchResult::new(usage, "web").with_display_details(rows.into_iter().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn envelope(payload: Value) -> String {
        format!(
            ")]}}'\n\n{}\n",
            json!([["wrb.fr", RPC, payload.to_string()]])
        )
    }
    #[test]
    fn observed_credit_shape() {
        let (balance, reset) = parse_rpc(&envelope(json!([
            1050,
            1,
            2,
            2,
            null,
            1050,
            [1797864368, 479000000]
        ])))
        .unwrap();
        assert_eq!(balance, 1050);
        assert_eq!(reset.timestamp(), 1797864368);
        assert_eq!(reset.timestamp_subsec_nanos(), 479000000);
    }
    #[test]
    fn zero_is_valid_and_invalid_payloads_fail() {
        assert_eq!(
            parse_rpc(&envelope(json!([0, 1, 2, 2, null, 0, [1797864368, 0]])))
                .unwrap()
                .0,
            0
        );
        for value in [
            json!([-1, 1, 2, 2, null, 1050, [1797864368, 0]]),
            json!([true, 1, 2, 2, null, 1050, [1797864368, 0]]),
            json!([1, 1, 2, 2, null, 1050, [1797864368, 1000000000]]),
            json!([]),
        ] {
            assert!(parse_rpc(&envelope(value)).is_err());
        }
        assert!(parse_rpc("<html>login</html>").is_err());
        assert!(parse_rpc(")]}'\n[[\"wrb.fr\",\"nzlxg\",null]]").is_err());
    }
    #[tokio::test]
    async fn manual_session_fetch_uses_only_flow_rpc() {
        use mockito::{Matcher, Server};
        let mut server = Server::new_async().await;
        let page = server
            .mock("GET", "/")
            .match_query(Matcher::UrlEncoded("authuser".into(), "0".into()))
            .match_header("cookie", "SID=fixture")
            .with_status(200)
            .with_body(r#"{"SNlM0e":"fixture-token","oPEP7c":"flow@example.com"}"#)
            .expect(1)
            .create_async()
            .await;
        let rpc = server
            .mock("POST", RPC_PATH)
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("rpcids".into(), RPC.into()),
                Matcher::UrlEncoded("authuser".into(), "0".into()),
            ]))
            .match_header("cookie", "SID=fixture")
            .match_body(Matcher::AllOf(vec![
                Matcher::UrlEncoded("at".into(), "fixture-token".into()),
                Matcher::UrlEncoded(
                    "f.req".into(),
                    json!([[[RPC, "[]", null, "generic"]]]).to_string(),
                ),
            ]))
            .with_status(200)
            .with_body(envelope(json!([
                1050,
                1,
                2,
                2,
                null,
                1050,
                [1797864368, 479000000]
            ])))
            .expect(1)
            .create_async()
            .await;
        let provider = FlowProvider::with_base_url(&server.url());
        let ctx = FetchContext {
            manual_cookie_header: Some("SID=fixture".into()),
            ..Default::default()
        };
        let result = provider.fetch_usage(&ctx).await.unwrap();
        page.assert_async().await;
        rpc.assert_async().await;
        assert!(result.usage.primary.is_informational);
        assert!(!result.usage.primary.usage_known);
        assert_eq!(
            result.usage.primary.resets_at.unwrap().timestamp(),
            1797864368
        );
        assert_eq!(
            result.usage.account_email.as_deref(),
            Some("flow@example.com")
        );
        assert_eq!(result.display_details().len(), 2);
    }

    #[tokio::test]
    async fn no_session_fails_before_http() {
        let provider = FlowProvider::new();
        assert!(matches!(
            provider.fetch_usage(&FetchContext::default()).await,
            Err(ProviderError::BrowserSignInRequired { .. })
        ));
    }

    #[test]
    fn bootstrap_is_strict() {
        assert_eq!(
            page_value(r#"{"SNlM0e" : "example"}"#, "SNlM0e").as_deref(),
            Some("example")
        );
        assert!(page_value(r#"{"SNlM0e":"a","SNlM0e":"b"}"#, "SNlM0e").is_none());
        assert!(page_value("{}", "SNlM0e").is_none());
    }

    #[test]
    fn activity_selects_flow_balance_only() {
        let page = "<script>Google Flow credits 777</script><p>AI credits 0</p><p>Google Flow クレジットは毎日 50</p><b>Google Flow</b> クレジット <strong>1,050</strong>";
        assert_eq!(activity_balance(page).unwrap(), 1050);
        assert_eq!(activity_balance("Google Flow credits 0").unwrap(), 0);
        assert!(activity_balance("AI credits 0").is_err());
        assert!(activity_balance("Google Flow credits 1,05").is_err());
        assert!(activity_balance(&format!("{page} {page}")).is_err());
    }

    #[tokio::test]
    async fn activity_http_maps_remaining_into_display_details() {
        let mut server = mockito::Server::new_async().await;
        let page = server
            .mock("GET", "/ai/activity")
            .match_header("cookie", "SID=fixture")
            .with_body("<main>Google Flow credits <span>1,234</span></main>")
            .create_async()
            .await;
        let result = FlowProvider::new()
            .fetch_activity(&format!("{}/ai/activity", server.url()), "SID=fixture")
            .await
            .unwrap();
        page.assert_async().await;
        assert_eq!(result.display_details().len(), 1);
        assert!(result.usage.primary.resets_at.is_none());
    }
}
