//! TUI crate: terminal user interface built on `ratatui` + `crossterm`.
//!
//! Provides a chat-like interface for the agent:
//! - Chat history with visually distinct blocks (user, agent, command, error).
//! - Input field for typing messages.
//! - Confirmation dialog for command approval ([a]pprove / [d]eny).
//! - Status bar showing target, confirm mode, and current state.
//! - Scrollable history.

pub mod app;
/// Audit event collection into the local journal (#698).
pub mod audit;
/// Read-only audit-journal viewer and export helpers (#700).
pub mod audit_view;
pub mod chat_password;
pub mod confirmer;
pub mod db_exec;
pub mod event;
/// File panels (Ctrl+G): two-pane browsing of local and SSH filesystems.
pub mod file_panels;
/// Editor of one file, opened from the file panels (F4).
pub mod file_editor;
/// Viewer of one file, opened from the file panels (F3).
pub mod file_viewer;
/// Tracing layer that mirrors WARN/ERROR log records into the chat.
pub mod log_layer;
pub mod ops;
pub mod path_picker;
/// Runbooks for replay, listed from the local export folder (#668).
pub mod runbook_picker;
pub mod runner;
pub mod side_panel;
pub mod slash;
pub mod terminal;
pub mod ui;

// Re-export key types.
pub use app::{App, AppMode};
pub use confirmer::TuiConfirmer;
pub use event::TuiEvent;
pub use log_layer::{chat_log_layer, ChatLogLayer};
pub use runner::{run, TuiConfig};
pub use terminal::{key_to_bytes, TerminalModel};
pub use filar_core::ChatBlock;
pub use ui::Theme;
