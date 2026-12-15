//! Codex 用户级配置的字段所有权；拒绝覆盖外部路由与受管字段冲突。
use super::requirements::{
    ManagedRequirementConflict, ManagedRequirements, PublishedRoute, RequirementsSource,
};
use super::CodexMode;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml_edit::{value, DocumentMut, InlineTable, Item};
const RECEIPT: &str = ".haxsd-byok-routing.json";
/// 待提交收据：最终收据落盘前先写这份。配置已写但最终收据失败/进程中断时，
/// 仍能凭它恢复接管前的原值。
const PENDING: &str = ".haxsd-byok-routing.pending.json";
/// 当前只核对本机系统 requirements 层；cloud/legacy/admin 层没有本地可读载体。
pub(crate) const MANAGED_SCOPE: &str = "local_system_only";
const PROVIDER: &str = "haxsd-byok";
/// 路由字段：只有本应用会写它们，一旦被外部改动，路由就不再是我们发布的那条。
///
/// `web_search` **不在**这里：Codex 客户端自己的设置界面会写它（联网搜索开关）。把它算作
/// 路由字段的代价是——用户在客户端里点一下搜索，我们这边就报"配置冲突"、两个按钮都动不了。
/// 它仍然是我们接管时会写的字段（见 `OWNED_KEYS`），但只作为"与接管快照不一致"的提示，
/// 不阻断路由判定。旧的全局窗口/压缩阈值（`LEGACY_GLOBAL_LIMITS`）同理：接管期间会被
/// 删除，客户端或用户重新加回来也只是字段提示。
const ROUTING_KEYS: &[&str] = &["model_provider", "model_catalog_json"];
/// 旧版本写在配置里的全局窗口与压缩阈值。
///
/// 它们按“接管那一刻的默认模型”写一次，客户端在界面里换模型时不会跟着变：默认模型
/// 是 286k 的 GPT 时，切到 800k 的 DeepSeek 仍按 286k（的 95%）显示和压缩。窗口与
/// 压缩阈值现在只由能力目录逐模型声明；这两个键只保留为受管字段，撤销时把用户接管
/// 前的原值还回去，接管期间一律删除（见 `drop_global_limits`）。
const LEGACY_GLOBAL_LIMITS: [&str; 2] = ["model_context_window", "model_auto_compact_token_limit"];
/// 客户端自己会写的字段：Codex 允许用户在它自己的界面里切模型，切换时它会写
/// `model = "<slug>"`。切换后的 slug 仍在本次发布目录里就不算外部冲突——否则用户
/// 一切换模型，所有请求都会 409。
const MODEL_KEY: &str = "model";
/// 应用与恢复都作用于这一组：路由字段、我们要负责换回原样的 model，以及旧版本留下
/// 的全局窗口字段（接管期间删除，撤销时按收据还原用户原值）。
const OWNED_KEYS: &[&str] = &[
    MODEL_KEY,
    "model_provider",
    "model_catalog_json",
    "model_context_window",
    "model_auto_compact_token_limit",
    "web_search",
];
/// 首次接管前整份 `config.toml` 的备份；撤销/重复接管都不会覆盖它。
const BACKUP: &str = ".haxsd-byok-config-backup.toml";

pub struct ConfigRoute {
    pub model: String,
    pub base_url: String,
    pub token: String,
    pub catalog_path: PathBuf,
    pub mode: CodexMode,
}
#[derive(Clone, Debug, Serialize)]
pub struct ConfigStatus {
    pub home: String,
    pub config_path: String,
    pub applied: bool,
    /// 有接管凭证：可以撤销。即使受管字段被外部改过，撤销也应该能把它们还回去——
    /// 否则用户会卡在"应用不了、也撤销不了"的状态里。
    pub restorable: bool,
    pub conflict: bool,
    /// 与接管快照不一致的受管字段（含 `model`）。界面据此说清"哪一项被改成了什么"，
    /// 而不是只丢一句"配置冲突"。
    pub conflicts: Vec<ConfigFieldConflict>,
    /// 管理员 requirements 中真正改变请求出口的要求。非空时本地文件即使与快照一致，
    /// 实际路由也由管理员要求决定，不能再报告已接管。
    pub managed_conflicts: Vec<ManagedRequirementConflict>,
    /// 撤销时因为用户后来改过而保留下来的受管字段；普通状态读取为空。
    pub restore_preserved: Vec<String>,
    /// 冲突的机器可读分类：`none`/`managed`/`local_drift`/`foreign_provider`/
    /// `policy_unavailable`/`incomplete_update`。
    pub conflict_kind: &'static str,
    /// 当前 provider/base_url/token 仍等于接管时发布的那一条。
    pub route_owned: bool,
    /// requirements 读取/解析失败的原因；此时 applied 不能断言，但 restore 仍可用。
    pub managed_error: Option<String>,
    /// 当前核对过的 requirements 范围。cloud/legacy/admin 层没有本地可读载体。
    pub managed_scope: &'static str,
    /// Codex 配置目录里存在有效的 ChatGPT 登录凭据：ChatGPT 已登录。
    ///
    /// 接管只改模型路由，不碰登录凭据；但 Codex 的中文界面、云端会话、官方插件等由账号态
    /// 决定，未登录时接管后也不可用。界面用这个字段提示"先登录，再接管"。
    pub chatgpt_signed_in: bool,
    pub message: String,
}

/// 一个受管字段的当前值与接管时写下的值（字段缺失时用空串）。
#[derive(Clone, Debug, Serialize)]
pub struct ConfigFieldConflict {
    pub key: String,
    pub applied: String,
    pub current: String,
}

/// 字段值渲染成字符串：比较与界面展示都只关心值本身，去掉 TOML 的排版空白
/// （`Item::to_string` 会把 `=` 之后的空格也算进值的前缀）。
fn render_value(item: &Item) -> String {
    item.to_string().trim().to_owned()
}

/// 冲突卡片会把 `applied` / `current` 直接显示出来（并经 RPC 回传前端），所以凭据在渲染
/// 前就要脱敏：provider 表里装着本机网关的 bearer 令牌，整表 `to_string()` 会把它原样
/// 送到界面上。
const REDACTED: &str = "[redacted]";
/// provider 表作为一个受管字段参与冲突比较。
const PROVIDER_KEY: &str = "model_providers.haxsd-byok";

/// 按名字判定凭据字段：本应用现在只写一个令牌，但按名字判定才不会因为将来加字段而漏掉。
fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("token") || key.contains("secret") || key.contains("key")
}

