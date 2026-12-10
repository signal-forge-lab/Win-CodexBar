//! Google Flow credit balance from the Google One activity page.

use async_trait::async_trait;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT, COOKIE, HeaderValue},
};
use std::time::Duration;

use crate::core::{
    FetchContext, ManualEmptyCookiePolicy, Provider, ProviderDisplayDetail, ProviderError,
    ProviderFetchResult, ProviderId, ProviderMetadata, RateWindow, SourceMode, UsageSnapshot,
};
use crate::providers::{BoundedBodyError, normalize_cookie_header, read_bounded_response};

const ACTIVITY: &str = "https://one.google.com/ai/activity?utm_source=flow&hl=ja";
const MAX_BODY: usize = 4 * 1024 * 1024;

pub struct FlowProvider {
    metadata: ProviderMetadata,
    client: Option<Client>,
    activity_url: String,
}

impl Default for FlowProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl FlowProvider {
    pub fn new() -> Self {
        Self::with_activity_url(ACTIVITY)
    }

    fn with_activity_url(activity_url: &str) -> Self {
        Self {
            activity_url: activity_url.to_owned(),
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
        if ctx.manual_cookie_missing {
            return Err(missing_session());
        }
        let raw = ctx
            .manual_cookie_header
            .as_deref()
            .ok_or_else(missing_session)?;
        self.fetch_activity(raw).await
    }
}

impl FlowProvider {
    async fn fetch_activity(&self, raw: &str) -> Result<ProviderFetchResult, ProviderError> {
        let header = normalize_cookie_header(raw).ok_or_else(missing_session)?;
        let mut header = HeaderValue::from_str(&header).map_err(|_| missing_session())?;
        header.set_sensitive(true);
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| ProviderError::Other("Could not initialize Flow HTTP client.".into()))?;
        let response = client
            .get(&self.activity_url)
            .header(ACCEPT, "text/html")
            .header(COOKIE, header)
            .send()
            .await?;
        let remaining = activity_balance(&body(response).await?)?;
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
        message: "Google Flow requires an manual cookie from the Google One activity page.".into(),
        sign_in_url: ACTIVITY.into(),
    }
}
fn parse_error() -> ProviderError {
    ProviderError::Parse("Google Flow returned an unrecognized credit response.".into())
}
async fn body(response: reqwest::Response) -> Result<String, ProviderError> {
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
    let bytes = read_bounded_response(response, MAX_BODY)
        .await
        .map_err(|error| match error {
            BoundedBodyError::Read(error) => ProviderError::Network(error),
            BoundedBodyError::TooLarge => parse_error(),
        })?;
    String::from_utf8(bytes).map_err(|_| parse_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn no_session_fails_before_http() {
        let provider = FlowProvider::new();
        assert!(matches!(
            provider.fetch_usage(&FetchContext::default()).await,
            Err(ProviderError::BrowserSignInRequired { .. })
        ));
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
        let result = FlowProvider::with_activity_url(&format!("{}/ai/activity", server.url()))
            .fetch_usage(&FetchContext {
                manual_cookie_header: Some("SID=fixture".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        page.assert_async().await;
        assert_eq!(result.display_details().len(), 1);
        assert!(result.usage.primary.resets_at.is_none());
    }
}
