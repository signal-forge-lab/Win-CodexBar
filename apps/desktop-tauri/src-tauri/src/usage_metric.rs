//! Canonical single-metric selection shared by native and webview surfaces.

use std::borrow::Cow;
use std::cmp::Ordering;

use chrono::{DateTime, Utc};
use codexbar::core::{IconLane, NamedExtraMetric, ProviderId, UsagePace};
use codexbar::settings::{MetricPreference, Settings};

use crate::commands::{ProviderUsageSnapshot, RateWindowSnapshot};

pub(crate) fn selected_usage_window(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
) -> RateWindowSnapshot {
    selected_usage_window_at(snapshot, settings, Utc::now())
}

/// [`selected_usage_window`] with Automatic's depletion forecast scored at `now`.
pub(crate) fn selected_usage_window_at(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
    now: DateTime<Utc>,
) -> RateWindowSnapshot {
    select_window(&with_icon_fallbacks(snapshot), settings, now)
}

fn select_window(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
    now: DateTime<Utc>,
) -> RateWindowSnapshot {
    let provider = ProviderId::from_cli_name(&snapshot.provider_id);
    let preference = provider
        .map(|id| settings.get_provider_metric(id))
        .unwrap_or_default();

    if let Some(selected) = preferred_window(snapshot, provider, preference, now) {
        return selected;
    }
    // Providers with Automatic-only fallback lanes (seat credits) keep an
    // explicit metric choice authoritative when its corresponding lane is not
    // available instead of silently replacing it with fallback progress.
    if provider.is_some_and(|id| {
        !codexbar::core::instantiate_provider(id).explicit_preference_falls_through_to_automatic()
    }) {
        return snapshot.primary.clone();
    }
    automatic_window(snapshot, provider, now).unwrap_or_else(|| snapshot.primary.clone())
}

/// Let provider-declared extra windows stand in for an absent core lane.
///
/// A lane is absent when the primary is informational or the secondary is
/// missing; the provider's own `icon_fallback` hint names the extra window
/// that fills it. Only this selection view changes: the snapshot the UI
/// renders keeps its lanes as reported, and a lane with no hint stays absent.
fn with_icon_fallbacks(snapshot: &ProviderUsageSnapshot) -> Cow<'_, ProviderUsageSnapshot> {
    let primary = snapshot
        .primary
        .is_informational
        .then(|| icon_fallback_window(snapshot, IconLane::Primary))
        .flatten();
    let secondary = snapshot
        .secondary
        .is_none()
        .then(|| icon_fallback_window(snapshot, IconLane::Secondary))
        .flatten();
    if primary.is_none() && secondary.is_none() {
        return Cow::Borrowed(snapshot);
    }
    let mut resolved = snapshot.clone();
    if let Some(primary) = primary {
        resolved.primary = primary.clone();
    }
    if let Some(secondary) = secondary {
        resolved.secondary = Some(secondary.clone());
    }
    Cow::Owned(resolved)
}

/// Provider-declared extra window that stands in for an absent core lane.
pub(crate) fn icon_fallback_window(
    snapshot: &ProviderUsageSnapshot,
    lane: IconLane,
) -> Option<&RateWindowSnapshot> {
    snapshot
        .extra_rate_windows
        .iter()
        .find(|extra| extra.icon_fallback == Some(lane) && !extra.window.is_informational)
        .map(|extra| &extra.window)
}

/// Whether the provider maps extra windows onto the tray icon lanes. Such a
/// provider's icon is its two lanes; its other extra windows (team, monthly)
/// never take part in Automatic selection.
fn declares_icon_lanes(snapshot: &ProviderUsageSnapshot) -> bool {
    snapshot
        .extra_rate_windows
        .iter()
        .any(|extra| extra.icon_fallback.is_some())
}

/// Select the primary tray metric and, when there are multiple meaningful core
/// quotas, one distinct companion lane. Keeping this policy beside canonical
/// metric selection prevents tray rendering from duplicating the selected lane.
#[cfg(test)]
pub(crate) fn selected_usage_icon_windows(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
) -> (RateWindowSnapshot, Option<RateWindowSnapshot>) {
    selected_usage_icon_windows_at(snapshot, settings, Utc::now())
}

/// The icon metric pair with Automatic's depletion forecast scored at `now`.
pub(crate) fn selected_usage_icon_windows_at(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
    now: DateTime<Utc>,
) -> (RateWindowSnapshot, Option<RateWindowSnapshot>) {
    let snapshot = with_icon_fallbacks(snapshot);
    if declares_icon_lanes(&snapshot) && icon_metric_is_automatic(&snapshot, settings) {
        return (
            snapshot.primary.clone(),
            snapshot
                .secondary
                .clone()
                .filter(|window| !window.is_informational),
        );
    }
    let selected = select_window(&snapshot, settings, now);
    let meaningful_count = std::iter::once(&snapshot.primary)
        .chain(snapshot.secondary.iter())
        .chain(snapshot.tertiary.iter())
        .filter(|window| !window.is_informational)
        .count();
    if meaningful_count <= 1 {
        return (selected, None);
    }

    let companion = snapshot
        .secondary
        .iter()
        .chain(std::iter::once(&snapshot.primary))
        .chain(snapshot.tertiary.iter())
        .filter(|window| !window.is_informational)
        .find(|window| !same_window(window, &selected))
        .cloned();
    (selected, companion)
}

