import { installDemoApi } from "./api";

installDemoApi();

const params = new URLSearchParams(window.location.search);
const rawLocale = params.get("locale");
const locale = rawLocale === "zh-CN" || rawLocale === "en-US" || rawLocale === "ru-RU" ? rawLocale : "zh-CN";
const rawTheme = params.get("theme");
const theme = rawTheme === "midnight" || rawTheme === "default-dark" || rawTheme === "default-light" ? rawTheme : "default-dark";

document.documentElement.dataset.platform = "macos";
document.documentElement.dataset.theme = theme;
localStorage.setItem("haxsd-byok.locale", locale);
localStorage.setItem("haxsd-byok.theme", theme);

void import("../index");
