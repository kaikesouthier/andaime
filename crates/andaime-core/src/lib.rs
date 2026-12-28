//! Andaime's shared vocabulary. Plain data types, no I/O: the provider client, the tools, the
//! worker protocol and (later) the agents all speak in these terms.
//!
//! - [`chat`]: what goes to a model ([`ChatRequest`]), what streams back ([`StreamEvent`]), and
//!   whom the tokens it used are booked to ([`UsageRole`]).
//! - [`failure`]: which lines of a command's output say that something failed.
//! - [`glob`]: which square brackets in a glob are part of a file's name.
//! - [`mask`]: taking a secret out of a stream of bytes ([`Mask`]).
//! - [`picture`]: the pictures a tool's result can carry ([`Picture`]).
//! - [`tool`]: what a tool declares ([`ToolSpec`]) and what it returns ([`ToolOutput`]).

pub mod chat;
pub mod failure;
pub mod glob;
pub mod mask;
pub mod picture;
pub mod tool;

pub use chat::{
    ChatMessage, ChatRequest, ContentPart, FinishReason, StreamEvent, ToolCall, ToolChoice, Usage, UsageRole,
};
pub use mask::Mask;
pub use picture::{MAX_PICTURE_BYTES, MAX_PICTURES, Picture};
pub use tool::{LEFT_RUNNING, ToolOutput, ToolSpec};