fn icon_metric_is_automatic(snapshot: &ProviderUsageSnapshot, settings: &Settings) -> bool {
    ProviderId::from_cli_name(&snapshot.provider_id)
        .map(|id| settings.get_provider_metric(id))
        .unwrap_or_default()
        == MetricPreference::Automatic
}

fn same_window(left: &RateWindowSnapshot, right: &RateWindowSnapshot) -> bool {
    left.used_percent.to_bits() == right.used_percent.to_bits()
        && left.window_minutes == right.window_minutes
        && left.resets_at == right.resets_at
        && left.reset_description == right.reset_description
        && left.description_is_detail == right.description_is_detail
        && left.is_informational == right.is_informational
}

fn preferred_window(
    snapshot: &ProviderUsageSnapshot,
    provider: Option<ProviderId>,
    preference: MetricPreference,
    now: DateTime<Utc>,
) -> Option<RateWindowSnapshot> {
    match preference {
        // Upstream 0.73.0 (#4269): a declared allowance with no reading shows
        // as unknown instead of borrowing another lane. An id the provider
        // does not declare falls through like any unavailable choice.
        MetricPreference::NamedExtra(id) => {
            let declared = provider?.named_extra_metric(&id)?;
            Some(
                named_extra_reading(snapshot, declared)
                    .cloned()
                    .unwrap_or_else(unknown_window),
            )
        }
        MetricPreference::Automatic => automatic_window(snapshot, provider, now),
        // A missing session is represented by an informational zero-percent
        // placeholder. Fall through to Automatic instead of displaying it.
        MetricPreference::Session if snapshot.primary.is_informational => None,
        MetricPreference::Session => Some(snapshot.primary.clone()),
        MetricPreference::Weekly => non_informational(snapshot.secondary.as_ref())
            .or_else(|| non_informational(Some(&snapshot.primary)))
            .cloned(),
        MetricPreference::Model => snapshot
            .model_specific
            .clone()
            .or_else(|| non_informational(Some(&snapshot.primary)).cloned()),
        MetricPreference::Tertiary => snapshot
            .tertiary
            .clone()
            .or_else(|| snapshot.secondary.clone())
            .or_else(|| non_informational(Some(&snapshot.primary)).cloned()),
        MetricPreference::Credits => cost_window(snapshot),
        MetricPreference::ExtraUsage => {
            extra_usage_window(snapshot).or_else(|| cost_window(snapshot))
        }
        MetricPreference::Average => average_window(snapshot),
        // A rate, not a quota: the meter keeps the Automatic lane and the tray
        // status text carries the Tokens/min value (`tray_presentation`).
        MetricPreference::TokensPerMinute => automatic_window(snapshot, provider, now),
        // Upstream 0.70.0 (#4072): the provider's plan allowance. A missing
        // or unknown plan falls back to the primary (included API) allowance,
        // never to a spend window. Providers without a plan window fall
        // through to Automatic.
        MetricPreference::MonthlyPlan => {
            let window_id = provider.and_then(monthly_plan_window_id)?;
            plan_window(snapshot, window_id)
                .or_else(|| non_informational(Some(&snapshot.primary)))
                .cloned()
        }
    }
}

/// The provider-declared monthly plan allowance, when the snapshot carries a
/// known value for it. Providers without a plan window return `None`.
#[cfg(test)]
pub(crate) fn monthly_plan_window(
    snapshot: &ProviderUsageSnapshot,
    provider: Option<ProviderId>,
) -> Option<&RateWindowSnapshot> {
    plan_window(snapshot, provider.and_then(monthly_plan_window_id)?)
}

/// Whether the selected metric is a declared named extra allowance that the
/// snapshot has no reading for, so the meter must show it as unknown.
pub(crate) fn selected_named_extra_is_unknown(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
) -> bool {
    let Some(provider) = ProviderId::from_cli_name(&snapshot.provider_id) else {
        return false;
    };
    settings
        .get_provider_metric(provider)
        .named_extra_id()
        .and_then(|id| provider.named_extra_metric(id))
        .is_some_and(|declared| named_extra_reading(snapshot, declared).is_none())
}

fn unknown_window() -> RateWindowSnapshot {
    RateWindowSnapshot {
        is_informational: true,
        ..Default::default()
    }
}

fn monthly_plan_window_id(provider: ProviderId) -> Option<&'static str> {
    codexbar::core::instantiate_provider(provider).monthly_plan_window_id()
}

