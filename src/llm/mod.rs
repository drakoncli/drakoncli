//! Model gateway: a unified, provider-agnostic interface to LLM backends.
//!
//! The gateway normalizes the differences between OpenAI, Anthropic, Gemini and
//! Ollama wire protocols behind a single [`Provider`] trait. The agent runtime
//! only ever sees [`Message`], [`ToolSpec`] and [`StreamEvent`], so swapping
//! providers never touches agent logic.

pub mod client;
pub mod error;
pub mod gateway;
pub mod providers;
pub mod registry;
pub mod retry;
pub mod types;

pub use client::{Provider, StreamEvent, TurnRequest};
pub use error::GatewayError;
pub use gateway::{Gateway, GatewayEvent};
pub use registry::{Registry, Target};
pub use types::{Content, Message, Role, StopReason, ToolCall, ToolResult, ToolSpec, Usage};
