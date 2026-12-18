use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum BuzzError {
    #[error("Buzz is not configured: {0}")]
    Config(String),
    #[error("invalid Buzz identity: {0}")]
    Identity(String),
    #[error("invalid Buzz message: {0}")]
    Invalid(String),
    #[error("Buzz channel '{0}' was not found")]
    ChannelNotFound(String),
    #[error("channel '{0}' is not enabled for sending")]
    ReadOnlyChannel(String),
    #[error("Buzz message is too long ({chars} chars, max {max})")]
    MessageTooLong { chars: usize, max: usize },
    #[error("Buzz rate limit exceeded")]
    RateLimited,
    #[error("could not connect to Buzz relay: {0}")]
    Network(String),
    #[error("Buzz relay rejected the request: {0}")]
    Protocol(String),
    #[error("Buzz relay authentication failed: {0}")]
    Auth(String),
    #[error("Buzz relay rejected the event: {0}")]
    Rejected(String),
    #[error("Buzz relay did not confirm the event before the timeout")]
    ConfirmationTimeout,
    #[error("timed out waiting for Buzz relay")]
    Timeout,
    #[error("Buzz persistence error: {0}")]
    Store(String),
}
