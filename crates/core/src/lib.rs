//! Open Max core: a deliberately small, high-performance agent harness.
//! Talks to any OpenAI-compatible endpoint. UI-free; frontends consume a
//! single event channel.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod agent;
mod batch;
pub mod chatgpt;
pub mod client;
mod compaction;
pub mod config;
pub mod doctor;
pub mod execution;
pub mod hooks;
pub mod memory;
mod notes;
pub mod permissions;
pub mod prompt;
pub mod providers;
pub mod recall;
mod refreeze;
pub mod registry;
pub mod sessions;
pub mod shell;
pub mod skills;
pub mod spec;
pub mod state;
mod stream;
pub mod templates;
pub mod text;
pub mod tools;
mod transcript;
pub mod trust;
pub mod types;
pub mod util;
pub(crate) mod worker;

pub use compaction::{is_compaction_digest, is_obs_prune_stub, refused_for_length};

pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod bug_properties_internal;
#[cfg(test)]
mod bug_props_wire_compaction;
#[cfg(test)]
mod bug_props_tools_exec_gates;
#[cfg(test)]
mod bug_props_sessions_ext_notes;
#[cfg(test)]
mod formal_invariants_proofs;
