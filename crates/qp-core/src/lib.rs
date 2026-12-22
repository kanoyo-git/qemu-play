pub mod config;
pub mod i18n;
pub mod keymap;
pub mod macro_model;
pub mod models;
pub mod paths;

use thiserror::Error;

pub const APP_ID: &str = "io.github.qemuplay.QemuPlay";
pub const APP_NAME: &str = "QemuPlay";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(#[from] config::ConfigError),
    #[error("keymap error: {0}")]
    Keymap(#[from] keymap::KeymapError),
    #[error("macro error: {0}")]
    Macro(#[from] macro_model::MacroError),
    #[error("path error: {0}")]
    Path(#[from] paths::PathError),
    #[error("invalid identifier: {0}")]
    InvalidId(String),
    #[error("invalid location: {0}")]
    InvalidLocation(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
