import { useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { useAppStore } from "../../shared/store/appStore";
import { saveUiPreferences, useUiPreferences } from "../../shared/store/uiPreferences";
import { Button } from "../../shared/ui/Button";
import { Icon } from "../../shared/ui/Icon";
import { StatusPill } from "../../shared/ui/StatusPill";
import { Switch } from "../../shared/ui/Switch";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import {
  DEFAULT_VISIBLE_HARNESS_CLIENTS,
  harnessClientSettingsStatus,
  harnessClients,
  normalizeVisibleHarnessClientIds,
  type HarnessClientId,
  type HarnessState,
} from "../harness/harnessClients";
import styles from "./HarnessClientsSettingsCard.module.scss";

export function HarnessClientsSettingsCard() {
  const navigate = useNavigate();
  const message = useMessage();
  const {
    cursorHarness,
    devinStatus,
    devinHostStatus,
    codexStatus,
    claudeStatus,
    claudeTakeover,
  } = useAppStore();
  const preferences = useUiPreferences();
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);

  const normalized = normalizeVisibleHarnessClientIds(preferences.visibleHarnessClients);
  const visibleIds = normalized ?? [...DEFAULT_VISIBLE_HARNESS_CLIENTS];
  const visibleSet = new Set<HarnessClientId>(visibleIds);
  const isDefault = normalized === null
    || (normalized.length === DEFAULT_VISIBLE_HARNESS_CLIENTS.length
      && normalized.every((id, index) => id === DEFAULT_VISIBLE_HARNESS_CLIENTS[index]));

  const harnessState: HarnessState = {
    cursorHarness,
    devinStatus,
    devinHostStatus,
    codexStatus,
    claudeStatus,
    claudeTakeover,
  };

  const toggleClient = async (id: HarnessClientId, enabled: boolean) => {
    if (savingRef.current) return;
    const nextSet = new Set<HarnessClientId>(visibleSet);
    if (enabled) nextSet.add(id);
    else nextSet.delete(id);
    const nextIds = harnessClients.filter((client) => nextSet.has(client.id)).map((client) => client.id);
    if (nextIds.length === 0) return;

    savingRef.current = true;
    try {
      setSaving(true);
      const saved = await saveUiPreferences({ visibleHarnessClients: nextIds }, { rollbackOnFailure: true });
      if (!saved) message.error(t("保存接入客户端设置失败，请稍后重试"));
    } catch (cause) {
      message.error(cause);
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  const resetDefault = async () => {
    if (savingRef.current) return;
    savingRef.current = true;
    try {
      setSaving(true);
      const saved = await saveUiPreferences({ visibleHarnessClients: null }, { rollbackOnFailure: true });
      if (!saved) message.error(t("恢复默认接入客户端失败，请稍后重试"));
    } catch (cause) {
      message.error(cause);
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  return <TitledCard
    title={t("接入客户端")}
    description={t("选择显示在顶栏「接入」与切换栏中的客户端。关闭仅隐藏入口，不影响底层接管与服务配置。")}
    action={<Button size="small" variant="ghost" disabled={saving || isDefault} onClick={() => void resetDefault()}>
      {t("恢复默认")}
    </Button>}
  >
    {harnessClients.map((client) => {
      const enabled = visibleSet.has(client.id);
      const status = harnessClientSettingsStatus(enabled, client.entry(harnessState));
      const isLastEnabled = enabled && visibleIds.length <= 1;
      return <div key={client.id} className={styles.row}>
        <button
          type="button"
          className={styles.clientLink}
          onClick={() => void navigate(client.path)}
        >
          {typeof client.icon === "string"
            ? <Icon src={client.icon} size="1.15em" />
            : <Icon icon={client.icon} size="1.15em" />}
          <span className={styles.clientMeta}>
            <strong>{client.label}</strong>
            {status && <StatusPill tone={status.tone}>{status.label}</StatusPill>}
          </span>
        </button>
        <div className={styles.switchWrap} title={isLastEnabled ? t("至少需要保留一个显示的接入客户端") : undefined}>
          {isLastEnabled && <small className={styles.lockHint}>{t("至少需要保留一个显示的接入客户端")}</small>}
          <Switch
            checked={enabled}
            disabled={saving || isLastEnabled}
            label={client.label}
            onChange={(next) => void toggleClient(client.id, next)}
          />
        </div>
      </div>;
    })}
  </TitledCard>;
}
