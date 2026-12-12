//! FreeOrbit host library.
//!
//! The binary is a thin CLI over this crate; tests drive the same functions the CLI does.

pub mod agent_host;
pub mod budget;
pub mod cli;
pub mod exec_log;
pub mod kernel_host;
pub mod llm;
pub mod reaper;
pub mod sessions;
pub mod skills;
pub mod tasks;
pub mod workspace;
