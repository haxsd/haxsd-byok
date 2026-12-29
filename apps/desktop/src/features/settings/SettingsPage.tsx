import { useState, type ReactNode } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";
import { PageContent } from "../../shell/layout/PageContent";
import { PageActions } from "../../shell/PageActions";
import { setLocalePreference, useI18n, type LocalePreference } from "../../i18n/store";
import { appStore, useAppStore } from "../../shared/store/appStore";
import { themeOptions } from "../../shared/theme/theme";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { EmptyState } from "../../shared/ui/EmptyState";
import { PageTitle } from "../../shared/ui/PageTitle";
import { SearchInput } from "../../shared/ui/SearchInput";
import { Select } from "../../shared/ui/Select";
import { Switch } from "../../shared/ui/Switch";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import { searchIcon } from "../../shared/ui/icons";
import { ScrollableContent } from "../../shared/virtual/ScrollableContent";
import { AppLifecycleSettingsCard } from "./AppLifecycleSettingsCard";
import { CompactionSettingsCard } from "./CompactionSettingsCard";
import { DiagnosticsCard } from "./DiagnosticsCard";
import { ExternalApiSettingsCard } from "./ExternalApiSettingsCard";
import { HarnessClientsSettingsCard } from "./HarnessClientsSettingsCard";
import { HarnessHealthCard } from "./HarnessHealthCard";
import { NetworkSettingsCard } from "./NetworkSettingsCard";
import { PortSettingsCard } from "./PortSettingsCard";
import { PricingSettingsCard } from "./PricingSettingsCard";
import { StorageSettingsCard } from "./StorageSettingsCard";
import { UpdateCard } from "./UpdateCard";
import { VisionSettingsCard } from "./VisionSettingsCard";
import { WebSearchSettingsCard } from "./WebSearchSettingsCard";
import { settingsDestinations, settingsSections, visibleSettingsItems, visibleSettingsSections, type SettingsItemId } from "./settingsNavigation";
import styles from "./SettingsPage.module.scss";

