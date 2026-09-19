import type {
  BootstrapState,
  ProviderCatalogEntry,
  ProviderUsageSnapshot,
  SettingsUpdate,
} from "../../../types/bridge";
import { ProviderDetailPane } from "../providers/ProviderDetailPane";

interface ProvidersTabProps {
  settings: BootstrapState["settings"];
  providers: ProviderCatalogEntry[];
  set: (patch: SettingsUpdate) => void;
  saving: boolean;
  /** Provider selected in the Settings sidebar. */
  providerId: string | null;
  /** Live usage snapshots, shared with the sidebar's status dots. */
  snapshots: ProviderUsageSnapshot[];
}

/**
 * Detail pane of one provider. The provider list itself lives in the
 * Settings sidebar (`SettingsSidebar`), as on macOS.
 */
export default function ProvidersTab({
  settings,
  providers,
  set,
  saving,
  providerId,
  snapshots,
}: ProvidersTabProps) {
  const entry = providers.find((p) => p.id === providerId) ?? null;
  const liveSnapshot =
    snapshots.find((snapshot) => snapshot.providerId === providerId) ?? null;

  return (
    <ProviderDetailPane
      providerId={entry?.id ?? null}
      settings={settings}
      catalog={providers}
      liveSnapshot={liveSnapshot}
      cookieDomain={entry?.cookieDomain ?? null}
      resetTimeRelative={settings.resetTimeRelative}
      showAsUsed={settings.showAsUsed}
      providerMetrics={settings.providerMetrics}
      copilotSeatCreditEntitlement={settings.copilotSeatCreditEntitlement}
      providerAccentColors={settings.providerAccentColors}
      wayfinderGatewayUrl={settings.wayfinderGatewayUrl ?? "http://127.0.0.1:8088"}
      hidePersonalInfo={settings.hidePersonalInfo}
      settingsDisabled={saving}
      onSettingsChange={set}
    />
  );
}

function mergeFilteredOrder(
  fullOrder: string[],
  visibleIds: Set<string>,
  reorderedVisibleIds: string[],
): string[] {
  const nextVisible = [...reorderedVisibleIds];
  return fullOrder.map((id) =>
    visibleIds.has(id) ? (nextVisible.shift() ?? id) : id,
  );
}

// ── Provider sidebar subtitle helpers (port of
//    rust/src/native_ui/preferences.rs::provider_sidebar_subtitle). ─────

function deriveProviderStatus(
  isEnabled: boolean,
  snap: ProviderUsageSnapshot | null,
): ProviderSidebarStatus {
  if (!isEnabled) return "disabled";
  if (!snap) return "loading";
  if (snap.error) return "error";
  const updatedMs = new Date(snap.updatedAt).getTime();
  if (Number.isFinite(updatedMs)) {
    const ageMins = (Date.now() - updatedMs) / 60_000;
    if (ageMins > 10) return "stale";
  }
  return "ok";
}

/**
 * Minimal port of `provider_sidebar_source_hint`
 * (rust/src/native_ui/preferences.rs:3753). When we have a live snapshot the
 * backend-supplied `sourceLabel` wins; otherwise we fall back to the neutral
 * "Not detected" / "Disabled" copy.
 */
function providerSidebarSubtitle(
  providerId: string,
  isEnabled: boolean,
  snap: ProviderUsageSnapshot | null,
  t: (key: LocaleKey) => string,
): string {
  if (!isEnabled) {
    return `${t("ProviderDisabled")} — ${providerSourceHintShort(providerId, t)}`;
  }
  if (!snap) {
    return t("WaitingForUsage");
  }
  const source = snap.sourceLabel || providerSourceHintShort(providerId, t);
  return source;
}

function providerSourceHintShort(
  providerId: string,
  t: (key: LocaleKey) => string,
): string {
  const id = providerId.toLowerCase();
  switch (id) {
    case "cursor":
    case "factory":
    case "droid":
    case "kimi":
    case "kimik2":
    case "augment":
    case "opencode":
    case "amp":
    case "ollama":
    case "alibaba":
    case "infini":
    case "manus":
    case "mimo":
    case "zoommate":
    case "notion":
    case "t3chat":
    case "commandcode":
    case "geminiapps":
    case "gemini-api":
    case "bai":
      return t("ProviderSourceWebShort");
    case "gemini":
    case "antigravity":
    case "jetbrains":
      return t("ProviderSourceCliShort");
    case "copilot":
      return t("ProviderSourceOauthShort");
    case "zai":
    case "vertexai":
    case "openrouter":
    case "bedrock":
    case "nanogpt":
    case "warp":
    case "deepinfra":
    case "aiand":
    case "zenmux":
    case "clinepass":
    case "neuralwatt":
    case "doubao":
    case "crof":
    case "stepfun":
    case "venice":
    case "openaiapi":
    case "elevenlabs":
    case "deepgram":
    case "groq":
    case "llmproxy":
    case "xai":
    case "fireworks":
    case "meta":
    case "orcarouter":
    case "aihubmix":
      return t("ProviderSourceApiShort");
    case "kiro":
      return t("ProviderSourceKiroEnvShort");
    case "claude":
    case "codex":
    case "minimax":
    default:
      return t("ProviderSourceAutoShort");
  }
}

function providerSidebarMetric(
  snap: ProviderUsageSnapshot | null,
): string | undefined {
  if (!snap) return undefined;
  const rate = selectSingleMetricUsageWindow(snap);
  if (Number.isFinite(rate.usedPercent)) {
    return `${Math.round(Math.max(0, rate.usedPercent))}%`;
  }
  return undefined;
}
