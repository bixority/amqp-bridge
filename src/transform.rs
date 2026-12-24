use lapin::BasicProperties;
use std::error::Error;
use std::future::{Future, ready};

/// A message on its way from the source queue to the target exchange.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub data: Vec<u8>,
    pub properties: BasicProperties,
}

/// Any error; `?` converts to it.
pub type TransformError = Box<dyn Error + Send + Sync>;

/// Changes messages before they are published.
///
/// Write the method as `async fn transform(&self, message: Message) -> ...`.
pub trait MessageTransformer: Sync {
    /// Returns the message to publish. With a `prefetch` above 1 it is called
    /// for several messages at the same time.
    ///
    /// # Errors
    /// After an error the message goes back to the source queue and is tried
    /// again a second later.
    fn transform(
        &self,
        message: Message,
    ) -> impl Future<Output = Result<Message, TransformError>> + Send;
}

/// Publishes every message as it was received.
#[derive(Debug, Clone, Copy)]
pub struct PassThrough;

impl MessageTransformer for PassThrough {
    fn transform(
        &self,
        message: Message,
    ) -> impl Future<Output = Result<Message, TransformError>> + Send {
        ready(Ok(message))
    }
}
