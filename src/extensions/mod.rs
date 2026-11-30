//! Extension points: project instructions, skills, hooks and MCP servers.
//!
//! These are all *real* mechanisms, not placeholders:
//!
//! * [`skills`] discovers `SKILL.md` files and exposes them to the model as
//!   loadable instruction packs.
//! * [`hooks`] runs configured commands around tool execution, with the same
//!   permission checks as any other shell command.
//! * [`mcp`] connects to Model Context Protocol servers over stdio and registers
//!   their tools into the tool registry.
//!
//! Project instructions (`AGENTS.md`, `DRAKON.md`) are loaded by the agent's
//! prompt builder — see [`crate::agent::context`].

pub mod hooks;
pub mod mcp;
pub mod skills;

pub use hooks::{HookDecision, HookEngine, HookOutcome};
pub use mcp::{McpClient, McpServerConfig, McpTool};
pub use skills::{Skill, SkillIndex};