/// The known reading for a declared named extra allowance: its own extra
/// window, or the primary window once the provider has promoted the
/// allowance into it (see [`NamedExtraMetric::promoted_primary_label`]).
pub(crate) fn named_extra_reading(
    snapshot: &ProviderUsageSnapshot,
    declared: NamedExtraMetric,
) -> Option<&RateWindowSnapshot> {
    let promoted = declared.promoted_primary_label.is_some()
        && snapshot.primary_label.as_deref() == declared.promoted_primary_label;
    if promoted {
        return non_informational(Some(&snapshot.primary));
    }
    plan_window(snapshot, declared.id)
}

fn plan_window<'a>(
    snapshot: &'a ProviderUsageSnapshot,
    window_id: &str,
) -> Option<&'a RateWindowSnapshot> {
    snapshot
        .extra_rate_windows
        .iter()
        .find(|extra| extra.id == window_id)
        .map(|extra| &extra.window)
        .filter(|window| !window.is_informational)
}

fn automatic_window(
    snapshot: &ProviderUsageSnapshot,
    provider: Option<ProviderId>,
    now: DateTime<Utc>,
) -> Option<RateWindowSnapshot> {
    // b.ai's primary lane is the user-requested purchased-credit depletion.
    // The secondary lane includes promotional bonus credits and may therefore
    // have a higher percentage while purchased credits remain untouched.
    if provider == Some(ProviderId::Bai) && !snapshot.primary.is_informational {
        return Some(snapshot.primary.clone());
    }

    // Cursor's Auto usage is the monthly included allowance, surfaced by the
    // provider in the semantic secondary slot. Do not let a higher percentage
    // in the aggregate or API slot change which quota Automatic represents.
    if provider == Some(ProviderId::Cursor)
        && let Some(semantic_monthly) = non_informational(snapshot.secondary.as_ref())
    {
        return Some(semantic_monthly.clone());
    }

    // OrcaRouter's API workspace summary is intentionally informational: the
    // provider does not expose a meaningful quota limit there. Once wallet
    // enrichment is available, however, used + balance is the funded total,
    // which gives the float bar a meaningful depletion metric.
    if provider == Some(ProviderId::OrcaRouter)
        && snapshot.source_label == "api+web"
        && snapshot.primary.is_informational
        && let Some(window) = cost_window(snapshot)
    {
        return Some(window);
    }

    if provider == Some(ProviderId::Claude) {
        let weekly = non_informational(snapshot.secondary.as_ref());
        if let (Some(model), Some(weekly)) = (snapshot.model_specific.as_ref(), weekly) {
            let model_exhausted = model.is_exhausted || model.used_percent >= 100.0;
            let weekly_has_remaining = !weekly.is_exhausted && weekly.used_percent < 100.0;
            if model_exhausted && weekly_has_remaining {
                return Some(weekly.clone());
            }
        }
        if snapshot.primary.is_informational
            && let Some(weekly) = weekly
        {
            return Some(weekly.clone());
        }
    }

    let policy = automatic_metric_policy(provider);

    if let Some(window) = absent_core_window(snapshot, policy.absent_core_window_prefix) {
        return Some(window.clone());
    }

    if snapshot.primary.is_informational
        && policy.missing_core_is_terminal
        && snapshot.secondary.is_none()
    {
        return None;
    }

    if policy.prefers_secondary_window {
        let primary = non_informational(Some(&snapshot.primary));
        let secondary = non_informational(snapshot.secondary.as_ref());
        let preferred = primary
            .into_iter()
            .chain(secondary)
            .find(|window| automatic_window_is_exhausted(window))
            .or(secondary)
            .or(primary);
        if let Some(window) = preferred {
            return Some(window.clone());
        }
    }

    if policy.follows_lane_order {
        let lanes = || {
            std::iter::once(&snapshot.primary)
                .chain(snapshot.secondary.iter())
                .chain(snapshot.model_specific.iter())
                .chain(snapshot.tertiary.iter())
                .filter(|window| !window.is_informational)
        };
        if let Some(window) = lanes()
            .find(|window| automatic_window_is_exhausted(window))
            .or_else(|| lanes().next())
        {
            return Some(window.clone());
        }
    }

    let mut windows = Vec::with_capacity(4 + snapshot.extra_rate_windows.len());
    windows.push(&snapshot.primary);
    windows.extend(snapshot.secondary.iter());
    windows.extend(snapshot.model_specific.iter());
    windows.extend(snapshot.tertiary.iter());
    let has_core_window = std::iter::once(&snapshot.primary)
        .chain(snapshot.secondary.iter())
        .chain(snapshot.model_specific.iter())
        .chain(snapshot.tertiary.iter())
        .any(|window| !window.is_informational);
    if policy.uses_extra_windows && !declares_icon_lanes(snapshot) {
        windows.extend(
            snapshot
                .extra_rate_windows
                .iter()
                // Fallback lanes (e.g. a seat-credit allowance) only fill in
                // when the provider reports no real core quota window.
                .filter(|extra| !extra.fallback_lane || !has_core_window)
                .map(|extra| &extra.window),
        );
    }
    let windows = windows
        .into_iter()
        .filter(|window| !window.is_informational);
    let selected = if policy.prefers_available_window {
        highest_available_window(windows)
    } else {
        let eta = |window: &RateWindowSnapshot| depletion_eta_seconds(snapshot, window, now);
        ranked_automatic_window(windows, policy.prioritizes_exhausted_window, eta)
    };

    selected.cloned()
}