/// provider 表按字段渲染，凭据字段与 `http_headers` 嵌套值只回 `[redacted]`。
fn render_provider(item: &Item) -> String {
    let Some(table) = item.as_table_like() else {
        return REDACTED.into();
    };
    table
        .iter()
        .map(|(key, value)| {
            if is_secret_key(key) {
                format!("{key} = {REDACTED}")
            } else if key.eq_ignore_ascii_case("http_headers") {
                if let Some(headers) = value.as_table_like() {
                    let masked = headers
                        .iter()
                        .map(|(header_name, _)| format!("{header_name} = {REDACTED}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{key} = {{ {masked} }}")
                } else {
                    format!("{key} = {REDACTED}")
                }
            } else {
                format!("{key} = {}", render_value(value))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 受管字段在文档里的位置（provider 表嵌在 `model_providers` 下）。
fn owned_item<'a>(document: &'a DocumentMut, key: &str) -> Option<&'a Item> {
    match key {
        PROVIDER_KEY => document
            .get("model_providers")
            .and_then(|providers| providers.get(PROVIDER)),
        other => document.get(other),
    }
}

fn render_owned(key: &str, item: Option<&Item>) -> String {
    match item {
        None => String::new(),
        Some(item) if key == PROVIDER_KEY => render_provider(item),
        Some(item) => render_value(item),
    }
}

/// 受管字段里与快照不一致的那些。
///
/// 比较用原值：只看脱敏后的文本会把「只换了令牌」当成没改。
fn field_conflicts(doc: &DocumentMut, applied: &DocumentMut) -> Vec<ConfigFieldConflict> {
    let mut keys = OWNED_KEYS.to_vec();
    keys.push(PROVIDER_KEY);
    keys.iter()
        .filter_map(|key| {
            let applied_item = owned_item(applied, key);
            let current_item = owned_item(doc, key);
            let changed = applied_item.map(Item::to_string) != current_item.map(Item::to_string);
            changed.then(|| {
                let mut applied_value = render_owned(key, applied_item);
                let mut current_value = render_owned(key, current_item);
                if applied_value == current_value {
                    // 只有被脱敏的字段不同（例如只换了令牌）：文本一样，但卡片仍要说清有差异。
                    const NOTE: &str = "（已脱敏的字段与快照不同）";
                    applied_value.push_str(NOTE);
                    current_value.push_str(NOTE);
                }
                ConfigFieldConflict {
                    key: (*key).to_owned(),
                    applied: applied_value,
                    current: current_value,
                }
            })
        })
        .collect()
}
#[derive(Serialize, Deserialize)]
struct Receipt {
    version: u32,
    /// 显式 null 是首次接管；字段缺失在 `receipt_file` 加载时拒绝。
    original: Option<String>,
    applied: String,
}

/// 收据原值基线：`None` 表示首次接管的显式 null；缺失字段在加载时已被拒绝。
fn original_text(receipt: &Receipt) -> Option<&str> {
    receipt.original.as_deref()
}

fn validate_receipt(receipt: &Receipt) -> Result<()> {
    parse(&receipt.applied)?;
    if let Some(original) = original_text(receipt) {
        parse(original)?;
    }
    Ok(())
}

pub fn default_home() -> Result<PathBuf> {
    let home = if let Some(home) = std::env::var_os("CODEX_HOME") {
        PathBuf::from(home)
    } else {
        dirs::home_dir()
            .ok_or_else(|| Error::Config("cannot resolve Codex home".into()))?
            .join(".codex")
    };
    absolute(&home)?;
    Ok(home)
}
fn absolute(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::Config("Codex paths must be absolute".into()));
    }
    Ok(())
}
fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn parse(text: &str) -> Result<DocumentMut> {
    text.parse::<DocumentMut>().map_err(|error| {
        // TomlError 的 Display 会附带出错源行；只保留稳定的解析原因，避免配置/收据原文
        // 进入 last_error、managed_error 或 restore/apply 错误。
        Error::Config(format!("invalid Codex TOML: {}", error.message()))
    })
}
fn receipt_file(path: &Path) -> Result<Option<Receipt>> {
    read(path)?
        .map(|text| {
            let value: serde_json::Value = serde_json::from_str(&text)?;
            let object = value
                .as_object()
                .ok_or_else(|| Error::Config("invalid Codex restore receipt".into()))?;
            // `Option<String>` 会把缺字段和显式 null 都读成 None；先在原始 JSON 上
            // 拒绝缺字段，显式 null 才保留为合法的首次接管。
            if !object.contains_key("original") {
                return Err(Error::Config(
                    "Codex restore receipt is missing its original baseline".into(),
                ));
            }
            let receipt: Receipt = serde_json::from_value(value)?;
            if receipt.version != 1 {
                return Err(Error::Config("unsupported Codex restore receipt".into()));
            }
            validate_receipt(&receipt)?;
            Ok(receipt)
        })
        .transpose()
}
fn receipt(home: &Path) -> Result<Option<Receipt>> {
    receipt_file(&home.join(RECEIPT))
}
fn pending_receipt(home: &Path) -> Result<Option<Receipt>> {
    receipt_file(&home.join(PENDING))
}
/// 懒取恢复基线：最终收据存在时绝不读取/解析 pending。`Option::or` 会急切求值，
/// 所以不能用 `receipt(home)?.or(pending_receipt(home)?)`。
fn effective_receipt(home: &Path) -> Result<Option<Receipt>> {
    match receipt(home)? {
        Some(receipt) => Ok(Some(receipt)),
        None => pending_receipt(home),
    }
}
fn remove_receipt_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
/// 当前请求出口是否仍等于收据里发布的那一条：选中 provider、base_url、令牌。
fn route_owned(doc: &DocumentMut, applied: &DocumentMut) -> bool {
    let current_provider = doc
        .get("model_providers")
        .and_then(|providers| providers.get(PROVIDER));
    let applied_provider = applied
        .get("model_providers")
        .and_then(|providers| providers.get(PROVIDER));
    doc.get("model_provider").and_then(Item::as_str) == Some(PROVIDER)
        && provider_value(current_provider, "base_url").is_some()
        && provider_value(current_provider, "base_url")
            == provider_value(applied_provider, "base_url")
        && provider_local_token(current_provider).is_some()
        && provider_local_token(current_provider) == provider_local_token(applied_provider)
}

/// Codex 的 auth 存储位置：只有 `file`（默认）时 `auth.json` 才代表登录态。
fn auth_store_uses_file(home: &Path) -> bool {
    let Ok(Some(text)) = read(&home.join("config.toml")) else {
        return true;
    };
    let Ok(document) = parse(&text) else {
        return false;
    };
    matches!(
        document
            .get("cli_auth_credentials_store")
            .and_then(Item::as_str),
        None | Some("file")
    )
}

/// `auth.json` 里是否存在可用的 ChatGPT 登录凭据。
///
/// 只认真正的登录材料：ChatGPT tokens（`access_token` + `refresh_token` + `id_token`
/// 都必须非空，和 Codex 的 `TokenData` 一致）或 personal access token。单独的
/// `OPENAI_API_KEY` 不算——新版客户端的 Work 身份判断也要求账号登录。
///
/// `cli_auth_credentials_store` 不是 `file`（keyring/auto/未知）时无法从磁盘证明未登录，
/// 按已登录处理，避免把 keyring 用户误判成未登录。
fn chatgpt_signed_in(home: &Path) -> bool {
    if !auth_store_uses_file(home) {
        return true;
    }
    let Ok(Some(text)) = read(&home.join("auth.json")) else {
        return false;
    };
    // 有些工具写 JSON 会带 UTF-8 BOM；serde_json 不接受它，先剥掉再判断。
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(auth) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let Some(object) = auth.as_object() else {
        return false;
    };
    let non_empty = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    };
    if let Some(mode) = object.get("auth_mode").and_then(serde_json::Value::as_str) {
        return match mode {
            "chatgpt" | "chatgptAuthTokens" => object
                .get("tokens")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|tokens| {
                    ["access_token", "refresh_token", "id_token"]
                        .iter()
                        .all(|key| non_empty(tokens.get(*key)))
                }),
            "personalAccessToken" => non_empty(object.get("personal_access_token")),
            _ => false,
        };
    }
    if non_empty(object.get("personal_access_token")) {
        return true;
    }
    object
        .get("tokens")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|tokens| {
            ["access_token", "refresh_token", "id_token"]
                .iter()
                .all(|key| non_empty(tokens.get(*key)))
        })
}

/// 已发布目录里的模型标识：客户端切模型时写的 slug 必须来自这里。
fn catalog_slugs(published: &DocumentMut) -> Vec<String> {
    published
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|catalog| {
            catalog
                .get("models")
                .and_then(serde_json::Value::as_array)
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|model| {
                            model
                                .get("slug")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .collect()
                })
        })
        .unwrap_or_default()
}
fn route_matches(doc: &DocumentMut, reference: &DocumentMut) -> bool {
    let mut current = ROUTING_KEYS
        .iter()
        .map(|key| doc.get(key).map(Item::to_string))
        .collect::<Vec<_>>();
    current.push(
        doc.get("model_providers")
            .and_then(|i| i.get(PROVIDER))
            .map(Item::to_string),
    );
    let mut reference_values = ROUTING_KEYS
        .iter()
        .map(|key| reference.get(key).map(Item::to_string))
        .collect::<Vec<_>>();
    reference_values.push(
        reference
            .get("model_providers")
            .and_then(|i| i.get(PROVIDER))
            .map(Item::to_string),
    );
    current == reference_values
}
/// 客户端切到这个模型仍然可以路由：要么它还是我们写下的 slug，要么切换后的 slug 仍在
/// 本次发布目录里。只有后者需要读目录文件。
fn model_routes(doc: &DocumentMut, published: &DocumentMut) -> bool {
    let slug = doc
        .get(MODEL_KEY)
        .and_then(Item::as_str)
        .unwrap_or_default()
        .trim();
    if slug.is_empty() {
        return false;
    }
    if published
        .get(MODEL_KEY)
        .and_then(Item::as_str)
        .map(str::trim)
        == Some(slug)
    {
        return true;
    }
    catalog_slugs(published).iter().any(|known| known == slug)
}
fn external(doc: &DocumentMut) -> bool {
    doc.get("model_provider")
        .and_then(Item::as_str)
        .is_some_and(|p| p != "openai")
        || doc.get("openai_base_url").is_some()
        || doc.get("profile").is_some()
        || doc
            .get("model_providers")
            .and_then(|i| i.get(PROVIDER))
            .is_some()
}
/// 把 `reference` 里的受管字段（`OWNED_KEYS` + provider 表）搬到 `doc` 上。
///
/// 两个调用点：撤销时把接管前的值还回去；再接管时把新收据的原值基线对齐旧收据。
fn restore_owned(doc: &mut DocumentMut, reference: &DocumentMut) {
    for key in OWNED_KEYS {
        if let Some(item) = reference.get(key) {
            doc[key] = item.clone();
        } else {
            doc.remove(key);
        }
    }
    if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        if let Some(item) = reference
            .get("model_providers")
            .and_then(|providers| providers.get(PROVIDER))
        {
            providers.insert(PROVIDER, item.clone());
        } else {
            providers.remove(PROVIDER);
        }
    }
    if reference.get("model_providers").is_none()
        && doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.is_empty())
    {
        doc.remove("model_providers");
    }
}

/// 撤销时只把仍等于 `applied` 的受管字段还原；用户在接管后自己改过的字段保留下来。
///
/// 这是撤销语义的三方合并：`original` 是接管前，`applied` 是我们写的，`doc` 是现在。
/// 用户改过的字段已经不再等于 `applied`，继续按 `original` 覆盖就等于把用户后来的选择
/// 也一起撤销掉，违背“只撤回自己的字段”。
fn restore_owned_preserving_user_changes(
    doc: &mut DocumentMut,
    original: &DocumentMut,
    applied: &DocumentMut,
) -> Vec<String> {
    let mut preserved = Vec::new();
    for key in OWNED_KEYS {
        let current = doc.get(key).map(Item::to_string);
        let published = applied.get(key).map(Item::to_string);
        if current == published {
            if let Some(item) = original.get(key) {
                doc[key] = item.clone();
            } else {
                doc.remove(key);
            }
        } else if current != original.get(key).map(Item::to_string) {
            preserved.push((*key).to_owned());
        }
    }
    let current_provider = doc
        .get("model_providers")
        .and_then(|providers| providers.get(PROVIDER))
        .map(Item::to_string);
    let published_provider = applied
        .get("model_providers")
        .and_then(|providers| providers.get(PROVIDER))
        .map(Item::to_string);
    if current_provider == published_provider {
        if let Some(providers) = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
        {
            if let Some(item) = original
                .get("model_providers")
                .and_then(|providers| providers.get(PROVIDER))
            {
                providers.insert(PROVIDER, item.clone());
            } else {
                providers.remove(PROVIDER);
            }
        }
    } else if current_provider
        != original
            .get("model_providers")
            .and_then(|providers| providers.get(PROVIDER))
            .map(Item::to_string)
    {
        preserved.push("model_providers.haxsd-byok".into());
    }
    if original.get("model_providers").is_none()
        && doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.is_empty())
    {
        doc.remove("model_providers");
    }
    preserved
}

/// 新收据的原值基线：当前文件内容（用户可能又改过别的键）加上旧收据记下的受管字段原值。
///
/// 没有这一步，"用户手动把路由改回原样、但 `web_search` 还是我们写的 disabled"这种半还原
/// 状态会被当成用户的原值写进新收据，接管前的 `web_search` 再也回不来。
fn rebase_original(current: &str, previous: Option<&str>) -> Result<String> {
    let mut doc = parse(current)?;
    restore_owned(&mut doc, &parse(previous.unwrap_or(""))?);
    Ok(doc.to_string())
}

