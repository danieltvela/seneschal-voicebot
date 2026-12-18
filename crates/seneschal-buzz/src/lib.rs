//! Buzz (Nostr NIP-29/NIP-42) integration for Seneschal.
//!
//! The crate owns the wire protocol and the two user-facing paths:
//! - [`BuzzSendTool`]: explicit voice/concierge request to publish a message.
//! - [`InboundPump`]: subscribed channels feed validated, directed messages
//!   from allowed senders into the concierge as external tasks.
//!
//! Buzz-specific conventions live here; the rest of Seneschal only sees
//! `send_message` and `BuzzTaskRequest`.

pub mod error;
pub mod event;
pub mod inbound;
pub mod service;
pub mod tool;
mod transport;

pub use error::BuzzError;
pub use event::{DirectedReason, InboundMessage};
pub use inbound::{BuzzStore, BuzzTaskRequest, BuzzTaskSink, InboundPump};
pub use service::{BuzzService, SentMessage};
pub use tool::BuzzSendTool;

#[cfg(test)]
mod tests;