/// Ranking key of one Automatic candidate (upstream
/// `AutomaticQuotaSelection.Selection`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct AutomaticRank {
    exhausted: bool,
    eta_seconds: Option<f64>,
    used_percent: f64,
}

impl AutomaticRank {
    /// `exhausted_flag_counts` also treats a provider-flagged exhausted window
    /// below 100% as exhausted.
    fn new(
        window: &RateWindowSnapshot,
        exhausted_flag_counts: bool,
        eta_seconds: Option<f64>,
    ) -> Self {
        Self {
            exhausted: window.used_percent >= 100.0
                || (exhausted_flag_counts && window.is_exhausted),
            eta_seconds,
            used_percent: window.used_percent,
        }
    }

    /// Upstream `AutomaticQuotaSelection.precedes(self, other)` negated:
    /// whether `self` strictly outranks `other`. An exhausted window comes
    /// first, then one forecast to run out before its reset (sooner first),
    /// then the higher used percentage. Equal ranks keep the earlier window.
    pub(crate) fn outranks(&self, other: &Self) -> bool {
        if self.exhausted != other.exhausted {
            return self.exhausted;
        }
        match (self.eta_seconds, other.eta_seconds) {
            (Some(_), None) => return true,
            (None, Some(_)) => return false,
            (Some(left), Some(right)) if left != right => return left < right,
            _ => {}
        }
        self.used_percent > other.used_percent
    }
}

/// Rank of a provider's selected metric for the highest-usage tray icon
/// (upstream `UsageStore.providerWithHighestUsage`). The depletion forecast
/// only counts when the provider's metric is Automatic; an explicit metric
/// ranks by exhaustion and used percentage alone.
pub(crate) fn highest_usage_rank(
    snapshot: &ProviderUsageSnapshot,
    settings: &Settings,
    now: DateTime<Utc>,
) -> AutomaticRank {
    let window = selected_usage_window_at(snapshot, settings, now);
    let eta = icon_metric_is_automatic(snapshot, settings)
        .then(|| depletion_eta_seconds(snapshot, &window, now))
        .flatten();
    AutomaticRank::new(&window, false, eta)
}

/// Upstream `AutomaticQuotaSelection.select`: the best-ranked usable window.
fn ranked_automatic_window<'a>(
    windows: impl Iterator<Item = &'a RateWindowSnapshot>,
    exhausted_flag_counts: bool,
    eta: impl Fn(&RateWindowSnapshot) -> Option<f64>,
) -> Option<&'a RateWindowSnapshot> {
    windows
        .filter(|window| window.used_percent.is_finite() && window.used_percent >= 0.0)
        .map(|window| {
            (
                window,
                AutomaticRank::new(window, exhausted_flag_counts, eta(window)),
            )
        })
        .fold(
            None,
            |best: Option<(&RateWindowSnapshot, AutomaticRank)>, candidate| match best {
                Some(best) if !candidate.1.outranks(&best.1) => Some(best),
                _ => Some(candidate),
            },
        )
        .map(|(window, _)| window)
}

/// Seconds until `window` runs out at its current pace, when that happens
/// before its reset (upstream `AutomaticQuotaSelection.selection`). The fetch
/// must allow pace (estimates do not forecast), the window needs its own
/// length and reset, and a pace expecting under 3% use is too young to trust.
fn depletion_eta_seconds(
    snapshot: &ProviderUsageSnapshot,
    window: &RateWindowSnapshot,
    now: DateTime<Utc>,
) -> Option<f64> {
    const MINIMUM_EXPECTED_PERCENT: f64 = 3.0;
    if !snapshot.pace_authoritative || window.is_informational {
        return None;
    }
    window.window_minutes?;
    let rate_window = window.to_rate_window();
    let resets_at = rate_window.resets_at?;
    let pace_window = match ProviderId::from_cli_name(&snapshot.provider_id) {
        Some(id) => id
            .pace_capability()
            .resolved_reset_window_for_pace(&rate_window),
        None => rate_window,
    };
    let pace = UsagePace::weekly(
        &pace_window,
        Some(now),
        crate::commands::pace::WEEKLY_FALLBACK_MINUTES,
        None,
    )?;
    if pace.expected_used_percent < MINIMUM_EXPECTED_PERCENT {
        return None;
    }
    let eta = pace
        .eta_seconds
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)?;
    let until_reset = (resets_at - now).num_milliseconds() as f64 / 1000.0;
    (eta < until_reset).then_some(eta)
}