/// 收据里发布的那条路由：provider 名、目录指针、请求出口与令牌。
fn published_route(applied: &DocumentMut) -> Option<PublishedRoute> {
    let provider = applied
        .get("model_provider")
        .and_then(Item::as_str)?
        .to_owned();
    let catalog = PathBuf::from(applied.get("model_catalog_json").and_then(Item::as_str)?);
    let provider_item = applied
        .get("model_providers")
        .and_then(|providers| providers.get(provider.as_str()))?;
    Some(PublishedRoute {
        provider,
        catalog,
        base_url: provider_item
            .get("base_url")
            .and_then(Item::as_str)?
            .to_owned(),
        token: provider_local_token(Some(provider_item))?.to_owned(),
    })
}

/// 准备写入的路由；与收据里的发布形态用同一组字段参与受管要求比较。
fn prepared_route(route: &ConfigRoute) -> PublishedRoute {
    PublishedRoute {
        provider: PROVIDER.to_owned(),
        catalog: route.catalog_path.clone(),
        base_url: route.base_url.clone(),
        token: route.token.clone(),
    }
}

/// provider 表里一个非空标量；缺失与空串都按"没有这一项"处理。
fn provider_value<'a>(provider: Option<&'a Item>, key: &str) -> Option<&'a str> {
    provider
        .and_then(|provider| provider.get(key))
        .and_then(Item::as_str)
        .filter(|value| !value.is_empty())
}

/// 本机网关令牌在 provider 表里的位置：
/// - 本地模式：`experimental_bearer_token`；
/// - 混合模式：`http_headers.x-haxsd-gateway`（客户端同时带官方 `Authorization`）。
fn provider_local_token(provider: Option<&Item>) -> Option<&str> {
    provider_value(provider, "experimental_bearer_token").or_else(|| {
        provider
            .and_then(|provider| provider.get("http_headers"))
            .and_then(|headers| headers.get("x-haxsd-gateway"))
            .and_then(Item::as_str)
            .filter(|value| !value.is_empty())
    })
}

pub fn inspect(home: &Path, requirements: &RequirementsSource) -> Result<ConfigStatus> {
    absolute(home)?;
    let path = home.join("config.toml");
    let text = read(&path)?;
    let doc = parse(text.as_deref().unwrap_or(""))?;
    let existing_receipt = receipt(home)?;
    // 最终收据优先；没有最终收据时才把待提交收据当作恢复基线。最终收据存在时
    // 不解析待提交文件，避免旧/损坏的半写文件影响已提交状态。
    let pending = if existing_receipt.is_none() {
        pending_receipt(home)?
    } else {
        None
    };
    let has_pending = pending.is_some();
    // 有恢复基线才需要读策略。策略不可读时保留收据事实，只把 applied 降级为未知；
    // 撤销不受影响。
    let (managed, managed_error) = if existing_receipt.is_some() {
        match requirements.load() {
            Ok(managed) => (managed, None),
            Err(error) => (ManagedRequirements::default(), Some(error.to_string())),
        }
    } else {
        (ManagedRequirements::default(), None)
    };
    let (applied, conflict, restorable, conflicts, managed_conflicts, route_is_owned) =
        if let Some(receipt) = existing_receipt {
            let applied = parse(&receipt.applied)?;
            let original = parse(original_text(&receipt).unwrap_or(""))?;
            let own = route_matches(&doc, &applied) && model_routes(&doc, &applied);
            let original_route = route_matches(&doc, &original);
            let managed_conflicts = published_route(&applied)
                .map(|published| managed.route_conflicts(&published))
                .unwrap_or_default();
            (
                own && managed_conflicts.is_empty() && managed_error.is_none(),
                (!own && !original_route)
                    || !managed_conflicts.is_empty()
                    || managed_error.is_some(),
                true,
                field_conflicts(&doc, &applied),
                managed_conflicts,
                route_owned(&doc, &applied),
            )
        } else if let Some(pending) = pending {
            // 配置可能已经写入，但最终收据没有落盘。对外仍算未生效，恢复基线存在。
            let intended = parse(&pending.applied)?;
            (
                false,
                true,
                true,
                field_conflicts(&doc, &intended),
                Vec::new(),
                route_owned(&doc, &intended),
            )
        } else {
            (false, external(&doc), false, Vec::new(), Vec::new(), false)
        };
    let conflict_kind = if has_pending {
        "incomplete_update"
    } else if managed_error.is_some() {
        "policy_unavailable"
    } else if !managed_conflicts.is_empty() {
        "managed"
    } else if !conflict {
        "none"
    } else if route_is_owned {
        "local_drift"
    } else {
        "foreign_provider"
    };
    let message = if has_pending {
        "Codex configuration update was interrupted; restore is available"
    } else if managed_error.is_some() {
        "Codex requirements could not be read; restore is still available"
    } else if !managed_conflicts.is_empty() {
        "Codex routing is constrained by administrator requirements"
    } else if conflict_kind == "local_drift" {
        "Codex configuration still points at this gateway but its catalog or model changed"
    } else if conflict {
        "Codex routing is managed by another configuration or was modified"
    } else if applied {
        "Codex configuration is applied"
    } else {
        "Codex configuration is not applied"
    };
    Ok(ConfigStatus {
        home: home.display().to_string(),
        config_path: path.display().to_string(),
        applied,
        restorable,
        conflict,
        conflicts,
        conflict_kind,
        route_owned: route_is_owned,
        managed_conflicts,
        restore_preserved: Vec::new(),
        managed_error,
        managed_scope: MANAGED_SCOPE,
        chatgpt_signed_in: chatgpt_signed_in(home),
        message: message.into(),
    })
}
pub fn apply(
    home: &Path,
    route: &ConfigRoute,
    requirements: &RequirementsSource,
) -> Result<ConfigStatus> {
    apply_with_force(home, route, requirements, false)
}

pub fn apply_with_force(
    home: &Path,
    route: &ConfigRoute,
    requirements: &RequirementsSource,
    force: bool,
) -> Result<ConfigStatus> {
    apply_inner(home, route, requirements, force, None)
}

/// 与 [`apply_with_force`] 相同，但顺带发布新目录。
///
/// 目录发布只能发生在全部校验之后：混合登录、管理员要求、外部改动任一拒绝时，
/// 用户家里不该多出新目录文件、不该被改过的 `config.toml` 指针。
pub fn apply_with_catalog(
    home: &Path,
    route: &ConfigRoute,
    catalog: &[u8],
    requirements: &RequirementsSource,
    force: bool,
) -> Result<ConfigStatus> {
    apply_inner(home, route, requirements, force, Some(catalog))
}

