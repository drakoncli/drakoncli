//! DRAKON: an autonomous, extensible coding agent for the terminal.
//!
//! The crate is organised as a set of narrow subsystems with explicit
//! boundaries:
//!
//! * [`config`] — typed configuration and workspace resolution
//! * [`llm`] — the model gateway: providers, streaming, retry, fallback
//! * [`tools`] — the tool runtime: typed tools, dispatch, output accounting
//! * [`security`] — workspace boundaries, permissions, approvals, audit log
//! * [`agent`] — the adaptive loop, context budgeting, loop detection
//! * [`memory`] — persistent SQLite + FTS5 project memory
//! * [`orchestration`] — bounded multi-agent delegation
//! * [`extensions`] — `AGENTS.md`, skills, hooks and MCP servers
//!
//! Everything here is usable as a library: the binary in `src/main.rs` is a thin
//! shell over [`commands`].

pub mod agent;
pub mod cli;
pub mod commands;
pub mod config;
pub mod error;
pub mod extensions;
pub mod llm;
pub mod memory;
pub mod orchestration;
pub mod paths;
pub mod security;
pub mod tools;
pub mod tui;