#[derive(Clone, Copy)]
struct AutomaticMetricPolicy {
    prefers_available_window: bool,
    prioritizes_exhausted_window: bool,
    uses_extra_windows: bool,
    /// Whether a snapshot with an informational primary and no secondary lane
    /// is a dead end for Automatic selection. False for providers whose
    /// fallback lanes (seat credits) should still be considered.
    missing_core_is_terminal: bool,
    /// Whether the secondary lane represents the provider unless a core lane
    /// is exhausted (upstream's LiteLLM team-budget resolver).
    prefers_secondary_window: bool,
    /// Extra-window id prefix that stands in when no core lane is reported.
    absent_core_window_prefix: Option<&'static str>,
    /// Whether the core lanes are ordered by importance: the first exhausted
    /// lane wins, otherwise the first reported lane (upstream's Gemini tiers).
    follows_lane_order: bool,
}

/// The most constrained provider-declared extra window that stands in for a
/// snapshot without any core quota lane.
fn absent_core_window<'a>(
    snapshot: &'a ProviderUsageSnapshot,
    prefix: Option<&str>,
) -> Option<&'a RateWindowSnapshot> {
    let prefix = prefix?;
    let core_absent = snapshot.primary.is_informational
        && non_informational(snapshot.secondary.as_ref()).is_none()
        && non_informational(snapshot.model_specific.as_ref()).is_none()
        && non_informational(snapshot.tertiary.as_ref()).is_none();
    if !core_absent {
        return None;
    }
    highest_window(
        snapshot
            .extra_rate_windows
            .iter()
            .filter(|extra| extra.id.starts_with(prefix))
            .map(|extra| &extra.window)
            .filter(|window| !window.is_informational),
    )
}

fn automatic_metric_policy(provider: Option<ProviderId>) -> AutomaticMetricPolicy {
    let prioritizes = |id: ProviderId| {
        codexbar::core::instantiate_provider(id).automatic_metric_prioritizes_exhausted_window()
    };
    let missing_core_is_terminal = |id: ProviderId| {
        codexbar::core::instantiate_provider(id).automatic_metric_missing_core_is_terminal()
    };
    let prefers_secondary = |id: ProviderId| {
        codexbar::core::instantiate_provider(id).automatic_metric_prefers_secondary_window()
    };
    let absent_core_window_prefix = |id: ProviderId| {
        codexbar::core::instantiate_provider(id).automatic_metric_absent_core_window_prefix()
    };
    let follows_lane_order = |id: ProviderId| {
        codexbar::core::instantiate_provider(id).automatic_metric_follows_lane_order()
    };
    match provider {
        Some(ProviderId::Antigravity) => AutomaticMetricPolicy {
            prefers_available_window: true,
            prioritizes_exhausted_window: false,
            uses_extra_windows: false,
            missing_core_is_terminal: true,
            prefers_secondary_window: false,
            absent_core_window_prefix: None,
            follows_lane_order: false,
        },
        // Cursor's monthly Auto lane is the semantic weekly pace. Grok Bot is
        // a named extra allowance and must stay available through the explicit
        // ExtraUsage preference without changing the automatic bar.
        Some(ProviderId::Cursor) => AutomaticMetricPolicy {
            prefers_available_window: false,
            prioritizes_exhausted_window: prioritizes(ProviderId::Cursor),
            uses_extra_windows: false,
            missing_core_is_terminal: true,
            prefers_secondary_window: false,
            absent_core_window_prefix: None,
            follows_lane_order: false,
        },
        Some(id) => AutomaticMetricPolicy {
            prefers_available_window: false,
            prioritizes_exhausted_window: prioritizes(id),
            uses_extra_windows: true,
            missing_core_is_terminal: missing_core_is_terminal(id),
            prefers_secondary_window: prefers_secondary(id),
            absent_core_window_prefix: absent_core_window_prefix(id),
            follows_lane_order: follows_lane_order(id),
        },
        None => AutomaticMetricPolicy {
            prefers_available_window: false,
            prioritizes_exhausted_window: true,
            uses_extra_windows: true,
            missing_core_is_terminal: false,
            prefers_secondary_window: false,
            absent_core_window_prefix: None,
            follows_lane_order: false,
        },
    }
}

fn average_window(snapshot: &ProviderUsageSnapshot) -> Option<RateWindowSnapshot> {
    if snapshot.primary.is_informational {
        return snapshot.secondary.clone();
    }
    let secondary = snapshot.secondary.as_ref()?;
    Some(derived_window(
        (snapshot.primary.used_percent + secondary.used_percent) / 2.0,
        None,
    ))
}

fn cost_window(snapshot: &ProviderUsageSnapshot) -> Option<RateWindowSnapshot> {
    let cost = snapshot.cost.as_ref()?;
    if !cost.used.is_finite() || cost.used < 0.0 {
        return None;
    }

    let limit = match cost.limit {
        Some(limit) if limit.is_finite() && limit > 0.0 => limit,
        _ if ProviderId::from_cli_name(&snapshot.provider_id) == Some(ProviderId::OrcaRouter) => {
            let balance = cost.balance?;
            if !balance.is_finite() || balance < 0.0 {
                return None;
            }
            let funded_total = cost.used + balance;
            if !funded_total.is_finite() || funded_total <= 0.0 {
                return None;
            }
            funded_total
        }
        _ => return None,
    };

    Some(derived_window(
        (cost.used / limit) * 100.0,
        cost.resets_at.clone(),
    ))
}