export function SettingsPage() {
  const message = useMessage();
  const { detailed, developerMode, theme } = useAppStore();
  const { preference } = useI18n();
  const navigate = useNavigate();
  const [params, setParams] = useSearchParams();
  const [saving, setSaving] = useState<"recording" | "developer" | null>(null);
  const sections = settingsSections(developerMode);
  const selected = sections.find(section => section.id === params.get("section"))?.id ?? "general";
  const query = params.get("q") ?? "";
  const shown = visibleSettingsSections(sections, selected, query);
  // 取数的卡片用这个集合决定要不要发请求（卡片本身仍然挂着，草稿不丢）。
  const visibleItems = visibleSettingsItems(sections, selected, query);
  const select = (section: string) => setParams({ section }, { replace: true });
  const updateRecording = async (enabled: boolean) => {
    setSaving("recording");
    await appStore.updateDetailed(enabled);
    const next = appStore.getSnapshot();
    setSaving(null);
    if (next.detailed === enabled && !next.error) message(enabled ? t("已开启保存请求与响应") : t("已关闭保存请求与响应"));
    else message.error(next.error ?? t("保存失败"));
  };
  const updateDeveloper = async (enabled: boolean) => {
    setSaving("developer");
    if (await appStore.updateDeveloperMode(enabled)) message(t("已保存，日志级别修改需重启软件。"));
    else message.error(appStore.getSnapshot().error ?? t("保存失败"));
    setSaving(null);
  };
  const items: Record<SettingsItemId, ReactNode> = {
    appearance: <TitledCard title={t("外观与语言")}>
      <div className={styles.settingRow}>
        <strong>{t("界面语言")}</strong>
        <div className={styles.languageControl}><Select value={preference} ariaLabel={t("界面语言")} options={[
          { value: "system", label: t("跟随系统") }, { value: "zh-CN", label: "简体中文" }, { value: "en-US", label: "English" }, { value: "ru-RU", label: "Русский" },
        ]} onChange={value => setLocalePreference(value as LocalePreference)} /></div>
      </div>
      <div className={styles.settingRow}>
        <strong>{t("主题")}</strong>
        <div className={styles.themeOptions}>{themeOptions.map(({ id }) => <button type="button" key={id} className={styles.themeOption} aria-pressed={theme === id} onClick={() => appStore.selectTheme(id)}>
          <span className={styles.themeSwatch} data-theme-id={id} aria-hidden="true" />
          <span className={styles.themeLabel}>{id === "midnight" ? t("午夜靛蓝") : id === "default-dark" ? t("默认暗色") : t("默认亮色")}</span>
        </button>)}</div>
      </div>
    </TitledCard>,
    app: <AppLifecycleSettingsCard />,
    "harness-clients": <HarnessClientsSettingsCard />,
    vision: <VisionSettingsCard visible={visibleItems.has("vision")} />,
    proxy: <NetworkSettingsCard visible={visibleItems.has("proxy")} />,
    "external-api": <ExternalApiSettingsCard visible={visibleItems.has("external-api")} />,
    "web-search": <WebSearchSettingsCard visible={visibleItems.has("web-search")} />,
    recording: <TitledCard title={t("调用记录")}>
      <div className={styles.settingRow}>
        <div><strong>{t("保存请求与响应")}</strong><small>{t("可能包含对话及敏感内容，并增加磁盘占用。关闭时只保存时间、状态与用量。")}</small></div>
        <Switch checked={detailed} disabled={saving !== null} label={t("保存请求与响应")} onChange={value => void updateRecording(value)} />
      </div>
    </TitledCard>,
    pricing: <PricingSettingsCard />,
    compaction: <CompactionSettingsCard visible={visibleItems.has("compaction")} />,
    storage: <StorageSettingsCard visible={visibleItems.has("storage")} />,
    developer: <TitledCard title={t("开发者模式")}>
      <div className={styles.settingRow}>
        <div><strong>{t("显示开发者信息")}</strong><small>{t("显示内部标识、协议字段和端口设置；详细日志需重启后生效。")}</small></div>
        <Switch checked={developerMode} disabled={saving !== null} label={t("开发者模式")} onChange={value => void updateDeveloper(value)} />
      </div>
    </TitledCard>,
    "harness-health": <HarnessHealthCard visible={visibleItems.has("harness-health")} />,
    ports: <PortSettingsCard />,
    diagnostics: <DiagnosticsCard visible={visibleItems.has("diagnostics")} />,
    update: <UpdateCard />,
  };
  const destinations = settingsDestinations(query);

  const content = <div className={styles.page}>
    <nav className={styles.categories} aria-label={t("设置分类")}>
      {sections.map(section => <button type="button" key={section.id} className={styles.category} aria-current={!query && selected === section.id ? "page" : undefined} onClick={() => select(section.id)}>{section.label}</button>)}
    </nav>
    <ScrollableContent className={styles.content} contentClassName={styles.contentInner} resetKey={`${selected}|${query}`}>
      {/* 卡片全部保持挂载（草稿、折叠、编辑态在切分区与搜索时不丢），隐藏的区域不可见也不可聚焦。
          但取数的卡片只在被显示时才拉数据：靠 `hidden` 挡不住副作用，以前一进设置页就替五个
          分区里所有卡片各发一轮请求。 */}
      {sections.map(section => <section key={section.id} hidden={!shown.some(item => item.id === section.id)} className={styles.cards} aria-label={section.label}>
        {query.trim() && <h2 className={styles.resultsHeading}>{section.label}</h2>}
        {section.items.map(item => <div key={item.id} hidden={!visibleItems.has(item.id)}>{items[item.id]}</div>)}
      </section>)}
      {destinations.map(item => <Card key={item.label} className={styles.settingRow}><strong>{item.label}</strong><Button size="small" onClick={() => void navigate(item.path)}>{t("打开对应页面")}</Button></Card>)}
      {shown.length === 0 && destinations.length === 0 && <Card><EmptyState
        icon={searchIcon}
        title={t("没有匹配的设置")}
        description={t("换个关键词，或清除搜索框。")}
        actions={<Button size="small" onClick={() => setParams({ section: selected }, { replace: true })}>{t("清除筛选")}</Button>}
      /></Card>}
    </ScrollableContent>
  </div>;
  return <>
    <PageActions><SearchInput className={styles.search} value={query} ariaLabel={t("搜索设置")} placeholder={t("搜索设置…")} onValueChange={value => setParams(value ? { section: selected, q: value } : { section: selected }, { replace: true })} /></PageActions>
    <PageContent fixed title={<PageTitle title={t("系统设置")} />} contentClassName={styles.pageContent} sections={[{ key: "settings", estimatedHeight: 720, content }]} />
  </>;
}
