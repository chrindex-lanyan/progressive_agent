//! Progressive Agent core and plugin protocol.

pub(crate) mod blackboard;
pub mod budget;
pub mod bundle;
pub mod clients;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context;
pub mod context_policy;
pub mod core;
mod document_uploads;
pub mod exports;
mod failure_reminder;
mod goal;
pub mod harness_settings;
mod history_access;
pub mod host;
mod image_uploads;
pub mod images;
pub mod ingress_settings;
pub mod instructions;
pub mod jobs;
pub mod journal;
pub mod kb;
mod kb_export;
pub mod permission;
pub mod plan;
pub mod plugin_registry;
pub mod plugin_supervisor;
pub mod progress;
pub(crate) mod projection;
pub mod prompts;
pub mod provider_settings;
pub mod providers;
mod recall;
pub mod remote_ssh;
pub(crate) mod remote_ssh_records;
pub(crate) mod root_images;
mod root_instructions;
pub mod runtime;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
#[path = "tools/backend/workspace_sandbox/launch_fds.rs"]
mod sandbox_launch_fds;
mod settings_file;
pub mod skills;
pub mod storage;
mod task_validation;
pub mod team;
pub mod team_dispatch;
pub mod tools;
mod web_read;
pub mod wire;
#[doc(hidden)]
pub mod workbench_worker;
pub(crate) mod workspace_files;
mod workspace_gate;
mod workspace_roots;
pub mod workspace_settings;
#[cfg(unix)]
#[doc(hidden)]
pub mod workspaces;
