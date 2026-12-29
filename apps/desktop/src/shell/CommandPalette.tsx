import { memo, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useNavigate } from "react-router-dom";
import { useI18n } from "../i18n/store";
import { useAppStoreSelector } from "../shared/store/appStore";
import { selectCalls, selectModels, selectPlugins, selectTheme } from "../shared/store/selectors";
import { useUiPreferences } from "../shared/store/uiPreferences";
import { visibleHarnessClients } from "../features/harness/harnessClients";
import { Icon } from "../shared/ui/Icon";
import { hasModalLayer, isTopModalLayer, pushModalLayer, removeModalLayer } from "../shared/ui/modalLayer";
import { desktopPlatform } from "../shared/native/platform";
import { arrowRightIcon, searchIcon } from "../shared/ui/icons";
import { commandPaletteCommands, type PaletteCommand as Command } from "./commandPaletteCommands";
import { groupPaletteMatches, paletteMatches } from "./commandPaletteMatches";
import styles from "./CommandPalette.module.scss";

/**
 * 命令面板（Ctrl/⌘ + K）。
 *
 * 存在的理由是「找东西」：模型和调用记录以前只能靠翻页面，而调用 ID 在界面上根本
 * 没有入口可以搜。这里把三件事放在同一个输入框里——跳页面、执行动作、按名字或 ID
 * 找到一次调用。
 *
 * 命令表本身在 `commandPaletteCommands.ts`：那些 `run` 是动作，失败必须有人接，
 * 放进独立模块才能用假服务端把「点了之后 store 里有没有错误」钉住。
 */
