mod accounts;
mod claude_code;
mod claude_web;
mod config;
/// In-process control channel for the embedded native window.
pub mod desktop;
mod dispatch;
mod error;
mod health;
mod misc;
mod state;
/// Account management shared by every leaf
pub use accounts::{
    accounts_value, api_delete_account, api_get_accounts, api_patch_account, api_post_account,
};
pub use claude_code::{api_claude_code, api_claude_code_count_tokens};
/// Message handling endpoints for creating and managing chat conversations
pub use claude_web::api_claude_web;
/// Configuration related endpoints for retrieving and updating Clewdr settings
pub use config::{api_get_config, api_post_config};
/// Provider dispatch for the OpenAI chat endpoint
pub use dispatch::api_oai_chat;
pub use error::ApiError;
/// Liveness plus per-leaf readiness, public and secret-free
pub use health::api_health;
/// Miscellaneous endpoints for authentication, cookies, and version information
pub use misc::{
    api_auth, api_delete_cookie, api_get_code_models, api_get_cookies, api_get_models,
    api_post_cookie, api_version,
};
pub use state::{api_get_state, api_leaf_enabled, api_leaf_kill};
// merged above
