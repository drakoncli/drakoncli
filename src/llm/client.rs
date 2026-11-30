//! The provider contract and streaming event vocabulary.

use futures_util::stream::BoxStream;

use super::{
    error::GatewayError,
    types::{Message, StopReason, ToolCall, ToolSpec, Usage},
};

/// A fully-assembled model turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub stop_reason: Option<StopReason>,
    pub usage: Option<Usage>,
}

impl Completion {
    /// Whether the model asked for tools rather than answering.
    pub fn wants_tools(&self) -> bool {
        !self.tool_calls.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.tool_calls.is_empty()
    }
}

/// Incremental stream events, emitted in order as the provider streams a turn.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A chunk of assistant-visible text.
    TextDelta(String),
    /// A tool call has been fully parsed and is ready for execution.
    ToolCall(ToolCall),
    /// The turn finished. Always the last event on a successful stream.
    Done(Completion),
}

/// Request parameters for a single model turn.
#[derive(Debug, Clone)]
pub struct TurnRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub temperature: f32,
    pub max_output_tokens: u32,
}

impl<'a> TurnRequest<'a> {
    pub fn new(model: &'a str, messages: &'a [Message]) -> Self {
        Self {
            model,
            messages,
            tools: &[],
            temperature: 0.2,
            max_output_tokens: 4096,
        }
    }

    pub fn with_tools(mut self, tools: &'a [ToolSpec]) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_sampling(mut self, temperature: f32, max_output_tokens: u32) -> Self {
        self.temperature = temperature;
        self.max_output_tokens = max_output_tokens;
        self
    }
}

/// What a provider can actually do. Never assumed: adapters report the truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub streaming: bool,
    pub tool_calls: bool,
    pub usage: bool,
}

/// A model backend.
///
/// Implementations are stateless with respect to conversation history: every
/// call receives the full message list, which keeps retries and provider
/// fallback simple and side-effect free.
pub trait Provider: Send + Sync + std::fmt::Debug {
    /// Configured provider name (config key, not vendor name).
    fn name(&self) -> &str;

    /// Wire protocol family, for diagnostics.
    fn kind(&self) -> &str;

    fn capabilities(&self) -> Capabilities;

    /// Execute a turn and stream incremental events.
    fn stream<'a>(
        &'a self,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, GatewayError>>;

    /// Models the provider knows about, from configuration or discovery.
    fn known_models(&self) -> Vec<String>;

    /// Whether this provider can currently be reached with credentials.
    fn has_credentials(&self) -> bool;
}

/// Blanket implementation so `Arc<dyn Provider>` can be stored in registries
/// and used interchangeably with concrete providers.
impl<T: Provider + ?Sized> Provider for std::sync::Arc<T> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn kind(&self) -> &str {
        (**self).kind()
    }
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn stream<'a>(
        &'a self,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, GatewayError>> {
        (**self).stream(request)
    }
    fn known_models(&self) -> Vec<String> {
        (**self).known_models()
    }
    fn has_credentials(&self) -> bool {
        (**self).has_credentials()
    }
}
