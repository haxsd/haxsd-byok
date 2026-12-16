import { pluginText, type PluginDescriptor } from "../../../shared/api";
import { useI18n } from "../../../i18n/store";
import { Card } from "../../../shared/ui/Card";
import { Icon } from "../../../shared/ui/Icon";
import { StatusPill } from "../../../shared/ui/StatusPill";
import { puzzleIcon } from "../../../shared/ui/icons";
import {
  integrationModelSummary,
  integrationPill,
  integrationStatusSummary,
  type IntegrationHostState,
} from "../integrationPill";
import styles from "../PluginManagementPage.module.scss";

/**
 * 功能扩展卡片：不展示账号/模型“导入”动作，只回答三件事——
 * 网关是否在跑、Hub 接入是否启用、打开后能做什么。
 */
export function IntegrationCard({ plugin, hostState, onOpen }: {
  plugin: PluginDescriptor;
  hostState: IntegrationHostState | null;
  onOpen?: (pluginId: string) => void;
}) {
  const { locale } = useI18n();
  const integrations = plugin.integrations ?? [];
  const summary = integrationStatusSummary(hostState);
  const modelSummary = integrationModelSummary(hostState);
  const badge = integrationPill(hostState);
  const subtitle = integrations.map((integration) => pluginText(integration.displayName, locale)).join(" · ") || plugin.id;

  return (
    <Card className={`${styles.pluginCard} ${styles.integrationCard}`}>
      <div className={styles.pluginCardTop}>
        <img className={styles.pluginIcon} src={plugin.icon} alt="" />
        <div className={styles.pluginIdentity}>
          <span className={styles.pluginName}>{plugin.name}</span>
          <span className={styles.pluginId}>{subtitle}</span>
        </div>
        <StatusPill tone={badge.tone}>{badge.label}</StatusPill>
      </div>
      <div className={styles.integrationFacts}>
        {summary
          ? <>
              <span className={styles.integrationStatusLine} data-tone={badge.tone}>{summary.gateway}</span>
              <span className={styles.integrationStatusLine}>{summary.clients}</span>
              {modelSummary && <span className={styles.integrationStatusLine}>{modelSummary}</span>}
            </>
          : <span className={styles.integrationStatusLine}>{t("暂时读不到接入状态。")}</span>}
      </div>
      <div className={styles.integrationFoot}>
        {plugin.author && <span>{plugin.author}</span>}
        {plugin.version && <span className={styles.pluginVersion}>v{plugin.version}</span>}
      </div>
      {onOpen && <div className={styles.cardActions}>
        <button type="button" className={styles.primaryAction} onClick={() => onOpen(plugin.id)}>
          <Icon icon={puzzleIcon} size="1em" />{t("打开集成")}
        </button>
      </div>}
    </Card>
  );
}
