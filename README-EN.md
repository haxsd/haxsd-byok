<div align="center">

# haxsd byok

**Make Grok Build (formerly Cursor), Devin, Codex and Claude Desktop use your own model API. Install it on Windows, keep your usual tools, and see every call and its estimated cost at a glance.**

[![Release](https://img.shields.io/github/v/release/haxsd/haxsd-byok)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-blue)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](./LICENSE)

[Download for Windows](https://github.com/haxsd/haxsd-byok/releases/latest) · [User guide](./docs/user-guide.md) · [Troubleshooting](./docs/troubleshooting.md) · English · [简体中文](./README.md) · [Русский](./README-RU.md)

The linked guides are currently Chinese-only.

</div>

![haxsd byok main window](./images/en-home-1.png)
## Why use it

- **Keep your workflow**: stay in Grok Build, Devin, Codex and Claude Desktop; only model inference is replaced with the providers you configure (bring your own).
- **Own your models**: the model library supports OpenAI Chat / Responses and Anthropic protocols with automatic or manual model-family tagging, multi-select after discovery, and a built-in connection test; in Grok Build, official models and your own models can coexist.
- **See the cost & health**: every call's status, latency, token usage, reference-price estimate, plus developer-mode Four-Client Harness Health Diagnostics (follow-up KV cache hit rate, reasoning replay consistency, truncation and drop alerts, with one-click localized Markdown export).
- **Desktop app**: Chinese, English and Russian, multiple themes, tray, in-app tutorial and signed updates.
- **Speed, images and an external API**: in Grok Build, your models can use Fast / Ultrafast speed tiers; if a chat model cannot read images, Image recognition can describe them with a vision model first; External API exposes a local OpenAI / Anthropic-compatible endpoint (localhost only, off by default, requires a key) so scripts and other clients can reuse the same model library.

## Supported clients

| Client | How it is taken over | Notes |
|---|---|---|
| Grok Build | Official / local / mixed model sources + local proxy and local CA | Use local to route everything to your models, mixed to keep official models available too; local mode refuses models not in your library instead of silently going official. In local/mixed mode, long-session context compression (automatic and manual summaries) is done by this app's gateway; official mode is still compressed by Grok Build |
| Devin | Optional local gateway + custom models in the native picker | Custom models appear in Devin’s native picker alongside its official catalog; structure-detected endpoint-settings patch with backup/restore and custom installation directories |
| Codex (ChatGPT client) | Local / mixed mode + local gateway + "Apply to Codex" | Keeps tools, terminal, approvals, sandbox and task loop; only inference is replaced; mixed mode needs a ChatGPT sign-in and lists official and your own models together; over Responses / Chat Completions / Anthropic; rewrites only managed fields in `config.toml` and restores them on undo |
| Claude Desktop | Local Anthropic gateway + a profile under `%LOCALAPPDATA%\Claude-3p\configLibrary` | Read-only with manual guidance when managed by an organisation policy |
| Antigravity (built-in plugin) | Built-in Orchestrator++ plugin + local gateway + Orchestrator / Executor role bindings | Keep the official Orchestrator for planning and replace the executor with your own model to save official quota; or use your model for the whole conversation. Models, thinking levels and context come from your library. The plugin page has only **Apply / Revert**. See [Antigravity setup](./docs/antigravity-go-live.md) |

All gateways are off by default and listen on `127.0.0.1` only. Managed settings, port changes and other details are in the [user guide](./docs/user-guide.md) and [Codex setup](./docs/codex-go-live.md).

### Capability boundaries

| Client | Available through local takeover | Still requires the official account or cloud |
| --- | --- | --- |
| Grok Build | Agent / Chat / Plan, local subagents and tools, Rules / Skills / MCP, Checkpoint | Cloud Agents, Projects, Bugbot, Automations, Tab completion, CLI / IDE integrations, Remote Control, xAI SSO, Grok Bot / Connectors / Plugins, xAI prepaid balance and billing |
| Codex | Local Agent / TUI / exec, Plan, tools, approvals, sandbox, multiple sessions, MCP / Skills / Plugins / Hooks, image input | ChatGPT Work, Codex Cloud, Remote Control, hosted web search / image generation / voice |
| Devin | Cascade, Devin Local, local tools, Rules / Memories / MCP, Checkpoint | Account plans and quota, Tab / Command / embedding, Devin Cloud, remote indexing, Slack / Linear / Jira / Teams / GitHub integrations |
| Claude | Claude Desktop sessions, local tools, MCP / Skills / Hooks, Checkpoint, model-library routing | Cloud session, Teleport, Ultrareview, cloud schedules, Remote Control, provider-side WebSearch / WebFetch, cloud-account features |
| Antigravity | Hub model picker and Orchestrator / Executor role bindings, host-model generation and tool calls | Google account, plan and quota; the official Orchestrator's own planning still uses official models; official cloud features such as Cloud Agents; Hub must be launched by this app with the integration environment (no client config files are rewritten) |

Takeover changes only model requests that can be controlled locally. Sign-in, plans, quota and vendor cloud features still belong to each client and are not bypassed.

## Getting started

**Requirements:** Windows x64, and a model service you can use (an OpenAI Chat Completions / Responses or Anthropic-compatible endpoint).

1. Download the installer whose name contains `x64-setup.exe` from [Releases](https://github.com/haxsd/haxsd-byok/releases/latest) and install it. If you prefer not to install, download `*-portable.zip`, extract it to a writable folder and run it directly; data is kept in `data\` next to the program, and deleting the folder uninstalls it.
2. On the **Models** page, add the base URL, API key and model ID, pick the protocol, and use **Test** to confirm it works.
3. **For Grok Build**: on the **Grok Build** page, install the local certificate when prompted, then pick the model source. **Entering or leaving official mode stops a running Grok Build: save your work and reopen it manually**; switching between local and mixed does not require a restart.
4. **For Devin**: add models from your library (they appear under their own names in Devin’s native picker), then select a default, enable the gateway and save; set a custom installation directory under Advanced if needed. Restart the app, then follow [Devin setup](./docs/devin-go-live.md), click **Apply to Devin**, and verify a request.
5. **For Codex**: pick models on the **Codex** page, enable the gateway and save, click **Apply to Codex**, then reopen the client or start a new session; see [Codex setup](./docs/codex-go-live.md).
6. **For Claude**: on the **Claude** page pick the default model, enable the gateway and save, then apply the Claude Desktop takeover; **quit Claude Desktop completely (including the tray) before applying, then start it again**.
7. **For Antigravity**: initialise the plugin runtime on the **Plugins** page, open the built-in **Orchestrator++**, select models and assign the Orchestrator / Executor roles; **quit Antigravity completely**, then click **Apply** and let this app launch it. See [Antigravity setup](./docs/antigravity-go-live.md).

Full steps for URLs, upgrades, backup and restore are in the [user guide](./docs/user-guide.md).

![Model library and connection test](./images/en-model-1.png)

## Data, privacy and security

- API keys, settings and call records are stored in the local database at `%USERPROFILE%\.haxsd-byok-devin-v3` (the portable build uses `data\` next to the program instead); custom-model requests go to your configured providers, while official-model and account requests still go to the corresponding official services. Grok Build official mode writes no Grok Build takeover configuration and records no official Grok Build model calls.
- The local CA private key stays on this machine and is used for the Grok Build local proxy. Treat backups as sensitive; never share API keys, the CA private key or the full database, or upload them to an issue.

## Compliance

- Claude subscription accounts ([notes](./docs/claude-account.md)) use subscription OAuth as a model source. That may violate Anthropic's terms and lead to rate limits or a ban, so prefer an Anthropic API key. The app does not impersonate any client and cannot guarantee the platform will not penalise you.
- This project is not affiliated with Grok Build, Devin, OpenAI or Anthropic. Takeover modifies the client's local configuration, so please confirm and follow the terms of the target client and model provider.

## FAQ

- **Windows says "unknown publisher" or SmartScreen blocks the installer?** Updates are signed with this product's own Tauri update signature, which is not a Windows code signature. Choose **More info → Run anyway**; use the Releases page as the only distribution source.
- **How do I roll back?** Switch back to official mode and Grok Build stops going through the local gateway; for Codex, undo "Apply to Codex" to restore the previous configuration; for Claude, undo the Claude Desktop takeover to remove the profile written by this app. Details are in the [user guide](./docs/user-guide.md).
- **How does this relate to cursor-byok?** This project is based on upstream [leookun/cursor-byok](https://github.com/leookun/cursor-byok); the author's personal repository `haxsd/cursor-byok` has been deleted.

## Build, support and license

See [development](./docs/development.md) for the toolchain, build and verification steps (common commands are in the root `Makefile`); third-party components and licenses are in [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md). Check [troubleshooting](./docs/troubleshooting.md) first, then open an [issue](https://github.com/haxsd/haxsd-byok/issues) with the version and steps (no keys, CA private key or database).

Based on [leookun/cursor-byok](https://github.com/leookun/cursor-byok), under the [MIT license](./LICENSE).