fn apply_inner(
    home: &Path,
    route: &ConfigRoute,
    requirements: &RequirementsSource,
    force: bool,
    catalog: Option<&[u8]>,
) -> Result<ConfigStatus> {
    absolute(home)?;
    absolute(&route.catalog_path)?;
    let url = url::Url::parse(&route.base_url).map_err(|e| Error::Config(e.to_string()))?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || route.token.is_empty()
        || route.model.is_empty()
    {
        return Err(Error::Config("invalid local Codex route".into()));
    }
    if route.mode == CodexMode::Hybrid && !chatgpt_signed_in(home) {
        return Err(Error::Config(
            "sign in to ChatGPT before enabling Codex hybrid mode".into(),
        ));
    }
    // 管理员要求无法通过写用户配置覆盖；在动任何文件之前就拒绝，避免留下一条
    // 看似成功、实际由管理员路由接管的配置。
    let managed = requirements.load()?;
    if !managed.route_conflicts(&prepared_route(route)).is_empty() {
        return Err(Error::Config(
            "Codex routing is constrained by administrator requirements".into(),
        ));
    }
    let path = home.join("config.toml");
    let original = read(&path)?;
    let mut doc = parse(original.as_deref().unwrap_or(""))?;
    // 目录发布必须等全部校验之后：这里只记下旧指针，真正写盘在最后。
    let previous_catalog = doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .map(PathBuf::from);
    let mut rebased_original = None;
    // 存量接管缺少新受管字段时会走完整重写；这条路径仍是我们自己的 provider，
    // 不能被 `external()` 当成外部路由拒绝。
    let mut upgrading_owned_provider = false;
    let existing_receipt = receipt(home)?;
    let first_takeover = existing_receipt.is_none();
    if existing_receipt.is_none() && pending_receipt(home)?.is_some() {
        return Err(Error::Config(
            "restore the interrupted Codex configuration update before applying".into(),
        ));
    }
    if let Some(receipt) = existing_receipt {
        let current = inspect(home, requirements)?;
        if current.applied {
            let desired_provider = doc["model_providers"][PROVIDER].clone();
            let current_name = if route.mode == CodexMode::Hybrid {
                "OpenAI"
            } else {
                "haxsd byok"
            };
            // 目录变更与路由变更要分开判：调用方交来新目录时，模型库编辑导致的目录
            // 快照过期不该被当成用户改了 Codex 路由而拒绝应用。
            let catalog_changed = doc["model_catalog_json"].as_str()
                != Some(route.catalog_path.to_string_lossy().as_ref());
            let non_catalog_changed = desired_provider.get("base_url").and_then(Item::as_str)
                != Some(route.base_url.as_str())
                || doc["model"].as_str() != Some(route.model.as_str())
                || provider_local_token(Some(&desired_provider)) != Some(route.token.as_str())
                || desired_provider.get("name").and_then(Item::as_str) != Some(current_name)
                || desired_provider
                    .get("requires_openai_auth")
                    .and_then(Item::as_bool)
                    != Some(route.mode == CodexMode::Hybrid)
                || desired_provider.get("http_headers").is_some()
                    != (route.mode == CodexMode::Hybrid);
            let route_changed = non_catalog_changed || (catalog.is_none() && catalog_changed);
            if route_changed && !force {
                return Err(Error::Config(
                    "restore the existing Codex route before changing it".into(),
                ));
            }
            // 受管 provider 字段会随版本增加：旧收据的路由比较覆盖不到新字段，
            // 只比较路由会让升级前的接管永远缺这些字段。缺失或值过期时继续走完整
            // 重写（保留旧收据的原值基线）。
            let managed_provider_stale = desired_provider
                .get("stream_idle_timeout_ms")
                .and_then(Item::as_integer)
                != Some(1_800_000)
                || desired_provider
                    .get("capabilities")
                    .and_then(|capabilities| capabilities.get("external_web_access"))
                    .and_then(Item::as_bool)
                    != Some(false)
                || desired_provider
                    .get("capabilities")
                    .and_then(|capabilities| capabilities.get("remote_compaction"))
                    .and_then(Item::as_str)
                    != Some("unsupported");
            if !route_changed && !force && !managed_provider_stale {
                // 只有目录快照过期时刷新指针：模型库编辑后客户端看到的模型列表要跟上。
                if catalog_changed {
                    if let Some(bytes) = catalog {
                        republish_catalog(home, bytes)?;
                    }
                }
                // 旧版本把默认模型的窗口写成了全局覆盖：这里顺手清掉，让已接管的用户
                // 不必先撤销再应用就能拿到逐模型的窗口。
                drop_global_limits(home)?;
                return inspect(home, requirements);
            }
            upgrading_owned_provider = managed_provider_stale && !route_changed;
            // 强制接管要更新路由，但撤销基线必须仍是接管前的受管字段原值。
            rebased_original = Some(rebase_original(
                original.as_deref().unwrap_or(""),
                original_text(&receipt),
            )?);
        }
        if !current.applied
            && !force
            && !route_matches(&doc, &parse(original_text(&receipt).unwrap_or(""))?)
        {
            return Err(Error::Config(
                "Codex managed configuration was modified; refusing to overwrite".into(),
            ));
        }
        if !current.applied && !force {
            // 路由已经回到原样，但受管字段里可能还留着我们的值；新收据的原值基线要
            // 沿用旧收据，否则这些残留会被当成用户的原值。
            if let Some(current_text) = original.as_deref() {
                rebased_original = Some(rebase_original(current_text, original_text(&receipt))?);
            }
        }
        if !current.applied && force {
            if !external(&doc) && owned_item(&doc, PROVIDER_KEY).is_some() {
                if let Some(current_text) = original.as_deref() {
                    rebased_original =
                        Some(rebase_original(current_text, original_text(&receipt))?);
                }
            } else {
                // 另一款工具改过的配置就是新的“用户原值”：撤销时回到这里，而不是旧收据。
                rebased_original = Some(original.clone().unwrap_or_default());
            }
        }
        // 旧收据保留到新收据成功写入：后面的 external 检查、并发修改检查或备份写入
        // 都可能拒绝这次应用；先删收据会让一次无副作用的拒绝丢掉撤销基线。
    }
    if !force && external(&doc) && !upgrading_owned_provider {
        return Err(Error::Config(
            "Codex already selects another provider, base URL or profile; refusing to overwrite"
                .into(),
        ));
    }
    if force && external(&doc) && rebased_original.is_none() {
        // 外部 provider 在覆盖前先留一份可恢复基线。
        rebased_original = Some(original.clone().unwrap_or_default());
    }
    doc["model"] = value(route.model.as_str());
    doc["web_search"] = value("disabled");
    doc["model_provider"] = value(PROVIDER);
    doc["model_catalog_json"] = value(route.catalog_path.to_string_lossy().as_ref());
    // 窗口与压缩阈值只在能力目录里逐模型声明：全局键会盖住目录，客户端换模型时
    // 又不会更新它，最终把 800k 的模型压回默认模型的窗口。
    for key in LEGACY_GLOBAL_LIMITS {
        doc.remove(key);
    }
    doc["model_providers"][PROVIDER]["name"] = value(if route.mode == CodexMode::Hybrid {
        "OpenAI"
    } else {
        "haxsd byok"
    });
    doc["model_providers"][PROVIDER]["base_url"] = value(route.base_url.as_str());
    doc["model_providers"][PROVIDER]["wire_api"] = value("responses");
    doc["model_providers"][PROVIDER]["supports_websockets"] = value(false);
    // 对齐网关 1800s 空闲超时，避免长思考模型在 Codex 默认 300s 处被客户端判定断流。
    doc["model_providers"][PROVIDER]["stream_idle_timeout_ms"] = value(1_800_000_i64);
    doc["model_providers"][PROVIDER]["capabilities"]["remote_compaction"] = value("unsupported");
    doc["model_providers"][PROVIDER]["capabilities"]["external_web_access"] = value(false);
    let provider = doc["model_providers"][PROVIDER]
        .as_table_like_mut()
        .ok_or_else(|| Error::Config("Codex provider config is not a table".into()))?;
    provider.remove("experimental_bearer_token");
    provider.remove("http_headers");
    if route.mode == CodexMode::Hybrid {
        provider.insert("requires_openai_auth", value(true));
        let mut headers = InlineTable::new();
        headers.insert("x-haxsd-gateway", route.token.as_str().into());
        provider.insert("http_headers", value(headers));
    } else {
        provider.insert("requires_openai_auth", value(false));
        provider.insert("experimental_bearer_token", value(route.token.as_str()));
    }
    // 全部校验已过，现在才允许落盘：建目录 → 一致性检查 → 目录快照 → 配置 →
    // 待提交收据 → 最终收据。目录快照不能早于一致性检查，否则被拒绝的应用会留下
    // 一个没有配置引用的孤儿文件。
    fs::create_dir_all(home)?;
    let applied = doc.to_string();
    let receipt_original = rebased_original.or_else(|| original.clone());
    let receipt = serde_json::to_vec(&Receipt {
        version: 1,
        original: receipt_original,
        applied: applied.clone(),
    })?;
    if read(&path)? != original {
        return Err(Error::Config(
            "Codex config changed while preparing the update".into(),
        ));
    }
    // 首次接管前保留整份原文件。用户之后在 Codex 里改插件/审批/沙箱也能从这里找回；
    // 重复接管不覆盖它，保证备份始终是"接管发生前"的那一份。
    let backup = home.join(BACKUP);
    if first_takeover && !backup.exists() {
        if let Some(original) = original.as_deref() {
            atomic_write(&backup, original.as_bytes())?;
        }
    }
    // 所有拒绝与一致性检查都在旧收据还在时完成；先写待提交收据，再落新配置，
    // 最后写最终收据作为提交标记。配置已写而最终收据失败时，待提交收据仍能撤销。
    if read(&path)? != original {
        return Err(Error::Config(
            "Codex config changed before replacement; restore receipt retained".into(),
        ));
    }
    if let Some(bytes) = catalog {
        write_catalog(home, bytes)?;
    }
    atomic_write(&home.join(PENDING), &receipt)?;
    atomic_write(&path, applied.as_bytes())?;
    atomic_write(&home.join(RECEIPT), &receipt)?;
    // 最终收据已提交，待提交文件只是残留；删除失败不影响可撤销性。
    let _ = remove_receipt_file(&home.join(PENDING));
    // 上一份目录是本应用的产物，留着只会让人分不清哪份在用。
    if let Some(previous) = previous_catalog.filter(|previous| previous != &route.catalog_path) {
        if previous.parent() == Some(home) {
            if let Err(error) = fs::remove_file(&previous) {
                tracing::warn!(%error, path = %previous.display(), "Codex catalog cleanup failed");
            }
        }
    }
    prune_stale_catalogs(home, Some(route.catalog_path.as_path()));
    inspect(home, requirements)
}
pub fn restore(home: &Path, requirements: &RequirementsSource) -> Result<ConfigStatus> {
    restore_with_policy(home, requirements, true)
}

/// 退出/崩溃清理用的强制收回：不保留用户后来改过的受管字段。
///
/// 正常撤销走 [`restore`] 的三方合并；但如果应用已经退出，路由仍指向一个没人监听的
/// 本地端口，用户的每次 Codex 请求都会失败。这里优先保证把我们的路由收干净。
pub fn restore_forced(home: &Path, requirements: &RequirementsSource) -> Result<ConfigStatus> {
    restore_with_policy(home, requirements, false)
}

fn restore_with_policy(
    home: &Path,
    requirements: &RequirementsSource,
    preserve_user_changes: bool,
) -> Result<ConfigStatus> {
    absolute(home)?;
    let Some(receipt) = effective_receipt(home)? else {
        return inspect(home, requirements);
    };
    let path = home.join("config.toml");
    let current = read(&path)?;
    let mut doc = parse(current.as_deref().unwrap_or(""))?;
    let original_source = original_text(&receipt);
    let original = parse(original_source.unwrap_or(""))?;
    // 正常撤销只还原仍等于 applied 的字段；退出清理则强制收回路由，避免留下死端口。
    let preserved = if preserve_user_changes {
        restore_owned_preserving_user_changes(&mut doc, &original, &parse(&receipt.applied)?)
    } else {
        restore_owned(&mut doc, &original);
        Vec::new()
    };
    let updated = doc.to_string();
    if Some(updated.as_str()) != current.as_deref() {
        if read(&path)? != current {
            return Err(Error::Config("Codex config changed during restore".into()));
        }
        if updated.is_empty() && original_source.is_none() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        } else {
            atomic_write(&path, updated.as_bytes())?;
        }
    }
    // 配置已经恢复；收据清理失败必须单独报告，不能伪装成恢复写入失败。
    // 未知目录不递归删除：失败时保留最终收据，用户修好残留后可以重试。
    let active_catalog = doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .map(PathBuf::from);
    prune_stale_catalogs(home, active_catalog.as_deref());
    if let Err(error) = remove_receipt_file(&home.join(PENDING)) {
        return Err(Error::Config(format!(
            "Codex configuration restored, but the pending receipt could not be removed: {error}"
        )));
    }
    if let Err(error) = remove_receipt_file(&home.join(RECEIPT)) {
        return Err(Error::Config(format!(
            "Codex configuration restored, but the restore receipt could not be removed: {error}"
        )));
    }
    let mut status = inspect(home, requirements)?;
    if !preserved.is_empty() {
        status.message = format!(
            "Codex configuration restored; kept user changes to {}",
            preserved.join(", ")
        );
    }
    status.restore_preserved = preserved;
    Ok(status)
}

