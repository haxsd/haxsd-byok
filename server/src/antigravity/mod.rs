//! Antigravity CloudCode 目录与角色注入。
//!
//! 本模块只处理确定性的 JSON 变换：把宿主模型投影成 Antigravity 模型目录条目，
//! 并写入 `orchestrator-model-roles` 角色开关。它不监听端口、不读配置、不调用上游；
//! 请求转发与接管配置属于后续阶段。
//!
//! 协议依据见记录仓库 `haxsd-byok/docs/reverse/antigravity/`。所有字段语义都按
//! 静态证据标注；没有证据的假设在代码处写明，不把猜测写成结论。

mod catalog;
mod gateway;
mod host;
mod model;
mod request;
mod response;
mod roles;
mod service;
mod settings;
mod slots;
mod source;
mod takeover;
mod upstream;
mod wire;

pub use catalog::inject_models;
pub use gateway::{AntigravityGateway, DEFAULT_PORT};
pub use model::{AntigravityModel, ThinkingLevels};
pub use roles::{inject_ai_code_config, inject_experiments, role_keys, Role};
pub use service::{AntigravityModelStatus, AntigravityService, AntigravityStatus};
pub use settings::AntigravitySettings;
pub use slots::{slot_name, used_slots, SlotAllocator};
pub use source::{AntigravityBinding, AntigravityCatalog};
pub use takeover::TakeoverStatus;
