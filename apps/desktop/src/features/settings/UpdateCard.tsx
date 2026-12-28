import { useEffect, useRef, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { api } from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { TitledCard } from "../../shared/ui/TitledCard";
import { forgetPendingUpdate, rememberPendingUpdate, usePendingUpdateOutcome } from "./pendingUpdate";
import { useAvailableUpdate } from "./startupUpdateCheck";
import { NOT_APPLIED, classifyUpdateFailure, describeUpdateFailure, type UpdateFailure } from "./updateFailure";
import styles from "./SettingsPage.module.scss";

const RELEASES_URL = "https://github.com/haxsd/haxsd-byok/releases/latest";

type PortableUpdateInfo = {
  version: string;
  notes: string;
  url: string;
  signature: string;
};

/** 卡片底部的状态行：一句已翻译好的说明，或一次带分类的失败。 */
type UpdateStatus =
  | { kind: "none" }
  | { kind: "notice"; text: string }
  | { kind: "failure"; phase: "download" | "install"; failure: UpdateFailure };

/**
 * In-app updates. The signed release manifest lives next to the installer in the
 * product's own repository, so the app can update itself without sending the user
 * back to a download page.
 *
 * 下载与安装分成两步（`download()` + `install()`），因为两者失败的原因完全不同：
 * 下载失败是到 GitHub 的连接问题，安装失败常常是 Windows 没放行未签名的安装包
 * （Smart App Control / 代码完整性会拦下这类安装包）。合成一步时这两种原因
 * 都只剩一句英文系统错误，用户既看不出原因，也看不出下一步该换代理还是改系统策略。
 */
export function UpdateCard() {
  const [version, setVersion] = useState<string | null>(null);
  const [versionError, setVersionError] = useState<string | null>(null);
  const [portable, setPortable] = useState<boolean | null>(null);
  // 读不到运行模式时「检查更新」会永久灰掉且没有原因；记下失败并提供重试。
  const [infoError, setInfoError] = useState(false);
  const [infoAttempt, setInfoAttempt] = useState(0);
  const [update, setUpdate] = useState<Update | null>(null);
  const [portableUpdate, setPortableUpdate] = useState<PortableUpdateInfo | null>(null);
  const [downloaded, setDownloaded] = useState(false);
  const [checking, setChecking] = useState(false);
  const [applying, setApplying] = useState(false);
  const [progress, setProgress] = useState<number | null>(null);
  const [status, setStatus] = useState<UpdateStatus>({ kind: "none" });
  const lastApply = usePendingUpdateOutcome();
  const availableUpdate = useAvailableUpdate();
  const autoCheckedRef = useRef(false);
  const busy = checking || applying;

  useEffect(() => () => {
    void update?.close().catch(() => undefined);
  }, [update]);

  // Runtime version is a native capability; browser previews read it from the management API.
  useEffect(() => {
    let cancelled = false;
    setInfoError(false);
    void api.appInfo()
      .then(info => {
        if (cancelled) return;
        setVersion(info.version);
        setPortable(info.portable);
      })
      .catch(() => {
        if (!cancelled) setInfoError(true);
        return getVersion()
          .then(value => { if (!cancelled) setVersion(value); })
          .catch(cause => { if (!cancelled) setVersionError(String(cause)); });
      });
    return () => { cancelled = true; };
  }, [infoAttempt]);

  const checkForUpdate = async () => {
    if (portable === null) return;
    setChecking(true);
    setStatus({ kind: "none" });
    setUpdate(null);
    setPortableUpdate(null);
    setDownloaded(false);
    setProgress(null);
    try {
      const current = version ?? await getVersion();
      if (portable) {
        const found = await invoke<PortableUpdateInfo | null>("check_portable_update");
        if (!found) {
          setStatus({ kind: "notice", text: t("已是最新版本（{version}）", { version: current }) });
          return;
        }
        setPortableUpdate(found);
        return;
      }
      const found = await check();
      if (!found) {
        setStatus({ kind: "notice", text: t("已是最新版本（{version}）", { version: current }) });
        return;
      }
      setUpdate(found);
    } catch (cause) {
      const failure = classifyUpdateFailure(cause);
      if (failure.kind === "network") {
        setStatus({ kind: "failure", phase: "download", failure });
      } else {
        setStatus({ kind: "notice", text: cause instanceof Error ? cause.message : String(cause) });
      }
    } finally {
      setChecking(false);
    }
  };

  useEffect(() => {
    if (portable === null) return;
    if (autoCheckedRef.current) return;
    if (!availableUpdate || update !== null || portableUpdate !== null || checking || applying || status.kind !== "none") return;
    autoCheckedRef.current = true;
    void checkForUpdate();
  }, [availableUpdate, update, portableUpdate, checking, applying, status.kind, portable]);

  /** 下载：失败只可能是连接或配额问题，说清"下载失败"就够。 */
  const downloadStep = async (target: Update) => {
    let total = 0;
    let received = 0;
    try {
      await target.download((event) => {
        if (event.event === "Started") {
          total = event.data.contentLength ?? 0;
          received = 0;
          setProgress(0);
        } else if (event.event === "Progress") {
          received += event.data.chunkLength;
          setProgress(total > 0 ? Math.min(100, Math.round((received / total) * 100)) : null);
        } else if (event.event === "Finished") {
          setProgress(100);
        }
      });
      setDownloaded(true);
      return true;
    } catch (cause) {
      setProgress(null);
      setStatus({ kind: "failure", phase: "download", failure: classifyUpdateFailure(cause) });
      return false;
    }
  };

  /** 安装：Windows 上这一句之后本进程就结束了，所以期望值与提示都要先落下。 */
  const installStep = async (target: Update) => {
    let remembered = false;
    try {
      remembered = await rememberPendingUpdate(target.currentVersion, target.version);
    } catch {
      remembered = false;
    }
    if (!remembered) {
      setStatus({ kind: "notice", text: t("未能写入升级记录（服务可能正忙），请稍后重试安装。") });
      return;
    }
    // 通知后端写优雅退出标记，避免 Windows NSIS 安装器直接结束旧进程时被收尾助手误判为崩溃。
    await api.prepareUpdateExit().catch(() => undefined);
    setStatus({ kind: "notice", text: t("安装程序已启动，应用将退出；重启后会自动核对是否装上了") });
    try {
      await target.install();
    } catch (cause) {
      await forgetPendingUpdate();
      setStatus({ kind: "failure", phase: "install", failure: classifyUpdateFailure(cause) });
      return;
    }
    try {
      await relaunch();
    } catch (cause) {
      setStatus({ kind: "failure", phase: "install", failure: classifyUpdateFailure(cause) });
    }
  };

  const applyUpdate = async () => {
    if (!update) return;
    setApplying(true);
    setStatus({ kind: "none" });
    try {
      // 已经下载过的包不重下：安装失败后可以直接重试安装。
      if (!downloaded && !(await downloadStep(update))) return;
      await installStep(update);
    } finally {
      setApplying(false);
    }
  };

  const applyPortableUpdate = async () => {
    if (!portableUpdate) return;
    setApplying(true);
    setStatus({ kind: "none" });
    try {
      const current = version ?? await getVersion();
      const remembered = await rememberPendingUpdate(current, portableUpdate.version).catch(() => false);
      if (!remembered) {
        setStatus({ kind: "notice", text: t("未能写入升级记录（服务可能正忙），请稍后重试安装。") });
        return;
      }
      setStatus({ kind: "notice", text: t("正在下载、校验签名并准备替换更新…") });
      await invoke("install_portable_update", { update: portableUpdate });
    } catch (cause) {
      await forgetPendingUpdate();
      const failure = classifyUpdateFailure(cause);
      setStatus({
        kind: "failure",
        phase: failure.kind === "network" ? "download" : "install",
        failure,
      });
    } finally {
      setApplying(false);
    }
  };

  /** 更新行的说明：下载中显示进度，下载完成后说明可以直接重试安装。 */
  const updateHint = () => {
    if (downloaded) return t("安装包已下载，可以直接重试安装");
    if (!applying) return t("安装程序会退出本应用，装好后重新启动它");
    return progress === null ? t("下载中…") : t("下载中 {percent}%", { percent: progress });
  };

  const displayVersion = version === "unknown" ? t("开发预览") : version;

  return <TitledCard
    title={t("软件更新")}
    action={<Button size="small" variant="primary" disabled={busy || portable === null} onClick={() => void checkForUpdate()}>{checking ? t("检查中…") : t("检查更新")}</Button>}
  >
    <div className={styles.runtimeRow}>
      <strong>{t("当前版本")}</strong>
      <small title={versionError ?? undefined}>{version ? displayVersion : (versionError ? t("读取失败") : t("读取中…"))}</small>
    </div>
    {portable && <div className={styles.statusRow}>
      <strong>{t("绿色免安装版")}</strong>
      <small>{t("已支持签名校验与一键替换更新，保留同目录 data 文件夹；也可以手动打开发布页下载 zip 覆盖。")}</small>
      <Button size="small" onClick={() => void api.openExternalUrl(RELEASES_URL)}>{t("打开发布页")}</Button>
    </div>}
    {infoError && <div className={styles.statusRow} data-tone="bad">
      <strong>{t("无法读取运行模式")}</strong>
      <small>{t("读取不到是安装版还是绿色版，暂时不能检查更新。")}</small>
      <Button size="small" onClick={() => setInfoAttempt(value => value + 1)}>{t("重试")}</Button>
    </div>}
    {update && <div className={styles.settingRow}>
      <div>
        <strong>{t("可更新到 {version}", { version: update.version })}</strong>
        <small>{updateHint()}</small>
      </div>
      <Button size="small" disabled={busy} onClick={() => void applyUpdate()}>
        {applying ? (downloaded ? t("安装中…") : t("下载中…")) : downloaded ? t("重试安装") : t("下载并安装")}
      </Button>
    </div>}
    {portableUpdate && <div className={styles.settingRow}>
      <div>
        <strong>{t("可更新到 {version}", { version: portableUpdate.version })}</strong>
        <small>{t("验证签名后会替换主程序与运行库并自动重启，data 文件夹保持不变")}</small>
      </div>
      <Button size="small" disabled={busy} onClick={() => void applyPortableUpdate()}>
        {applying ? t("更新中…") : t("下载并替换更新")}
      </Button>
    </div>}
    {status.kind === "failure" && <div className={styles.statusRow} data-tone="bad">
      <strong>{status.phase === "download" ? t("下载失败") : t("安装失败")}</strong>
      <small>{describeUpdateFailure(status.failure)}</small>
      {/* 分类给出中文解释，原文仍然照原样留着：转发给开发者时要的是这一行。 */}
      {status.failure.kind !== "unknown" && status.failure.raw && <small>{status.failure.raw}</small>}
    </div>}
    {status.kind === "notice" && <div className={styles.statusRow}>
      <small>{status.text}</small>
    </div>}
    {lastApply && <div className={styles.statusRow} data-tone={lastApply.applied ? undefined : "bad"}>
      <small>{lastApply.applied
        ? t("上次更新已生效：{from} → {to}", { from: lastApply.from, to: lastApply.to })
        : lastApply.actual === lastApply.from
          ? t("上次更新未生效：重启后仍是 {version}。{reason}", { version: lastApply.actual, reason: describeUpdateFailure(NOT_APPLIED) })
          : t("上次更新目标为 {to}，但重启后是 {version}。", { to: lastApply.to, version: lastApply.actual })}</small>
    </div>}
  </TitledCard>;
}