/// 退出的收回判断：当前请求出口是否仍是本机网关。
///
/// `inspect().applied` 要求目录指针和模型也逐字一致；退出时不需要那么严格：只要还选中
/// 我们的 provider、`base_url` 与令牌未变，配置就仍指向本应用即将停止的端口，应当收回。
/// provider 已被别家接管或端点/令牌被改过时返回 false，避免覆盖他人的配置。
pub(crate) fn owned_route_active(home: &Path) -> Result<bool> {
    absolute(home)?;
    let Some(receipt) = effective_receipt(home)? else {
        return Ok(false);
    };
    let path = home.join("config.toml");
    let Some(current) = read(&path)? else {
        return Ok(false);
    };
    let doc = parse(&current)?;
    let applied = parse(&receipt.applied)?;
    Ok(route_owned(&doc, &applied))
}

pub(super) fn applied_catalog(
    home: &Path,
    requirements: &RequirementsSource,
) -> Result<Option<serde_json::Value>> {
    use sha2::{Digest, Sha256};
    let status = inspect(home, requirements)?;
    // 受管要求接管了路由时，本地目录只是残留：不覆盖它，也不在每次请求上刷错误。
    if status.conflict && status.managed_conflicts.is_empty() {
        return Err(Error::Config(
            "Codex managed configuration has external changes".into(),
        ));
    }
    if !status.applied {
        return Ok(None);
    }
    let doc = parse(&fs::read_to_string(home.join("config.toml"))?)?;
    let path = PathBuf::from(
        doc["model_catalog_json"]
            .as_str()
            .ok_or_else(|| Error::Config("missing Codex model catalog".into()))?,
    );
    let bytes = fs::read(&path)?;
    let expected = format!(
        "haxsd-byok-models-{}.json",
        hex::encode(Sha256::digest(&bytes))
    );
    if path.parent() != Some(home)
        || path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str())
    {
        return Err(Error::Config(
            "Codex model catalog was modified outside this application".into(),
        ));
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// 删除旧版本写下的全局窗口/压缩阈值，并同步收据里的 applied 快照。
///
/// 只改这两个键：`model`、其它受管字段与用户自己的配置都原样保留。没有收据
/// （未接管）时不写任何文件；返回是否真的改过。配置已不是我们发布的那条时拒绝——
/// 那属于冲突，应该由用户显式撤销，而不是在这里替他改文件。
pub(super) fn drop_global_limits(home: &Path) -> Result<bool> {
    absolute(home)?;
    let Some(receipt) = receipt(home)? else {
        return Ok(false);
    };
    let path = home.join("config.toml");
    let Some(current) = read(&path)? else {
        return Ok(false);
    };
    let mut doc = parse(&current)?;
    let mut applied = parse(&receipt.applied)?;
    if !route_matches(&doc, &applied) {
        return Err(Error::Config(
            "Codex managed configuration was modified; refusing to drop its global limits".into(),
        ));
    }
    let mut changed = false;
    for key in LEGACY_GLOBAL_LIMITS {
        changed |= doc.remove(key).is_some();
        changed |= applied.remove(key).is_some();
    }
    if !changed {
        return Ok(false);
    }
    if read(&path)?.as_deref() != Some(current.as_str()) {
        return Err(Error::Config(
            "Codex config changed while preparing the update".into(),
        ));
    }
    atomic_write(
        &home.join(RECEIPT),
        &serde_json::to_vec(&Receipt {
            version: 1,
            original: receipt.original,
            applied: applied.to_string(),
        })?,
    )?;
    if read(&path)?.as_deref() != Some(current.as_str()) {
        return Err(Error::Config(
            "Codex config changed before replacement; restore receipt retained".into(),
        ));
    }
    atomic_write(&path, doc.to_string().as_bytes())?;
    Ok(true)
}

/// 目录文件的路径完全由内容决定，所以不用写盘就能先算出目标路径。
pub(super) fn catalog_path_for(home: &Path, bytes: &[u8]) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(bytes));
    home.join(format!("haxsd-byok-models-{digest}.json"))
}

fn is_managed_catalog_name(name: &str) -> bool {
    name.strip_prefix("haxsd-byok-models-")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn same_catalog_path(home: &Path, keep: &Path, candidate: &Path) -> bool {
    let resolved_keep = if keep.is_absolute() {
        keep.to_path_buf()
    } else {
        home.join(keep)
    };
    match (
        fs::canonicalize(&resolved_keep),
        fs::canonicalize(candidate),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => {
            #[cfg(windows)]
            {
                resolved_keep
                    .to_string_lossy()
                    .replace('/', "\\")
                    .eq_ignore_ascii_case(&candidate.to_string_lossy().replace('/', "\\"))
            }
            #[cfg(not(windows))]
            {
                resolved_keep == candidate
            }
        }
    }
}

/// 清掉本应用在 Codex 目录里遗留的旧模型目录快照；只匹配自己的命名格式，
/// 不碰用户的其它 JSON 文件，当前仍在使用的目录显式保留。
fn prune_stale_catalogs(home: &Path, keep: Option<&Path>) {
    let Ok(entries) = fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep.is_some_and(|keep| same_catalog_path(home, keep, &path)) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_managed_catalog_name(name) {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "Codex catalog cleanup failed");
            }
        }
    }
}

pub(super) fn write_catalog(home: &Path, bytes: &[u8]) -> Result<PathBuf> {
    absolute(home)?;
    let path = catalog_path_for(home, bytes);
    fs::create_dir_all(home)?;
    let mut file = tempfile::NamedTempFile::new_in(home)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    if let Err(error) = file.persist_noclobber(&path) {
        if error.error.kind() != std::io::ErrorKind::AlreadyExists || fs::read(&path)? != bytes {
            return Err(Error::Config(
                "Codex model catalog path is occupied by another file".into(),
            ));
        }
    }
    Ok(path)
}