export const CommandPalette = memo(function CommandPalette() {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const navigate = useNavigate();
  const locale = useI18n().locale;
  // 三个字段分别订阅：命令表只在这三者变化时重建，别的一次写入（busy、error、某个页面的
  // 状态）都不该惊动这个常驻组件。
  const models = useAppStoreSelector(selectModels);
  const plugins = useAppStoreSelector(selectPlugins);
  const calls = useAppStoreSelector(selectCalls);
  const theme = useAppStoreSelector(selectTheme);
  const visibleHarnessClientIds = useUiPreferences().visibleHarnessClients;
  const visibleClients = useMemo(() => visibleHarnessClients(visibleHarnessClientIds), [visibleHarnessClientIds]);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const previousFocus = useRef<HTMLElement | null>(null);
  const layer = useRef(Symbol("command-palette"));
  const listId = useId();

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
        // 普通 Modal 在栈顶时不叠开命令面板，避免 inert 与焦点冲突。
        if (!open && hasModalLayer()) return;
        event.preventDefault();
        setOpen((current) => !current);
        return;
      }
    };
    window.addEventListener("keydown", onKeyDown);
    // The button in the navigation bar opens it too: a shortcut nobody can discover
    // is a shortcut only its author uses.
    const onOpenRequest = () => { if (!hasModalLayer()) setOpen(true); };
    window.addEventListener("byok:open-command-palette", onOpenRequest);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("byok:open-command-palette", onOpenRequest);
    };
  }, [open]);

  useEffect(() => {
    if (!open) return;
    setQuery("");
    setActive(0);
    previousFocus.current = document.activeElement as HTMLElement | null;
    const frame = window.requestAnimationFrame(() => inputRef.current?.focus());
    return () => {
      window.cancelAnimationFrame(frame);
      const previous = previousFocus.current;
      window.requestAnimationFrame(() => {
        if (previous && document.contains(previous)) previous.focus();
      });
    };
  }, [open]);

  // 命令面板也是模态层：Tab 不离开输入框，Escape 只关闭最上面这一层。
  useEffect(() => {
    if (!open) return;
    pushModalLayer(layer.current);
    document.getElementById("root")?.setAttribute("inert", "");
    const onKeyDown = (event: KeyboardEvent) => {
      if (!isTopModalLayer(layer.current)) return;
      if (event.key === "Tab") {
        event.preventDefault();
        inputRef.current?.focus();
      } else if (event.key === "Escape") {
        event.preventDefault();
        setOpen(false);
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      removeModalLayer(layer.current);
      if (!hasModalLayer()) document.getElementById("root")?.removeAttribute("inert");
    };
  }, [open]);

  const commands = useMemo<Command[]>(() => commandPaletteCommands({
    calls,
    models,
    plugins,
    locale,
    theme,
    visibleClients,
    navigate: (path) => void navigate(path),
    close: () => setOpen(false),
  }), [calls, locale, models, navigate, plugins, theme, visibleClients]);

  const matches = useMemo(() => paletteMatches(commands, query), [commands, query]);
  const { groups, ordered } = useMemo(() => groupPaletteMatches(matches), [matches]);

  useEffect(() => {
    if (active < ordered.length) return;
    setActive(0);
  }, [active, ordered.length]);

  useEffect(() => {
    // Scroll the whole group into view, not just the row: scrolling to the row left
    // the group's own label clipped above the top edge.
    const row = listRef.current?.querySelector<HTMLElement>(`[data-index="${active}"]`);
    (row?.closest("[data-command-group]") ?? row)?.scrollIntoView({ block: "nearest" });
  }, [active]);

  if (!open) return null;

  return createPortal(
    <div className={styles.mask} onPointerDown={(event) => { if (event.target === event.currentTarget) setOpen(false); }}>
      <div className={styles.panel} role="dialog" aria-modal="true" aria-label={t("命令面板")}>
        <div className={styles.search}>
          <Icon icon={searchIcon} size="1.15em" />
          <input
            ref={inputRef}
            value={query}
            placeholder={t("搜索页面、动作、模型或调用 ID…")}
            aria-label={t("命令面板搜索")}
            role="combobox"
            aria-expanded={ordered.length > 0}
            aria-controls={listId}
            aria-autocomplete="list"
            aria-activedescendant={ordered[active] ? `${listId}-option-${active}` : undefined}
            onChange={(event) => { setQuery(event.target.value); setActive(0); }}
            onKeyDown={(event) => {
              if (event.key === "ArrowDown") { event.preventDefault(); if (ordered.length > 0) setActive((index) => (index + 1) % ordered.length); }
              if (event.key === "ArrowUp") { event.preventDefault(); if (ordered.length > 0) setActive((index) => (index - 1 + ordered.length) % ordered.length); }
              if (event.key === "Enter" && ordered[active]) { event.preventDefault(); ordered[active].run(); }
            }}
          />
          <kbd className={styles.kbd}>Esc</kbd>
        </div>
        <div className={styles.list} ref={listRef} role="listbox" id={listId} aria-label={t("命令")}>
          {ordered.length === 0 && <div className={styles.empty}>{t("没有匹配的命令")}</div>}
          {groups.map((section) => <div key={section.group} className={styles.group} role="group" aria-label={section.group} data-command-group>
            <span className={styles.groupLabel}>{section.group}</span>
            {section.items.map(({ command, index }) => <button
              key={command.id}
              type="button"
              role="option"
              id={`${listId}-option-${index}`}
              aria-selected={index === active}
              /* 焦点始终留在输入框上，选项由 aria-activedescendant 指出来：
                 combobox 的 ↑/↓/回车都由输入框处理，Tab 不该停在选项上。 */
              tabIndex={-1}
              data-index={index}
              className={styles.item}
              data-active={index === active || undefined}
              onMouseEnter={() => setActive(index)}
              onClick={() => command.run()}
            >
              {typeof command.icon === "string"
                ? <Icon src={command.icon} size="1.05em" />
                : <Icon icon={command.icon} size="1.05em" />}
              <span className={styles.itemLabel}>{command.label}</span>
              {command.hint && <span className={styles.itemHint}>{command.hint}</span>}
              <Icon icon={arrowRightIcon} size="1em" className={styles.itemArrow} />
            </button>)}
          </div>)}
        </div>
        <div className={styles.footer}>
          <span><kbd className={styles.kbd}>↑</kbd><kbd className={styles.kbd}>↓</kbd>{t("选择")}</span>
          <span><kbd className={styles.kbd}>Enter</kbd>{t("执行")}</span>
          <span>{desktopPlatform() === "macos" ? <><kbd className={styles.kbd}>⌘</kbd><kbd className={styles.kbd}>K</kbd></> : <><kbd className={styles.kbd}>Ctrl</kbd><kbd className={styles.kbd}>K</kbd></>}{t("开关")}</span>
        </div>
      </div>
    </div>,
    document.body,
  );
});
