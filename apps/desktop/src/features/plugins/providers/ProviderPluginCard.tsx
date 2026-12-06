import { useRef, useState } from "react";
import { api, pluginText, type PluginDescriptor, type PluginImportFile } from "../../../shared/api";
import { useI18n } from "../../../i18n/store";
import { appStore } from "../../../shared/store/appStore";
import { ActionMenu, type ActionMenuItem } from "../../../shared/ui/ActionMenu";
import { Card } from "../../../shared/ui/Card";
import { ConfirmDialog } from "../../../shared/ui/ConfirmDialog";
import { Icon } from "../../../shared/ui/Icon";
import { StatusPill } from "../../../shared/ui/StatusPill";
import { useMessage } from "../../../shared/ui/message";
import { downloadIcon, uploadIcon } from "../../../shared/ui/icons";
import { writeFailureText } from "../../harness/harnessErrorText";
import { importBatches, importSizeProblem, MAX_IMPORT_FILE_BYTES, MAX_IMPORT_TOTAL_BYTES } from "../importLimits";
import { isAccountConfigured, pluginAccountCount, pluginModelCounts, type PluginDialogMode } from "../pluginSections";
import styles from "../PluginManagementPage.module.scss";

/** 账号类插件卡片：账号导入、模型统计、批量导入/导出。 */
export function ProviderPluginCard({ plugin, onOpen }: {
  plugin: PluginDescriptor;
  onOpen: (pluginId: string, mode: Extract<PluginDialogMode, "add" | "settings">) => void;
}) {
  const { locale } = useI18n();
  const message = useMessage();
  const importInput = useRef<HTMLInputElement>(null);
  const [importing, setImporting] = useState(false);
  const [confirmExport, setConfirmExport] = useState(false);
  const configured = isAccountConfigured(plugin);
  const accountCount = pluginAccountCount(plugin);
  const models = pluginModelCounts(plugin);
  const subtitle = plugin.providers.map((provider) => pluginText(provider.displayName, locale)).join(" · ") || plugin.id;
  const importResource = plugin.resources.find((resource) => resource.import);
  const exportResource = plugin.resources.find((resource) => resource.resources.length > 0);
  const exportUrl = exportResource
    ? api.pluginResourceExportUrl(plugin.id, exportResource.type)
    : null;

  const importFiles = async (files: FileList | null) => {
    if (!files?.length || !importResource) return;
    const selected = [...files];
    const problem = importSizeProblem(selected);
    if (problem) {
      // 在读任何文件之前说清楚：导入失败的原因是体积，不是格式或账号。
      message.error(problem.kind === "file-too-large"
        ? t("单个导入文件不能超过 {limit}（{name} 超了）。", { limit: formatBytes(MAX_IMPORT_FILE_BYTES), name: problem.name })
        : t("一次导入的总大小不能超过 {limit}；请分批导入。", { limit: formatBytes(MAX_IMPORT_TOTAL_BYTES) }),
      { duration: 8_000 });
      if (importInput.current) importInput.current.value = "";
      return;
    }
    setImporting(true);
    let done = 0;
    let refreshed = false;
    try {
      // 分批提交：一次请求体过大同样会被服务端拒绝。中途失败时前面几批已经落库，
      // 提示里要说清"已导入到第几个文件"，否则用户会以为整批都没生效。
      const batches = importBatches(selected);
      const totals = { added: 0, updated: 0, warnings: [] as string[], modelSyncError: null as string | null };
      for (const batch of batches) {
        let result;
        try {
          const entries: PluginImportFile[] = await Promise.all(
            batch.map(async (file) => ({ name: file.name, content: await file.text() })),
          );
          result = await api.importPluginResources(plugin.id, importResource.type, entries);
        } catch (cause) {
          // 写超时要说"结果未知"：导入是分批 POST，超时那一批可能已经在服务端落库了，
          // 直接说"失败"会让人原样重来一次。
          const reason = writeFailureText(cause);
          const partial = done > 0
            ? t("已导入 {count} 个文件后失败：{error}", { count: done, error: reason })
            : reason;
          throw new Error(partial);
        }
        done += batch.length;
        totals.added += result.added;
        totals.updated += result.updated;
        totals.warnings.push(...result.warnings);
        totals.modelSyncError ??= result.modelSyncError;
      }
      await appStore.refreshPlugins();
      refreshed = true;
      const summary = t("导入完成：新增 {added}，更新 {updated}", { added: totals.added, updated: totals.updated });
      if (totals.modelSyncError) {
        message(t("账号已保存，但同步模型失败：{error}", { error: totals.modelSyncError }), { duration: 5000 });
      } else if (totals.warnings.length > 0) {
        message(`${summary} · ${totals.warnings.join("; ")}`, { duration: 5000 });
      } else {
        message(summary);
      }
    } catch (cause) {
      message.error(cause, { duration: 8000 });
    } finally {
      setImporting(false);
      if (importInput.current) importInput.current.value = "";
      // 中途失败时前面的批次已经落库，界面必须跟着刷新，否则用户以为一个都没导入。
      if (done > 0 && !refreshed) void appStore.refreshPlugins();
    }
  };

  const moreItems: ActionMenuItem[] = [
    ...(importResource
      ? [
          {
            id: "import",
            label: importing ? t("正在导入…") : t("批量导入"),
            disabled: importing,
            onSelect: () => importInput.current?.click(),
          },
        ]
      : []),
    ...(exportResource
      ? [
          {
            id: "export",
            label: t("批量导出"),
            onSelect: () => setConfirmExport(true),
          },
        ]
      : []),
  ];

  return (
    <>
      <Card className={styles.pluginCard}>
        <div className={styles.pluginCardTop}>
          <img className={styles.pluginIcon} src={plugin.icon} alt="" />
          <div className={styles.pluginIdentity}>
            <span className={styles.pluginName}>{plugin.name}</span>
            <span className={styles.pluginId}>{subtitle}</span>
          </div>
          <StatusPill tone={configured ? "ok" : "idle"}>{configured ? t("已配置") : t("未配置")}</StatusPill>
        </div>
        <div className={styles.pluginStats}>
          <span><strong>{accountCount}</strong>{t("个账号")}</span>
          <span><strong>{models.total}</strong>{t("个模型")}</span>
          <span><strong>{models.enabled}</strong>{t("个已启用")}</span>
          {plugin.version && <span className={styles.pluginVersion}>v{plugin.version}</span>}
        </div>
        {plugin.author && <div className={styles.pluginAuthor}>{plugin.author}</div>}
        <div className={styles.cardActions}>
          <button type="button" className={styles.primaryAction} onClick={() => onOpen(plugin.id, "add")}>
            <Icon icon={downloadIcon} size="1em" />{t("添加账号")}
          </button>
          {configured && <button type="button" className={styles.secondaryAction} onClick={() => onOpen(plugin.id, "settings")}>
            <Icon icon={uploadIcon} size="1em" />{t("账号管理")}
          </button>}
          {moreItems.length > 0 && <span className={styles.moreAction}>
            <ActionMenu label={t("更多")} items={moreItems} />
          </span>}
          {importResource && (
            <input
              ref={importInput}
              type="file"
              hidden
              accept={importResource.import?.accept.join(",")}
              multiple={importResource.import?.multiple ?? false}
              onChange={(event) => void importFiles(event.target.files)}
            />
          )}
        </div>
      </Card>
      <ConfirmDialog
        open={confirmExport}
        title={t("导出账号凭据")}
        destructive
        confirmLabel={t("继续导出")}
        onCancel={() => setConfirmExport(false)}
        onConfirm={() => {
          setConfirmExport(false);
          if (exportUrl) void api.openExternalUrl(exportUrl);
        }}
      >
        <p>{t("导出文件包含账号的访问令牌和刷新令牌，可被他人用来登录该账号。请只保存在可信位置，不要发送给他人。")}</p>
      </ConfirmDialog>
    </>
  );
}

function formatBytes(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value < 10 ? value.toFixed(1) : value.toFixed(0)} ${units[unit]}`;
}
