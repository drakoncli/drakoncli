//! Adaptive agent runtime.
//!
//! The loop is deliberately *not* a plan-then-execute pipeline. Each turn the
//! model sees the conversation plus tool results and decides what to do next:
//! explore, plan, edit, verify, delegate, or stop. The runtime's job is to bound
//! that freedom — step limits, token budgets, loop detection and cancellation —
//! not to script it.

pub mod budget;
pub mod context;
pub mod events;
pub mod loop_guard;
pub mod runtime;
pub mod state;

pub use budget::TokenBudget;
pub use context::{ContextManager, PromptContext};
pub use events::{AgentEvent, ToolStatus};
pub use loop_guard::LoopGuard;
pub use runtime::{Agent, AgentConfig, AgentOutcome, TaskRequest};
pub use state::{TaskState, TaskStatus, ToolRecord};
