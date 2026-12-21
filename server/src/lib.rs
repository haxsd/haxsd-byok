//! Server library root; exposes the application, API, runtime, persistence, and integration layers.
pub mod anthropic;
pub mod antigravity_executor;
pub mod api;
pub mod app;
pub mod claude_client;
pub mod codex;
pub mod config;
pub mod control;
pub mod cursor;
pub mod devin;
pub mod diagnostics;
pub mod error;
pub mod instance;
pub mod local_app;
pub mod model;
pub mod network;
pub mod plugin;
pub mod provider;
pub mod run;
pub mod search;
pub mod store;
pub(crate) mod upstream;

pub use app::App;
pub use config::Config;
pub use error::{Error, Result};