fn extra_usage_window(snapshot: &ProviderUsageSnapshot) -> Option<RateWindowSnapshot> {
    highest_window(
        snapshot
            .extra_rate_windows
            .iter()
            .map(|extra| &extra.window),
    )
    .cloned()
}

fn derived_window(used_percent: f64, resets_at: Option<String>) -> RateWindowSnapshot {
    let used_percent = used_percent.clamp(0.0, 100.0);
    RateWindowSnapshot {
        used_percent,
        remaining_percent: 100.0 - used_percent,
        resets_at,
        is_exhausted: used_percent >= 100.0,
        ..Default::default()
    }
}

fn non_informational(window: Option<&RateWindowSnapshot>) -> Option<&RateWindowSnapshot> {
    window.filter(|window| !window.is_informational)
}

fn highest_window<'a>(
    windows: impl Iterator<Item = &'a RateWindowSnapshot>,
) -> Option<&'a RateWindowSnapshot> {
    windows.max_by(|a, b| {
        a.used_percent
            .partial_cmp(&b.used_percent)
            .unwrap_or(Ordering::Equal)
    })
}

fn highest_available_window<'a>(
    windows: impl Iterator<Item = &'a RateWindowSnapshot>,
) -> Option<&'a RateWindowSnapshot> {
    let windows = windows.collect::<Vec<_>>();
    highest_window(
        windows
            .iter()
            .copied()
            .filter(|window| !automatic_window_is_exhausted(window)),
    )
    .or_else(|| highest_window(windows.into_iter()))
}