/// 目录是写给客户端的快照，模型被编辑后它会过期。请求路径读的是模型库里的最新
/// 配置，这里把目录刷新到同一份路由：只换 `model_catalog_json` 指针——`model` 是
/// 客户端自己的选择，切过模型不能被重置。
pub(super) fn republish_catalog(home: &Path, catalog: &[u8]) -> Result<PathBuf> {
    absolute(home)?;
    let Some(receipt) = receipt(home)? else {
        return Err(Error::Config(
            "Codex configuration is not applied; refusing to republish its catalog".into(),
        ));
    };
    let path = home.join("config.toml");
    let original = read(&path)?;
    let mut doc = parse(original.as_deref().unwrap_or(""))?;
    let previous = doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .map(PathBuf::from);
    let catalog_path = catalog_path_for(home, catalog);
    let pointer = catalog_path.to_string_lossy().into_owned();
    doc["model_catalog_json"] = value(pointer.as_str());
    // 恢复收据里的 applied 快照必须跟着换指针：`inspect`/`restore` 靠它判断配置
    // 是否仍由本应用发布，不同步的话这次刷新会被当成外部改动。
    let mut applied = parse(&receipt.applied)?;
    applied["model_catalog_json"] = value(pointer.as_str());
    let updated = doc.to_string();
    if read(&path)? != original {
        return Err(Error::Config(
            "Codex config changed while preparing the update".into(),
        ));
    }
    write_catalog(home, catalog)?;
    atomic_write(
        &home.join(RECEIPT),
        &serde_json::to_vec(&Receipt {
            version: 1,
            original: receipt.original,
            applied: applied.to_string(),
        })?,
    )?;
    atomic_write(&path, updated.as_bytes())?;
    // 上一份目录是本应用的产物，留着只会让人分不清哪份在用。
    if let Some(previous) = previous.filter(|previous| previous != &catalog_path) {
        if previous.parent() == Some(home) {
            if let Err(error) = fs::remove_file(&previous) {
                tracing::warn!(%error, path = %previous.display(), "Codex catalog cleanup failed");
            }
        }
    }
    prune_stale_catalogs(home, Some(catalog_path.as_path()));
    Ok(catalog_path)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Config("Codex path has no parent".into()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| Error::Io(error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些单元测试只覆盖本地文件所有权；受管 requirements 由 requirements 模块与
    /// 集成测试用明确的临时文件覆盖，这里绝不触发系统策略探测。
    fn inspect(home: &Path) -> Result<ConfigStatus> {
        super::inspect(home, &RequirementsSource::unmanaged())
    }

    fn apply(home: &Path, route: &ConfigRoute) -> Result<ConfigStatus> {
        super::apply(home, route, &RequirementsSource::unmanaged())
    }

    fn apply_force(home: &Path, route: &ConfigRoute) -> Result<ConfigStatus> {
        super::apply_with_force(home, route, &RequirementsSource::unmanaged(), true)
    }

    fn restore(home: &Path) -> Result<ConfigStatus> {
        super::restore(home, &RequirementsSource::unmanaged())
    }

    /// 发布目录：客户端在它自己的界面里能选到的 slug 来自这里。
    fn catalog(home: &Path, slugs: &[&str]) -> PathBuf {
        let path = home.join("models.json");
        let models = slugs
            .iter()
            .map(|slug| serde_json::json!({"slug": slug}))
            .collect::<Vec<_>>();
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({"models": models})).unwrap(),
        )
        .unwrap();
        path
    }

    fn route(home: &Path) -> ConfigRoute {
        ConfigRoute {
            model: "model-a".into(),
            base_url: "http://127.0.0.1:43120/v1".into(),
            token: "local-test-token".into(),
            catalog_path: catalog(home, &["model-a", "model-b"]),
            mode: CodexMode::Local,
        }
    }

    fn applied_home(content: Option<&str>) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        if let Some(content) = content {
            fs::write(directory.path().join("config.toml"), content).unwrap();
        }
        apply(directory.path(), &route(directory.path())).unwrap();
        directory
    }

    /// 客户端切换模型就是重写 config.toml 里的这一行。
    fn switch_client_model(home: &Path, slug: &str) {
        edit(home, |doc| doc[MODEL_KEY] = value(slug));
    }

    /// `apply_with_catalog` 必须在所有校验都过了之后才碰磁盘：一次被拒的应用
    /// 不该在用户家里留下新目录文件，也不该改旧配置与收据。
    fn assert_nothing_written(home: &Path, before: &[u8], receipt_before: &[u8], catalog: &[u8]) {
        assert_eq!(fs::read(home.join("config.toml")).unwrap(), before);
        assert_eq!(fs::read(home.join(RECEIPT)).unwrap(), receipt_before);
        assert!(
            !catalog_path_for(home, catalog).exists(),
            "a rejected apply must not leave a new catalog file behind"
        );
    }

    #[test]
    fn a_catalog_publish_that_fails_hybrid_sign_in_writes_nothing() {
        let directory = applied_home(Some("[model_providers.other]\nname = \"other\"\n"));
        let home = directory.path();
        let before = fs::read(home.join("config.toml")).unwrap();
        let receipt_before = fs::read(home.join(RECEIPT)).unwrap();

        let catalog_bytes = br#"{"models":[{"slug":"model-c"}]}"#;
        let mut hybrid = route(home);
        hybrid.catalog_path = catalog_path_for(home, catalog_bytes);
        hybrid.mode = CodexMode::Hybrid;
        let error = apply_with_catalog(
            home,
            &hybrid,
            catalog_bytes,
            &RequirementsSource::unmanaged(),
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("ChatGPT"), "{error}");
        assert_nothing_written(home, &before, &receipt_before, catalog_bytes);
    }

    #[test]
    fn a_catalog_publish_that_changes_the_route_is_rejected_without_touching_files() {
        let directory = applied_home(None);
        let home = directory.path();
        let before = fs::read(home.join("config.toml")).unwrap();
        let receipt_before = fs::read(home.join(RECEIPT)).unwrap();

        let catalog_bytes = br#"{"models":[{"slug":"model-c"}]}"#;
        let mut changed = route(home);
        changed.catalog_path = catalog_path_for(home, catalog_bytes);
        changed.model = "model-c".into();
        let error = apply_with_catalog(
            home,
            &changed,
            catalog_bytes,
            &RequirementsSource::unmanaged(),
            false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("restore the existing"),
            "{error}"
        );
        assert_nothing_written(home, &before, &receipt_before, catalog_bytes);
    }

    #[test]
    fn a_catalog_only_change_is_republished_without_touching_the_route() {
        let directory = applied_home(None);
        let home = directory.path();
        let catalog_bytes = br#"{"models":[{"slug":"model-a"},{"slug":"model-c"}]}"#;
        let old_catalog = home.join("models.json");
        assert!(old_catalog.exists());
        let mut refreshed = route(home);
        refreshed.catalog_path = catalog_path_for(home, catalog_bytes);
        let status = apply_with_catalog(
            home,
            &refreshed,
            catalog_bytes,
            &RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();
        assert!(status.applied);
        assert!(refreshed.catalog_path.exists());
        let applied = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(applied.contains(&refreshed.catalog_path.to_string_lossy().into_owned()));
        // 旧目录是本产品产物，换了指针就该清掉，否则用户分不清哪份在用。
        assert!(!old_catalog.exists());
    }

    /// 一份有效的 ChatGPT 登录缓存（新版客户端靠 tokens 判断账号身份）。
    fn chatgpt_auth() -> &'static str {
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access","refresh_token":"refresh","id_token":"id"}}"#
    }

    /// 登录态只读：`auth.json` 里有有效 ChatGPT tokens 才算已登录；接管与撤销都不应碰它。
    #[test]
    fn chatgpt_sign_in_is_detected_from_auth_json_and_survives_apply_and_restore() {
        let directory = tempfile::tempdir().unwrap();
        let auth = directory.path().join("auth.json");
        assert!(!inspect(directory.path()).unwrap().chatgpt_signed_in);

        fs::write(&auth, chatgpt_auth()).unwrap();
        assert!(inspect(directory.path()).unwrap().chatgpt_signed_in);

        apply(directory.path(), &route(directory.path())).unwrap();
        assert!(
            inspect(directory.path()).unwrap().chatgpt_signed_in,
            "接管不能动登录凭据"
        );

        restore(directory.path()).unwrap();
        assert!(
            inspect(directory.path()).unwrap().chatgpt_signed_in,
            "撤销也不能动登录凭据"
        );
        assert_eq!(fs::read_to_string(&auth).unwrap(), chatgpt_auth());
    }

    /// API key / 空凭据不算 ChatGPT 登录：界面提示的是"登录账号"，不是"配置了 key"。
    #[test]
    fn api_key_or_empty_auth_json_is_not_a_chatgpt_login() {
        let directory = tempfile::tempdir().unwrap();
        let auth = directory.path().join("auth.json");
        for payload in [
            r#"{}"#,
            r#"{"OPENAI_API_KEY":"sk-test"}"#,
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test"}"#,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":""}}"#,
        ] {
            fs::write(&auth, payload).unwrap();
            assert!(
                !inspect(directory.path()).unwrap().chatgpt_signed_in,
                "{payload}"
            );
        }
    }

    /// 首次接管前保存整份原文件；后续接管/撤销不覆盖它。
    #[test]
    fn first_takeover_backs_up_the_whole_config_file() {
        let directory = tempfile::tempdir().unwrap();
        let original = "model = 'user-choice'\n\n[desktop]\nscale = 1.25\n";
        fs::write(directory.path().join("config.toml"), original).unwrap();

        apply(directory.path(), &route(directory.path())).unwrap();
        let backup = directory.path().join(BACKUP);
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);

        restore(directory.path()).unwrap();
        apply(directory.path(), &route(directory.path())).unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    }

    fn prose_desktop() -> &'static str {
        "[desktop]\nconversationDetailMode = \"STEPS_PROSE\"\nscale = 1.25\n"
    }

    fn config_text(home: &Path) -> String {
        fs::read_to_string(home.join("config.toml")).unwrap()
    }

    /// 界面模式属于 Codex 客户端，接管只改模型路由，不能替用户改显示偏好。
    #[test]
    fn takeover_preserves_the_client_display_mode() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("config.toml"), prose_desktop()).unwrap();
        apply(directory.path(), &route(directory.path())).unwrap();

        let text = config_text(directory.path());
        assert!(
            text.contains("conversationDetailMode = \"STEPS_PROSE\""),
            "接管不能改界面模式: {text}"
        );
        assert!(
            text.contains("scale = 1.25"),
            "其它 desktop 设置不能被带走: {text}"
        );
    }

    /// 已登录就不该碰用户的显示偏好。
    #[test]
    fn signed_in_takeover_leaves_the_prose_setting_alone() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("config.toml"), prose_desktop()).unwrap();
        fs::write(directory.path().join("auth.json"), chatgpt_auth()).unwrap();
        apply(directory.path(), &route(directory.path())).unwrap();
        assert!(config_text(directory.path()).contains("conversationDetailMode = \"STEPS_PROSE\""));
    }

    /// 撤销只恢复受管字段，不能把用户后来选择的界面模式改回去。
    #[test]
    fn restore_preserves_a_later_client_display_mode() {
        let directory = tempfile::tempdir().unwrap();
        let original = "[desktop]\nconversationDetailMode = \"STEPS_COMMANDS\"\nscale = 1.25\n";
        fs::write(directory.path().join("config.toml"), original).unwrap();
        apply(directory.path(), &route(directory.path())).unwrap();

        // 接管后用户在客户端里切到详细模式；撤销不能把它改回去。
        edit(directory.path(), |doc| {
            doc["desktop"]["conversationDetailMode"] = value("STEPS_PROSE")
        });

        restore(directory.path()).unwrap();
        let text = config_text(directory.path());
        assert!(
            text.contains("conversationDetailMode = \"STEPS_PROSE\""),
            "撤销不能覆盖用户后来选的界面模式: {text}"
        );
    }

    /// keyring/auto 存储下 auth.json 不代表登录态：不能把已登录用户误判成未登录。
    #[test]
    fn keyring_auth_store_is_treated_as_signed_in() {
        let directory = tempfile::tempdir().unwrap();
        let config = "cli_auth_credentials_store = \"keyring\"\n[desktop]\nconversationDetailMode = \"STEPS_PROSE\"\n";
        fs::write(directory.path().join("config.toml"), config).unwrap();
        assert!(!directory.path().join("auth.json").exists());

        apply(directory.path(), &route(directory.path())).unwrap();
        let text = config_text(directory.path());
        assert!(
            text.contains("conversationDetailMode = \"STEPS_PROSE\""),
            "keyring 用户的界面模式不能被改写: {text}"
        );
        assert!(inspect(directory.path()).unwrap().chatgpt_signed_in);
    }

    /// 带 UTF-8 BOM 的 auth.json 也要能识别（一些编辑器/脚本会写 BOM）。
    #[test]
    fn auth_json_with_utf8_bom_is_still_recognized() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("auth.json"),
            "\u{feff}{\"auth_mode\":\"chatgpt\",\"tokens\":{\"access_token\":\"a\",\"refresh_token\":\"r\",\"id_token\":\"i\"}}",
        )
        .unwrap();
        assert!(inspect(directory.path()).unwrap().chatgpt_signed_in);
    }

    /// personal access token 在 Codex 里也算 ChatGPT 账号登录。
    #[test]
    fn personal_access_token_counts_as_signed_in() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("auth.json"),
            br#"{"auth_mode":"personalAccessToken","personal_access_token":"pat"}"#,
        )
        .unwrap();
        assert!(inspect(directory.path()).unwrap().chatgpt_signed_in);
    }

    /// 撤销接管不修改客户端自己的界面模式。
    #[test]
    fn restore_leaves_the_client_display_mode_alone() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("config.toml"), prose_desktop()).unwrap();
        apply(directory.path(), &route(directory.path())).unwrap();
        restore(directory.path()).unwrap();
        assert!(config_text(directory.path()).contains("conversationDetailMode = \"STEPS_PROSE\""));
    }

    fn edit(home: &Path, change: impl FnOnce(&mut DocumentMut)) -> String {
        let path = home.join("config.toml");
        let mut doc = parse(&fs::read_to_string(&path).unwrap()).unwrap();
        change(&mut doc);
        let text = doc.to_string();
        fs::write(&path, &text).unwrap();
        text
    }

    /// 客户端切到目录里发布的另一个模型：路由没变，不能报冲突，否则每个请求都 409。
    #[test]
    fn switching_to_another_published_model_keeps_the_route_applied() {
        let directory = applied_home(None);
        switch_client_model(directory.path(), "model-b");
        let status = inspect(directory.path()).unwrap();
        assert!(status.applied, "{}", status.message);
        assert!(!status.conflict, "{}", status.message);
    }

    /// 切到目录里不存在的模型：上游绑定已经不属于本次发布，必须报冲突。
    #[test]
    fn switching_to_an_unpublished_model_is_a_conflict() {
        let directory = applied_home(None);
        switch_client_model(directory.path(), "not-in-catalog");
        let status = inspect(directory.path()).unwrap();
        assert!(!status.applied, "{}", status.message);
        assert!(status.conflict, "{}", status.message);
    }

    /// 接管只发布逐模型的能力目录，不写全局窗口覆盖。
    ///
    /// 全局键只覆盖“接管时的默认模型”，客户端换模型不会更新它：286k 的默认模型会把
    /// 800k 的模型压回 286k（再乘目录里的 95% 就是用户看到的 272k）。
    #[test]
    fn applying_leaves_each_models_window_to_the_catalog() {
        let directory = applied_home(None);
        let doc = parse(&config_text(directory.path())).unwrap();
        for key in LEGACY_GLOBAL_LIMITS {
            assert!(
                doc.get(key).is_none(),
                "{key} 会盖住目录里的窗口: {}",
                config_text(directory.path())
            );
        }
    }

    /// 旧版本写下的全局窗口仍算受管字段：接管期间删除，撤销时按收据还原用户原值。
    #[test]
    fn legacy_global_limits_are_dropped_while_applied_and_restored_on_restore() {
        let original =
            "model = 'user-choice'\nmodel_context_window = 286000\nmodel_auto_compact_token_limit = 228800\n";
        let directory = applied_home(Some(original));
        let doc = parse(&config_text(directory.path())).unwrap();
        assert!(doc.get("model_context_window").is_none());
        assert!(doc.get("model_auto_compact_token_limit").is_none());

        restore(directory.path()).unwrap();
        assert_eq!(config_text(directory.path()), original);
    }

    /// 另一款工具写回了自己的路由：普通 apply 拒绝，force 覆盖并在撤销时还回那份配置。
    #[test]
    fn a_forced_takeover_overwrites_another_tools_route_and_restores_it() {
        let directory = applied_home(None);
        edit(directory.path(), |doc| {
            doc["model_provider"] = value("other");
            doc["model_providers"]["other"]["base_url"] = value("https://elsewhere.example/v1");
        });
        let foreign = config_text(directory.path());
        let error = apply(directory.path(), &route(directory.path())).unwrap_err();
        assert!(
            error.to_string().contains("another provider")
                || error.to_string().contains("was modified"),
            "{error}"
        );

        let status = apply_force(directory.path(), &route(directory.path())).unwrap();
        assert!(status.applied, "{}", status.message);
        assert!(status.conflict_kind == "none", "{}", status.message);

        restore(directory.path()).unwrap();
        assert_eq!(config_text(directory.path()), foreign);
    }

    /// 已经接管的旧配置：再应用一次只清掉全局键，路由仍然是我们的，不需要先撤销。
    #[test]
    fn reapplying_an_old_takeover_drops_its_global_limits() {
        let directory = applied_home(None);
        edit(directory.path(), |doc| {
            doc["model_context_window"] = value(286000);
            doc["model_auto_compact_token_limit"] = value(228800);
        });
        let drifted = inspect(directory.path()).unwrap();
        assert!(drifted.applied, "{}", drifted.message);
        assert_eq!(drifted.conflicts.len(), 2, "{:?}", drifted.conflicts);

        apply(directory.path(), &route(directory.path())).unwrap();
        let doc = parse(&config_text(directory.path())).unwrap();
        for key in LEGACY_GLOBAL_LIMITS {
            assert!(
                doc.get(key).is_none(),
                "{key} 还在: {}",
                config_text(directory.path())
            );
        }
        let status = inspect(directory.path()).unwrap();
        assert!(
            status.applied && status.conflicts.is_empty(),
            "{}",
            status.message
        );
    }

    /// 请求路径上的自愈：不改路由、不碰用户的其它键，只删两个全局覆盖。
    #[test]
    fn dropping_global_limits_is_idempotent_and_keeps_the_rest_of_the_file() {
        let directory = applied_home(Some("[desktop]\nscale = 1.25\n"));
        edit(directory.path(), |doc| {
            doc["model_context_window"] = value(286000);
            doc["model_auto_compact_token_limit"] = value(228800);
        });
        assert!(drop_global_limits(directory.path()).unwrap());
        assert!(
            !drop_global_limits(directory.path()).unwrap(),
            "第二次没有可删的键"
        );
        let doc = parse(&config_text(directory.path())).unwrap();
        assert_eq!(doc["desktop"]["scale"].as_float(), Some(1.25));
        assert!(inspect(directory.path()).unwrap().applied);
    }

    /// 没有接管凭证时，清理不会碰用户自己的全局窗口设置。
    #[test]
    fn dropping_global_limits_without_a_receipt_does_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let original = "model_context_window = 286000\n";
        fs::write(directory.path().join("config.toml"), original).unwrap();
        assert!(!drop_global_limits(directory.path()).unwrap());
        assert_eq!(config_text(directory.path()), original);
    }

    /// 路由字段被外部改动：仍然报冲突（应用不能覆盖别家的路由），撤销只还原仍属于我们的
    /// 字段；用户后来改过的 provider/catalog 保留并报告，用户自己的其它键原样保留。
    #[test]
    fn external_edits_to_routing_fields_are_conflicts_and_user_edits_survive_restore() {
        let original = "model = 'user-choice'\nweb_search = 'live'\n\n[projects.'x']\ntrust_level = 'trusted'\n\n[desktop]\nscale = 1.25\n";
        let changes: [fn(&mut DocumentMut); 3] = [
            |doc| doc["model_providers"][PROVIDER]["base_url"] = value("http://127.0.0.1:43121/v1"),
            |doc| {
                doc["model_providers"][PROVIDER]["experimental_bearer_token"] = value("other-token")
            },
            |doc| doc["model_catalog_json"] = value("C:/elsewhere/models.json"),
        ];
        for change in changes {
            let directory = applied_home(Some(original));
            let edited = edit(directory.path(), change);
            let status = inspect(directory.path()).unwrap();
            assert!(!status.applied && status.conflict, "{}", status.message);
            assert!(status.restorable, "{}", status.message);
            assert!(!status.conflicts.is_empty(), "{}", status.message);
            let restored = restore(directory.path()).unwrap();
            assert!(
                !restored.applied && !restored.restorable,
                "{}",
                restored.message
            );
            assert!(
                !restored.restore_preserved.is_empty(),
                "冲突字段必须被报告为保留，而不是静默覆盖"
            );
            let text = fs::read_to_string(directory.path().join("config.toml")).unwrap();
            assert_ne!(text, edited, "撤销至少要还原仍属于我们的字段");
            let doc = parse(&text).unwrap();
            assert_eq!(doc.get("model").and_then(Item::as_str), Some("user-choice"));
            assert_eq!(doc.get("web_search").and_then(Item::as_str), Some("live"));
            assert!(
                doc.get("model_provider").is_none(),
                "untouched route selection must be restored: {text}"
            );
            assert!(
                doc.get("model_providers").is_some() || doc.get("model_catalog_json").is_some(),
                "the user-edited field must survive: {text}"
            );
            assert!(
                text.contains("trust_level = 'trusted'") && text.contains("scale = 1.25"),
                "用户自己的配置项被撤销动过: {text}"
            );
        }
    }

    /// 客户端在它自己的界面里打开联网搜索（写 `web_search = "live"`）：路由照旧可用，
    /// 只在 `conflicts` 里给出"快照写的是 disabled、现在是 live"；撤销保留用户的选择。
    #[test]
    fn a_client_web_search_switch_is_reported_and_preserved_on_restore() {
        let directory = applied_home(Some("model = 'user-choice'\n"));
        edit(directory.path(), |doc| doc["web_search"] = value("live"));
        let status = inspect(directory.path()).unwrap();
        assert!(status.applied, "{}", status.message);
        assert!(!status.conflict, "{}", status.message);
        assert!(status.restorable, "{}", status.message);
        assert_eq!(status.conflicts.len(), 1, "{:?}", status.conflicts);
        let conflict = &status.conflicts[0];
        assert_eq!(conflict.key, "web_search");
        assert_eq!(conflict.applied, "\"disabled\"");
        assert_eq!(conflict.current, "\"live\"");
        restore(directory.path()).unwrap();
        let doc =
            parse(&fs::read_to_string(directory.path().join("config.toml")).unwrap()).unwrap();
        assert_eq!(
            doc.get("web_search").and_then(Item::as_str),
            Some("live"),
            "用户后来打开联网搜索，撤销不能把它改回 disabled"
        );
    }

    /// 与接管快照完全一致的配置没有字段冲突。
    #[test]
    fn a_configuration_matching_the_snapshot_has_no_field_conflicts() {
        let directory = applied_home(Some("model = 'user-choice'\n"));
        let status = inspect(directory.path()).unwrap();
        assert!(status.applied && !status.conflict, "{}", status.message);
        assert!(status.restorable, "{}", status.message);
        assert!(status.conflicts.is_empty(), "{:?}", status.conflicts);
    }

    /// 客户端切过模型之后撤销：用户选的模型保留，路由自身的字段仍被收回。
    #[test]
    fn restore_after_a_client_model_switch_keeps_the_user_model() {
        let directory = applied_home(Some("model = 'user-choice'\n"));
        switch_client_model(directory.path(), "model-b");
        let status = restore(directory.path()).unwrap();
        let text = fs::read_to_string(directory.path().join("config.toml")).unwrap();
        assert!(text.contains("model = \"model-b\""), "{text}");
        assert!(!text.contains("local-test-token"), "{text}");
        assert!(
            status
                .restore_preserved
                .iter()
                .any(|field| field == "model"),
            "{:?}",
            status.restore_preserved
        );
        let status = inspect(directory.path()).unwrap();
        assert!(!status.applied && !status.restorable, "{}", status.message);
    }

    /// 目录文件还没生成或已被删除时，没有切换过模型的配置仍然算我们的路由。
    #[test]
    fn a_missing_catalog_keeps_an_untouched_route_applied() {
        let directory = tempfile::tempdir().unwrap();
        let mut route = route(directory.path());
        route.catalog_path = directory.path().join("missing.json");
        apply(directory.path(), &route).unwrap();
        let status = inspect(directory.path()).unwrap();
        assert!(status.applied, "{}", status.message);
        assert!(!status.conflict, "{}", status.message);
        // 客户端切换模型后无法再确认新 slug 属于本次发布。
        switch_client_model(directory.path(), "model-b");
        assert!(inspect(directory.path()).unwrap().conflict);
    }

    /// 冲突卡片会显示 `applied` / `current`：provider 表里的 bearer 令牌不得出现在里面。
    /// 「只换了令牌」仍要算冲突——比较用原值，渲染才脱敏。
    #[test]
    fn provider_conflicts_never_carry_the_gateway_token() {
        let directory = applied_home(None);
        edit(directory.path(), |doc| {
            doc["model_providers"][PROVIDER]["experimental_bearer_token"] = value("other-token")
        });
        let status = inspect(directory.path()).unwrap();
        assert!(status.conflict, "{}", status.message);
        let conflict = status
            .conflicts
            .iter()
            .find(|conflict| conflict.key == PROVIDER_KEY)
            .expect("令牌被改过就要报 provider 表冲突");
        for rendered in [&conflict.applied, &conflict.current] {
            assert!(!rendered.contains("local-test-token"), "{rendered}");
            assert!(!rendered.contains("other-token"), "{rendered}");
            assert!(rendered.contains(REDACTED), "{rendered}");
        }
        assert!(
            conflict.applied.contains("base_url"),
            "非凭据字段照旧显示: {}",
            conflict.applied
        );
    }

    /// 用户手动把路由清干净：删掉路由键与 provider 表，模型改回自己的值。
    /// `web_search` 故意留着——它也是受管字段，但不是路由键。
    fn manually_unroute(home: &Path) {
        edit(home, |doc| {
            doc.remove("model_provider");
            doc.remove("model_catalog_json");
            doc.remove("model_context_window");
            doc.remove("model_auto_compact_token_limit");
            if let Some(providers) = doc
                .get_mut("model_providers")
                .and_then(Item::as_table_like_mut)
            {
                providers.remove(PROVIDER);
            }
            doc["model"] = value("user-choice");
        });
    }

    /// 手动清干净路由、但留下我们写的 `web_search`：撤销必须把它也还回去。
    /// 以前「路由已回到原样」的短路只删收据，于是 `web_search = "disabled"` 永久留在
    /// 用户的配置里，下一次接管还会把它当成用户的原值。
    #[test]
    fn restore_returns_leftovers_even_when_the_route_already_matches_again() {
        let directory = applied_home(Some("model = 'user-choice'\nweb_search = 'live'\n"));
        manually_unroute(directory.path());
        let status = inspect(directory.path()).unwrap();
        assert!(!status.conflict, "{}", status.message);
        assert!(status.restorable, "{}", status.message);

        restore(directory.path()).unwrap();

        let doc =
            parse(&fs::read_to_string(directory.path().join("config.toml")).unwrap()).unwrap();
        assert_eq!(
            doc.get("web_search").and_then(Item::as_str),
            Some("live"),
            "受管字段里不属于路由的那一项也要还回去"
        );
        assert!(doc.get("model_providers").is_none());
    }

    /// 半还原状态下再次接管：新收据的原值基线要沿用旧收据里的受管字段，否则我们留下的
    /// `web_search = "disabled"` 会被当成用户的原值，接管前的 `live` 再也还不出来。
    #[test]
    fn applying_again_after_a_manual_revert_keeps_the_true_original() {
        let directory = applied_home(Some("model = 'user-choice'\nweb_search = 'live'\n"));
        manually_unroute(directory.path());

        apply(directory.path(), &route(directory.path())).unwrap();
        restore(directory.path()).unwrap();

        let doc =
            parse(&fs::read_to_string(directory.path().join("config.toml")).unwrap()).unwrap();
        assert_eq!(
            doc.get("web_search").and_then(Item::as_str),
            Some("live"),
            "接管前的值不能丢"
        );
        assert!(doc.get("model_providers").is_none());
    }

    /// 退出所有权只看最终收据；残留的 pending 目录不应被解析，也不应被递归删除。
    #[test]
    fn owned_route_active_ignores_a_pending_directory_when_final_is_valid() {
        let directory = applied_home(None);
        let pending = directory.path().join(PENDING);
        fs::create_dir(&pending).unwrap();
        fs::write(pending.join("unknown.txt"), "keep me").unwrap();

        assert!(
            super::owned_route_active(directory.path()).unwrap(),
            "最终收据有效时，退出必须认为路由仍归本机"
        );
        assert!(pending.is_dir(), "未知目录不能被递归删除");
        assert!(pending.join("unknown.txt").exists());
    }

    #[test]
    fn existing_takeover_with_missing_managed_provider_fields_is_upgraded() {
        let directory = applied_home(None);
        let home = directory.path();
        let path = home.join("config.toml");
        let mut doc = parse(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["model_providers"][PROVIDER]
            .as_table_like_mut()
            .unwrap()
            .remove("stream_idle_timeout_ms");
        doc["model_providers"][PROVIDER]["capabilities"]
            .as_table_like_mut()
            .unwrap()
            .remove("external_web_access");
        let downgraded = doc.to_string();
        fs::write(&path, &downgraded).unwrap();
        // 模拟旧版本写下的最终收据：applied 与旧配置一致，不含新增字段。
        let receipt_path = home.join(RECEIPT);
        let mut receipt: Receipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt.applied = downgraded;
        fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(inspect(home).unwrap().applied, "旧接管仍应被视为已生效");

        let status = apply(home, &route(home)).unwrap();
        assert!(status.applied);
        let upgraded = parse(&fs::read_to_string(&path).unwrap()).unwrap();
        let provider = &upgraded["model_providers"][PROVIDER];
        assert_eq!(
            provider["stream_idle_timeout_ms"].as_integer(),
            Some(1_800_000)
        );
        assert_eq!(
            provider["capabilities"]["external_web_access"].as_bool(),
            Some(false)
        );
        assert_eq!(
            provider["capabilities"]["remote_compaction"].as_str(),
            Some("unsupported")
        );
    }

    #[test]
    fn provider_config_declares_long_idle_timeout_and_disables_hosted_capabilities() {
        let directory = applied_home(None);
        let doc =
            parse(&fs::read_to_string(directory.path().join("config.toml")).unwrap()).unwrap();
        let provider = &doc["model_providers"][PROVIDER];
        assert_eq!(
            provider["stream_idle_timeout_ms"].as_integer(),
            Some(1_800_000)
        );
        assert_eq!(
            provider["capabilities"]["remote_compaction"].as_str(),
            Some("unsupported")
        );
        assert_eq!(
            provider["capabilities"]["external_web_access"].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn apply_and_republish_prune_orphaned_catalog_files_but_keep_unrelated_json() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let orphan = catalog_path_for(home, b"orphan-catalog");
        fs::write(&orphan, b"orphan").unwrap();
        let unrelated_json = home.join("haxsd-byok-models-notes.json");
        fs::write(&unrelated_json, b"{}").unwrap();
        let unrelated_ext = home.join(format!("haxsd-byok-models-{}.txt", "a".repeat(64)));
        fs::write(&unrelated_ext, b"{}").unwrap();

        let catalog_bytes = br#"{"models":[{"slug":"model-a"}]}"#;
        let first_catalog = catalog_path_for(home, catalog_bytes);
        let mut first = route(home);
        first.catalog_path = first_catalog.clone();
        apply_with_catalog(
            home,
            &first,
            catalog_bytes,
            &RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();
        assert!(
            !orphan.exists(),
            "apply should prune orphaned managed catalogs"
        );
        assert!(unrelated_json.exists());
        assert!(unrelated_ext.exists());
        assert!(first_catalog.exists());

        let next_bytes = br#"{"models":[{"slug":"model-a"},{"slug":"model-b"}]}"#;
        let next_catalog = catalog_path_for(home, next_bytes);
        let second = republish_catalog(home, next_bytes).unwrap();
        assert_eq!(second, next_catalog);
        assert!(next_catalog.exists());
        assert!(
            !first_catalog.exists(),
            "republish should prune previous managed catalogs"
        );
        assert!(unrelated_json.exists());
        assert!(unrelated_ext.exists());
    }

    #[test]
    fn restore_removes_managed_catalog_files_when_original_had_none() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let catalog_bytes = br#"{"models":[{"slug":"model-a"}]}"#;
        let managed_catalog = catalog_path_for(home, catalog_bytes);
        let mut r = route(home);
        r.catalog_path = managed_catalog.clone();
        apply_with_catalog(
            home,
            &r,
            catalog_bytes,
            &RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();
        assert!(managed_catalog.exists());

        restore(home).unwrap();
        assert!(
            !managed_catalog.exists(),
            "restore must remove managed catalogs no longer referenced"
        );
        assert!(
            home.join("models.json").exists(),
            "unrelated JSON files must survive restore"
        );
    }

    #[test]
    fn catalog_cleanup_keeps_relative_current_catalog_and_ignores_uppercase_hex() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let current_name = format!("haxsd-byok-models-{}.json", "a".repeat(64));
        let current = home.join(&current_name);
        fs::write(&current, b"current").unwrap();
        let orphan_name = format!("haxsd-byok-models-{}.json", "0".repeat(64));
        let orphan = home.join(&orphan_name);
        fs::write(&orphan, b"orphan").unwrap();
        let uppercase = home.join(format!("haxsd-byok-models-{}.json", "A".repeat(64)));
        fs::write(&uppercase, b"uppercase").unwrap();

        prune_stale_catalogs(home, Some(Path::new(&current_name)));
        assert!(
            current.exists(),
            "relative keep path must protect the current catalog"
        );
        assert!(!orphan.exists(), "managed orphan catalogs are removed");
        assert!(
            uppercase.exists(),
            "uppercase hex names are not produced by catalog_path_for"
        );

        #[cfg(windows)]
        {
            prune_stale_catalogs(home, Some(Path::new(&current_name.to_uppercase())));
            assert!(
                current.exists(),
                "case-variant keep path must protect the current catalog on Windows"
            );
        }
    }
}
