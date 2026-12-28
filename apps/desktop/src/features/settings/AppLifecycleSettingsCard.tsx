import { useEffect, useState } from "react";
import {
  hasDockVisibilitySetting,
  hasNativeAppLifecycle,
  readAutostart,
  readDesktopSettings,
  writeAutostart,
  writeDockIconVisibility,
  writeSilentStart,
} from "../../shared/native/appLifecycle";
import { api } from "../../shared/api";
import { clientErrorText } from "../harness/harnessErrorText";
import { Button } from "../../shared/ui/Button";
import { Switch } from "../../shared/ui/Switch";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import styles from "./AppLifecycleSettingsCard.module.scss";

export function AppLifecycleSettingsCard() {
  const message = useMessage();
  const native = hasNativeAppLifecycle();
  const dockVisibilitySetting = hasDockVisibilitySetting();
  const [autostart, setAutostart] = useState(false);
  // null = 还没读到运行模式：既不能当成安装版放开开关，也不能当成绿色版锁死。
  const [portable, setPortable] = useState<boolean | null>(null);
  const [loadingAutostart, setLoadingAutostart] = useState(native);
  const [silentStart, setSilentStart] = useState(false);
  const [dockIconVisible, setDockIconVisible] = useState(true);
  const [loadingDesktopSettings, setLoadingDesktopSettings] = useState(native);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let disposed = false;
    setLoadError(null);
    void api.appInfo()
      .then(info => { if (!disposed) setPortable(info.portable); })
      .catch((cause) => {
        if (disposed) return;
        // 读不到运行模式时不能把开关永久锁死又不给原因；复用下面的错误行重试。
        setLoadError(clientErrorText(cause));
        message.error(cause);
      });
    if (native) {
      setLoadingAutostart(true);
      setLoadingDesktopSettings(true);
      void readAutostart()
        .then((enabled) => { if (!disposed) setAutostart(enabled); })
        .catch((cause) => {
          if (disposed) return;
          setLoadError(clientErrorText(cause));
          message.error(cause);
        })
        .finally(() => { if (!disposed) setLoadingAutostart(false); });
      void readDesktopSettings()
        .then((settings) => {
          if (disposed) return;
          setSilentStart(settings.silent_start);
          setDockIconVisible(settings.show_dock_icon);
        })
        .catch((cause) => {
          if (disposed) return;
          setLoadError(clientErrorText(cause));
          message.error(cause);
        })
        .finally(() => {
          if (disposed) return;
          setLoadingDesktopSettings(false);
        });
    }
    return () => { disposed = true; };
  }, [attempt, message, native]);

  const toggleAutostart = async (enabled: boolean) => {
    try {
      setLoadingAutostart(true);
      await writeAutostart(enabled);
      const actual = await readAutostart();
      setAutostart(actual);
      if (actual !== enabled) {
        message.error(t("开机启动未生效，可能被系统策略或安全软件拦截"));
      } else {
        message(actual ? t("已开启开机启动") : t("已关闭开机启动"));
      }
    } catch (cause) {
      message.error(cause);
    } finally {
      setLoadingAutostart(false);
    }
  };

  const toggleSilentStart = async (enabled: boolean) => {
    try {
      setLoadingDesktopSettings(true);
      await writeSilentStart(enabled);
      setSilentStart(enabled);
      message(enabled ? t("已开启静默启动") : t("已关闭静默启动"));
    } catch (cause) {
      message.error(cause);
    } finally {
      setLoadingDesktopSettings(false);
    }
  };

  const toggleDockIcon = async (visible: boolean) => {
    try {
      setLoadingDesktopSettings(true);
      await writeDockIconVisibility(visible);
      setDockIconVisible(visible);
      message(visible ? t("已显示 Dock 栏图标") : t("已隐藏 Dock 栏图标"));
    } catch (cause) {
      message.error(cause);
    } finally {
      setLoadingDesktopSettings(false);
    }
  };

  return <TitledCard title={t("启动与窗口")}>
    <div className={styles.row}>
      <div>
        <strong>{t("开机启动")}</strong>
        <small>{portable === true ? t("绿色版不写入系统启动项，不支持开机启动。") : !native ? t("仅在桌面端应用中可配置开机启动。") : t("登录系统后自动启动 haxsd byok。")}</small>
      </div>
      <Switch
        checked={portable === true ? false : autostart}
        disabled={portable !== false || !native || loadingAutostart || Boolean(loadError)}
        label={t("开机启动")}
        onChange={(enabled) => { if (portable === false) void toggleAutostart(enabled); }}
      />
    </div>
    {portable === false && autostart && <div className={styles.row}>
      <div>
        <strong>{t("静默启动")}</strong>
        <small>{t("开机启动时不显示主窗口，仅保留系统托盘图标。")}</small>
      </div>
      <Switch
        checked={silentStart}
        disabled={!native || loadingDesktopSettings || Boolean(loadError)}
        label={t("静默启动")}
        onChange={(enabled) => void toggleSilentStart(enabled)}
      />
    </div>}
    {dockVisibilitySetting && <div className={styles.row}>
      <div>
        <strong>{t("在 Dock 栏显示")}</strong>
        <small>{t("关闭后隐藏 Dock 栏图标，仍可通过菜单栏图标打开应用。")}</small>
      </div>
      <Switch
        checked={dockIconVisible}
        disabled={loadingDesktopSettings || Boolean(loadError)}
        label={t("在 Dock 栏显示")}
        onChange={(visible) => void toggleDockIcon(visible)}
      />
    </div>}
    {loadError && <div className={styles.errorRow} role="alert">
      <span>{loadError}</span>
      <Button size="small" onClick={() => setAttempt(value => value + 1)}>{t("重试")}</Button>
    </div>}
  </TitledCard>;
}