fn automatic_window_is_exhausted(window: &RateWindowSnapshot) -> bool {
    window.is_exhausted || window.used_percent >= 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(used_percent: f64) -> RateWindowSnapshot {
        derived_window(used_percent, None)
    }

    fn snapshot() -> ProviderUsageSnapshot {
        ProviderUsageSnapshot {
            provider_id: "codex".to_string(),
            display_name: "Codex".to_string(),
            primary: window(20.0),
            primary_label: None,
            secondary: Some(window(60.0)),
            secondary_label: None,
            model_specific: None,
            tertiary: None,
            tertiary_label: None,
            extra_rate_windows: Vec::new(),
            cost: None,
            plan_name: None,
            account_email: None,
            subscription: None,
            source_label: "test".to_string(),
            has_successful_claude_cli_quota: false,
            updated_at: "2026-08-16T00:00:00Z".to_string(),
            error: None,
            error_state: codexbar::core::ProviderStateKind::Ready,
            pace: None,
            account_organization: None,
            tray_status_label: None,
            fetch_duration_ms: None,
            wayfinder_usage: None,
            session_equivalent_forecast: None,
        }
    }

    #[test]
    fn weekly_preference_selects_the_weekly_window() {
        let snapshot = snapshot();
        let mut settings = Settings::default();
        settings.set_provider_metric(ProviderId::Codex, MetricPreference::Weekly);

        assert_eq!(
            selected_usage_window(&snapshot, &settings).used_percent,
            60.0
        );
    }

    #[test]
    fn missing_selected_session_falls_back_to_a_real_window() {
        let mut snapshot = snapshot();
        snapshot.primary.is_informational = true;
        snapshot.primary.used_percent = 0.0;
        let mut settings = Settings::default();
        settings.set_provider_metric(ProviderId::Codex, MetricPreference::Session);

        assert_eq!(
            selected_usage_window(&snapshot, &settings).used_percent,
            60.0
        );
    }

    #[test]
    fn automatic_selects_the_highest_real_window() {
        let snapshot = snapshot();

        assert_eq!(
            selected_usage_window(&snapshot, &Settings::default()).used_percent,
            60.0
        );
    }

    #[test]
    fn cursor_automatic_uses_semantic_monthly_lane_and_keeps_grok_bot_explicit() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "cursor".to_string();
        snapshot.primary = window(85.0);
        snapshot.secondary = Some(window(20.0));
        snapshot.extra_rate_windows = vec![crate::commands::NamedRateWindowSnapshot {
            id: "cursor-grok-bot".to_string(),
            title: "Grok Bot".to_string(),
            window: window(95.0),
        }];

        assert_eq!(
            selected_usage_window(&snapshot, &Settings::default()).used_percent,
            20.0
        );

        let mut settings = Settings::default();
        settings.set_provider_metric(ProviderId::Cursor, MetricPreference::ExtraUsage);
        assert_eq!(
            selected_usage_window(&snapshot, &settings).used_percent,
            95.0
        );
    }

    #[test]
    fn opencodego_automatic_prefers_explicitly_exhausted_window_over_higher_percentage() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "opencodego".to_string();
        snapshot.primary.is_exhausted = true;

        let selected = selected_usage_window(&snapshot, &Settings::default());

        assert_eq!(selected.used_percent, 20.0);
        assert!(selected.is_exhausted);
    }

    #[test]
    fn claude_and_codex_automatic_keep_highest_used_window() {
        for provider_id in ["claude", "codex"] {
            let mut snapshot = snapshot();
            snapshot.provider_id = provider_id.to_string();
            snapshot.primary.is_exhausted = true;

            let selected = selected_usage_window(&snapshot, &Settings::default());

            assert_eq!(
                selected.used_percent, 60.0,
                "{provider_id} should keep highest-used automatic selection"
            );
            assert!(!selected.is_exhausted);
        }
    }

    #[test]
    fn automatic_treats_a_full_window_as_exhausted_even_without_the_flag() {
        let mut snapshot = snapshot();
        let mut full = window(100.0);
        full.is_exhausted = false;
        snapshot.tertiary = Some(full);

        let selected = selected_usage_window(&snapshot, &Settings::default());

        assert_eq!(selected.used_percent, 100.0);
        assert!(!selected.is_exhausted);
    }

    #[test]
    fn non_automatic_highest_window_keeps_percentage_order() {
        let healthy = window(80.0);
        let mut exhausted = window(20.0);
        exhausted.is_exhausted = true;

        let selected = highest_window([&healthy, &exhausted].into_iter()).expect("window");

        assert_eq!(selected.used_percent, 80.0);
    }

    #[test]
    fn antigravity_automatic_prefers_active_core_quota_over_exhausted_extra_window() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "antigravity".to_string();
        snapshot.primary = window(100.0);
        snapshot.primary.is_exhausted = true;
        snapshot.primary_label = Some("Gemini 5h".to_string());
        snapshot.secondary = Some(window(88.0));
        snapshot.secondary_label = Some("Gemini Weekly".to_string());
        snapshot.extra_rate_windows = vec![crate::commands::NamedRateWindowSnapshot {
            id: "antigravity-quota-summary-3p-weekly".to_string(),
            title: "Claude/GPT weekly".to_string(),
            window: window(100.0),
        }];

        let selected = selected_usage_window(&snapshot, &Settings::default());

        assert_eq!(selected.used_percent, 88.0);
        assert!(!selected.is_exhausted);
    }

    #[test]
    fn antigravity_automatic_uses_core_slots_only() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "antigravity".to_string();
        snapshot.primary = window(80.0);
        snapshot.secondary = Some(window(20.0));
        snapshot.model_specific = Some(window(90.0));
        snapshot.extra_rate_windows = vec![crate::commands::NamedRateWindowSnapshot {
            id: "legacy-other".to_string(),
            title: "Other".to_string(),
            window: window(100.0),
        }];

        let selected = selected_usage_window(&snapshot, &Settings::default());

        assert_eq!(selected.used_percent, 90.0);
    }

    #[test]
    fn single_meaningful_quota_omits_the_companion_icon_lane() {
        let mut snapshot = snapshot();
        snapshot
            .secondary
            .as_mut()
            .expect("fixture has a secondary window")
            .is_informational = true;

        let (selected, companion) = selected_usage_icon_windows(&snapshot, &Settings::default());

        assert_eq!(selected.used_percent, 20.0);
        assert!(companion.is_none());
    }

    #[test]
    fn average_preference_derives_the_combined_percentage() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "gemini".to_string();
        let mut settings = Settings::default();
        settings.set_provider_metric(ProviderId::Gemini, MetricPreference::Average);

        let selected = selected_usage_window(&snapshot, &settings);
        assert_eq!(selected.used_percent, 40.0);
        assert_eq!(selected.remaining_percent, 60.0);
    }

    #[test]
    fn orcarouter_wallet_derives_funded_total_for_automatic_metric() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "orcarouter".to_string();
        snapshot.display_name = "OrcaRouter".to_string();
        snapshot.source_label = "api+web".to_string();
        snapshot.primary = window(0.0);
        snapshot.primary.is_informational = true;
        snapshot.secondary = None;
        snapshot.cost = Some(crate::commands::CostSnapshotBridge {
            used: 15.0,
            limit: None,
            remaining: None,
            currency_code: "USD".to_string(),
            currency_symbol: Some("$".to_string()),
            period: "Workspace".to_string(),
            resets_at: None,
            formatted_used: "$15.00".to_string(),
            formatted_limit: None,
            balance: Some(5.0),
            balance_updated_at: None,
            account_id: None,
            formatted_balance: Some("$5.00".to_string()),
            daily: Vec::new(),
            always_visible: false,
        });

        let selected = selected_usage_window(&snapshot, &Settings::default());
        assert!((selected.used_percent - 75.0).abs() < f64::EPSILON);
        assert!((selected.remaining_percent - 25.0).abs() < f64::EPSILON);
        assert!(!selected.is_informational);
    }

    #[test]
    fn orcarouter_wallet_only_snapshot_does_not_invent_spend_ratio() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "orcarouter".to_string();
        snapshot.display_name = "OrcaRouter".to_string();
        snapshot.source_label = "web".to_string();
        snapshot.primary = window(0.0);
        snapshot.primary.is_informational = true;
        snapshot.secondary = None;
        snapshot.cost = Some(crate::commands::CostSnapshotBridge {
            used: 0.0,
            limit: None,
            remaining: None,
            currency_code: "USD".to_string(),
            currency_symbol: Some("$".to_string()),
            period: "Wallet".to_string(),
            resets_at: None,
            formatted_used: "$0.00".to_string(),
            formatted_limit: None,
            balance: Some(5.0),
            balance_updated_at: None,
            account_id: None,
            formatted_balance: Some("$5.00".to_string()),
            daily: Vec::new(),
            always_visible: false,
        });

        let selected = selected_usage_window(&snapshot, &Settings::default());
        assert!((selected.used_percent - 0.0).abs() < f64::EPSILON);
        assert!((selected.remaining_percent - 100.0).abs() < f64::EPSILON);
        assert!(selected.is_informational);
    }

    #[test]
    fn aihubmix_recharge_anchor_drives_floatbar_depletion_metric() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "aihubmix".to_string();
        snapshot.display_name = "AIHubMix".to_string();
        snapshot.source_label = "api".to_string();
        snapshot.primary = window(30.0);
        snapshot.secondary = None;
        snapshot.cost = Some(crate::commands::CostSnapshotBridge {
            used: 3.0,
            limit: Some(10.0),
            remaining: Some(7.0),
            currency_code: "USD".to_string(),
            currency_symbol: Some("$".to_string()),
            period: "Credits".to_string(),
            resets_at: None,
            formatted_used: "$3.00".to_string(),
            formatted_limit: Some("$10.00".to_string()),
            balance: Some(7.0),
            balance_updated_at: None,
            account_id: None,
            formatted_balance: Some("$7.00".to_string()),
            daily: Vec::new(),
            always_visible: false,
        });

        let selected = selected_usage_window(&snapshot, &Settings::default());
        assert!((selected.used_percent - 30.0).abs() < f64::EPSILON);
        assert!((selected.remaining_percent - 70.0).abs() < f64::EPSILON);
        assert!(!selected.is_informational);
    }

    #[test]
    fn bai_funded_credit_percentage_drives_floatbar_metric() {
        let mut snapshot = snapshot();
        snapshot.provider_id = "bai".to_string();
        snapshot.display_name = "b.ai".to_string();
        snapshot.source_label = "browser-bridge".to_string();
        snapshot.primary = window(46.6666666667);
        snapshot.secondary = Some(RateWindowSnapshot {
            used_percent: 20.0,
            remaining_percent: 80.0,
            window_minutes: None,
            resets_at: None,
            reset_description: Some("8M purchased remaining of 10M".to_string()),
            is_exhausted: false,
            is_informational: false,
            reserve_percent: None,
            reserve_description: None,
            reserve_will_last_to_reset: false,
            reserve_eta_seconds: None,
        });
        snapshot.cost = Some(crate::commands::CostSnapshotBridge {
            used: 3_000_000.0,
            limit: Some(15_000_000.0),
            remaining: Some(12_000_000.0),
            currency_code: "points".to_string(),
            currency_symbol: None,
            period: "Funded credits".to_string(),
            resets_at: None,
            formatted_used: "3000000.00 points".to_string(),
            formatted_limit: Some("15000000.00 points".to_string()),
            balance: Some(12_000_000.0),
            balance_updated_at: None,
            account_id: None,
            formatted_balance: Some("12000000.00 points".to_string()),
            daily: Vec::new(),
            always_visible: false,
        });

        let selected = selected_usage_window(&snapshot, &Settings::default());
        assert!((selected.used_percent - 46.6666666667).abs() < f64::EPSILON);
        assert!((selected.remaining_percent - 53.3333333333).abs() < f64::EPSILON);
        assert!(!selected.is_informational);
    }

    #[test]
    fn balance_without_limit_does_not_change_other_providers() {
        let mut snapshot = snapshot();
        snapshot.primary = window(40.0);
        snapshot.secondary = None;
        snapshot.cost = Some(crate::commands::CostSnapshotBridge {
            used: 15.0,
            limit: None,
            remaining: None,
            currency_code: "USD".to_string(),
            currency_symbol: Some("$".to_string()),
            period: "Workspace".to_string(),
            resets_at: None,
            formatted_used: "$15.00".to_string(),
            formatted_limit: None,
            balance: Some(5.0),
            balance_updated_at: None,
            account_id: None,
            formatted_balance: Some("$5.00".to_string()),
            daily: Vec::new(),
            always_visible: false,
        });

        let selected = selected_usage_window(&snapshot, &Settings::default());
        assert!((selected.used_percent - 40.0).abs() < f64::EPSILON);
        assert!((selected.remaining_percent - 60.0).abs() < f64::EPSILON);
    }

    #[test]
    fn presentation_payload_flattens_the_snapshot_and_selected_metric() {
        let presentation = crate::commands::ProviderUsagePresentationSnapshot::new(
            snapshot(),
            &Settings::default(),
        );
        let value = serde_json::to_value(presentation).expect("serialize presentation");

        assert_eq!(value["providerId"], "codex");
        assert_eq!(value["selectedMetric"]["usedPercent"], 60.0);
        assert!(value.get("snapshot").is_none());
    }
}
