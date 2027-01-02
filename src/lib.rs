//! Progressive Agent core and plugin protocol.

pub(crate) mod blackboard;
pub mod budget;
pub mod clients;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context;
pub mod context_policy;
pub mod core;
pub mod exports;
pub mod harness_settings;
mod history_access;
pub mod host;
mod image_uploads;
pub mod images;
pub mod ingress_settings;
pub mod instructions;
pub mod jobs;
pub mod journal;
pub(crate) mod local_terminal;
pub mod mcp;
mod network;
pub(crate) mod office_inspect;
pub mod permission;
pub mod plan;
#[doc(hidden)]
pub mod platform;
pub mod plugin_registry;
pub mod plugin_supervisor;
mod priority_stream;
pub(crate) mod projection;
pub mod prompts;
pub mod provider_settings;
pub mod providers;
mod recall;
pub mod runtime;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
#[path = "tools/backend/workspace_sandbox/launch_fds.rs"]
mod sandbox_launch_fds;
mod settings_file;
pub mod skills;
pub mod storage;
pub(crate) use storage::workspace_note;
mod task_validation;
pub mod team;
mod tool_receipts;
pub mod tools;
mod web_read;
pub mod wire;
#[doc(hidden)]
pub mod workbench_worker;
pub mod workspace_backend;
pub(crate) mod workspace_files;
mod workspace_gate;
pub mod workspace_settings;
#[cfg(any(target_os = "linux", windows))]
#[doc(hidden)]
pub mod workspaces;
