<div align="center">

# haxsd byok

**Bring your own model API to Grok Build (formerly Cursor), Devin, Codex, and Claude Desktop on Windows.**

[![Release](https://img.shields.io/github/v/release/haxsd/haxsd-byok)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-blue)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](./LICENSE)

[Download installer](https://github.com/haxsd/haxsd-byok/releases/latest) · [User guide](./docs/user-guide.md) · [Troubleshooting](./docs/troubleshooting.md) · [简体中文](./README.md) · English · [Русский](./README-RU.md)

The linked guides are currently Chinese-only.

</div>

![haxsd byok main window](./images/en-home-1.png)

## Key features

- **Keep your workflow**: stay inside each client's UI and tooling; only model inference routes to your configured API providers.
- **Multi-protocol model library**: OpenAI Chat / Responses and Anthropic protocols with family tagging, discovery multi-select, and connection testing; official and custom models can coexist in Grok Build / Codex.
- **Cost & diagnostics**: tracks status, latency, token usage, and estimated cost per call; developer mode adds four-client Harness health diagnostics (KV cache hits, reasoning replay consistency, truncation/drop alerts) with redacted report export.
- **Extras**: Fast / Ultrafast speed tiers for Grok Build; Image recognition via a vision model when chat models cannot read images; optional localhost-only External API (OpenAI / Anthropic compatible, off by default, key required).
- **Desktop app**: Chinese / English / Russian UI, themes, tray, in-app tutorial, and signed updates.

## Supported clients and boundaries

All gateways are off by default and listen on `127.0.0.1` only. Sign-in, plans, and vendor quotas are never bypassed.

| Client | Takeover mode | Available locally | Still requires official account or cloud |
| --- | --- | --- | --- |
| Grok Build | Official / local / mixed + local proxy & CA (gateway handles context compaction in local/mixed mode) | Agent / Chat / Plan, local subagents & tools, Rules / Skills / MCP, Checkpoint | Cloud Agents, Projects, Bugbot, Automations, Tab, CLI/IDE integrations, Remote Control, xAI billing & SSO |
| Devin | Optional local gateway; custom models appear in native picker (official catalog kept, backup/restore) | Cascade, Devin Local, local tools, Rules / Memories / MCP, Checkpoint | Plans & quota, Tab / Command / embedding, Devin Cloud, remote indexing, external integrations |
| Codex | Local / mixed + local gateway (rewrites only managed fields in `config.toml`, undoable) | Agent / TUI / exec, Plan, sandbox & approvals, multi-session, MCP / Skills / Hooks, image input | ChatGPT Work, Codex Cloud, Remote Control, hosted search / image / voice |
| Claude Desktop | Local Anthropic gateway + `configLibrary` profile (read-only guidance under org policy) | Desktop sessions, local tools, MCP / Skills / Hooks, Checkpoint, library routing | Cloud session, Teleport, Ultrareview, cloud schedules, Remote Control, vendor WebSearch / WebFetch |
| Antigravity (Orchestrator++) | Local gateway replacing only the Executor Model slot (auto-cleaned on disable/exit) | Executor Model replacement only | Main model list, planner model, and official cloud features stay untouched |

Managed settings, port changes, and setup details are in the [user guide](./docs/user-guide.md), [Devin setup](./docs/devin-go-live.md), and [Codex setup](./docs/codex-go-live.md).

## Getting started

**Requirements:** Windows x64 and an OpenAI Chat / Responses or Anthropic-compatible API endpoint.

1. **Install**: download `x64-setup.exe` from [Releases](https://github.com/haxsd/haxsd-byok/releases/latest), or extract `*-portable.zip` to a writable folder (stores data in `data\`; deleting the folder uninstalls it).
2. **Add a model**: on **Models**, enter base URL, API key, and model ID, pick the protocol, and click **Test**.
3. **Enable takeover**: choose models and turn on the gateway on the client page, then apply:
   - **Grok Build**: install the local certificate first; entering or leaving official mode stops Grok Build (save work and reopen manually; local ↔ mixed needs no restart).
   - **Devin**: save, restart this app, then follow [Devin setup](./docs/devin-go-live.md).
   - **Codex**: click **Apply to Codex**, then reopen Codex or start a new session ([Codex setup](./docs/codex-go-live.md)).
   - **Claude Desktop**: quit Claude Desktop completely (including tray) before applying, then restart it.
4. **Roll back**: switch Grok Build back to official mode, or undo takeover on Codex / Claude. See the [user guide](./docs/user-guide.md).

## Security and compliance

- **Local storage**: keys, settings, and call logs live in `%USERPROFILE%\.haxsd-byok-devin-v3` (portable: `data\` next to the app); the local CA private key never leaves this machine. API keys for search providers (DeepSeek Search, Tavily, Brave Search API, Exa, Serper, Bocha, Zhipu BigModel, Firecrawl, Parallel, TinyFish, AnySearch, OpenCode) are stored the same way and sent only to the matching search service; turning off all local search engines keeps those keys and does not affect MCP search tools or a model provider's built-in web search. Never upload keys, private keys, or the database to issues.
- **Traffic routing**: custom-model requests go to your configured providers; official/account requests go to the vendors. Grok Build official mode writes no takeover config and logs no official calls.
- **Claude subscription warning**: subscription OAuth ([notes](./docs/claude-account.md)) may violate Anthropic's terms and trigger limits or bans; prefer an Anthropic API key.
- **Disclaimer**: not affiliated with Grok Build, Devin, OpenAI, or Anthropic. Follow each client's and provider's terms.

## FAQ

- **SmartScreen says "unknown publisher"?** Releases use the app's Tauri update signature, not a Windows code signature. Verify the source on Releases, then choose **More info → Run anyway**.
- **Relation to `cursor-byok`?** Built on upstream [leookun/cursor-byok](https://github.com/leookun/cursor-byok); the author's `haxsd/cursor-byok` repo has been deleted.

## Development, support and license

See [development](./docs/development.md) (`Makefile` holds common commands) and [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md). Check [troubleshooting](./docs/troubleshooting.md) first, then open an [issue](https://github.com/haxsd/haxsd-byok/issues) with version and repro steps (no secrets or database).

Released under the [MIT license](./LICENSE).
