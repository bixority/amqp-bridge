use crate::conf::Config;
use crate::transform::{Message, MessageTransformer, TransformError};
use futures_util::{StreamExt, TryStreamExt};
use lapin::message::Delivery;
use lapin::options::{
    BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicNackOptions,
    BasicPublishOptions, BasicQosOptions, ConfirmSelectOptions,
};
use lapin::types::FieldTable;
use lapin::uri::AMQPUri;
use lapin::{Channel, Confirmation, Connection, ConnectionProperties, ConnectionStatus, Consumer};
use std::future::ready;
use std::io;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{Level, enabled, error, info, warn};

const CONSUMER_TAG: &str = "bridge_consumer";
/// A broker can accept a connection and then never answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the source broker may take to accept messages back.
const GIVE_BACK_LIMIT: Duration = Duration::from_secs(5);
/// How long a message that the target did not take waits before it goes back.
const RETRY_DELAY: Duration = Duration::from_secs(1);

type Result<T> = std::result::Result<T, Failure>;

/// Why messages stopped, or why one message was not forwarded. Only for the log.
#[derive(Error, Debug)]
pub(crate) enum Failure {
    #[error("Cannot connect to the {broker} broker: {source}")]
    Connect {
        broker: &'static str,
        source: lapin::Error,
    },
    #[error("{context}: {source}")]
    Amqp {
        context: &'static str,
        source: lapin::Error,
    },
    #[error("The source broker ended the consumer")]
    ConsumerEnded,
    #[error("The connection to the target broker is lost")]
    TargetLost,
    #[error("The target broker did not take the message: {0}")]
    Refused(String),
    #[error("Message transformation failed: {0}")]
    Transform(TransformError),
}

impl Failure {
    fn amqp(context: &'static str) -> impl FnOnce(lapin::Error) -> Self {
        move |source| Self::Amqp { context, source }
    }
}

/// Tells whether messages can flow, and wakes the watchers only on a change.
pub(crate) fn set_ready(ready: &watch::Sender<bool>, value: bool) {
    ready.send_if_modified(|ready| std::mem::replace(ready, value) != value);
}

/// Connects to both brokers and forwards messages until something fails, or
/// until `stop` turns true and the messages in flight are settled.
pub(crate) async fn run(
    config: &Config,
    ready: &watch::Sender<bool>,
    transformer: &impl MessageTransformer,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let [(_source_connection, source), (target_connection, target)] = tokio::select! {
        channels = open(config) => channels?,
        _ = stop.wait_for(|stop| *stop) => return Ok(()),
    };
    let mut consumer = source
        .basic_consume(
            config.source_queue.clone(),
            CONSUMER_TAG.into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .map_err(Failure::amqp("Cannot consume from the source queue"))?;

    info!(
        event = "consumer_started",
        "Connected, waiting for messages"
    );
    set_ready(ready, true);

    let bridge = Bridge {
        source: &source,
        target: &target,
        config,
        ready,
        transformer,
    };
    let result = tokio::select! {
        biased;
        result = bridge.forward_all(&mut consumer, stop) => result,
        failure = watch_target(target_connection.status(), ready) => Err(failure),
    };

    // Give back what is not acknowledged before the connection closes: a quorum
    // queue counts a lost connection as a failed delivery, and drops the message
    // the 21st time.
    let _ = timeout(GIVE_BACK_LIMIT, async {
        bridge.stop_consuming().await;
        source.basic_nack(0, requeue(true)).await
    })
    .await;
    result
}

/// Opens the channel to receive from and the channel to publish to.
async fn open(config: &Config) -> Result<[(Connection, Channel); 2]> {
    let source = connect(&config.source_dsn, "source").await?;
    let target = connect(&config.target_dsn, "target").await?;
    source
        .1
        .basic_qos(config.prefetch.get(), BasicQosOptions::default())
        .await
        .map_err(Failure::amqp("Cannot set the prefetch"))?;
    // Without this the target confirms nothing, and a publish counts as done
    // as soon as it is written to the socket.
    target
        .1
        .confirm_select(ConfirmSelectOptions::default())
        .await
        .map_err(Failure::amqp("Cannot enable publisher confirms"))?;
    Ok([source, target])
}

async fn connect(uri: &AMQPUri, broker: &'static str) -> Result<(Connection, Channel)> {
    // Not more than the host: if special characters in the password are not
    // escaped, parts of it can end up in every other part of the DSN.
    info!(
        event = "connecting",
        broker,
        host = uri.authority.host,
        "Connecting"
    );
    let properties = ConnectionProperties::default().with_connection_name("amqp-bridge".into());
    timeout(CONNECT_TIMEOUT, async {
        let connection = Connection::connect_uri(uri.clone(), properties).await?;
        let channel = connection.create_channel().await?;
        Ok((connection, channel))
    })
    .await
    .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
    .map_err(|source| Failure::Connect { broker, source })
}

/// Returns when the target connection is lost, which nothing else notices while
/// no message arrives. Meanwhile it reports when the target takes no messages.
async fn watch_target(target: &ConnectionStatus, ready: &watch::Sender<bool>) -> Failure {
    let mut blocked = false;
    while target.connected() {
        if target.blocked() != blocked {
            blocked = !blocked;
            warn!(
                event = "target_blocked",
                blocked, "The target broker changed its flow control"
            );
            set_ready(ready, !blocked);
        }
        sleep(Duration::from_secs(1)).await;
    }
    Failure::TargetLost
}

fn requeue(multiple: bool) -> BasicNackOptions {
    BasicNackOptions {
        multiple,
        requeue: true,
    }
}

/// Two open channels and what is needed to forward messages between them.
struct Bridge<'a, T> {
    source: &'a Channel,
    target: &'a Channel,
    config: &'a Config,
    ready: &'a watch::Sender<bool>,
    transformer: &'a T,
}

impl<T: MessageTransformer> Bridge<'_, T> {
    /// Forwards up to `prefetch` messages at the same time, until `stop` turns true.
    async fn forward_all(
        &self,
        consumer: &mut Consumer,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let stopping = stop.clone();
        consumer
            .take_until(async {
                let _ = stop.wait_for(|stop| *stop).await;
                self.stop_consuming().await;
            })
            .map(|delivery| async {
                let delivery = delivery.map_err(Failure::amqp("The source consumer failed"))?;
                // The stream ends only when it is polled, and that is after a message
                // is finished if `prefetch` of them are on their way.
                if *stopping.borrow() {
                    return Ok(());
                }
                self.forward(delivery).await
            })
            .buffer_unordered(self.config.prefetch.get().into())
            .try_for_each(|()| ready(Ok(())))
            .await?;
        if *stopping.borrow() {
            Ok(())
        } else {
            Err(Failure::ConsumerEnded)
        }
    }

    /// Returns when the source sends no more messages. Before that, every message
    /// put back comes again at once.
    async fn stop_consuming(&self) {
        let options = BasicCancelOptions::default();
        let _ = self.source.basic_cancel(CONSUMER_TAG.into(), options).await;
    }

    /// Acknowledges a message once the target has it, or puts it back. Fails only
    /// when no other message can be forwarded either.
    async fn forward(&self, delivery: Delivery) -> Result<()> {
        let Delivery {
            data,
            properties,
            delivery_tag,
            ..
        } = delivery;
        log_received(&data, delivery_tag);

        match self.publish(Message { data, properties }).await {
            Ok(()) => {
                self.source
                    .basic_ack(delivery_tag, BasicAckOptions::default())
                    .await
                    .map_err(Failure::amqp("Cannot acknowledge a message"))?;
                info!(
                    event = "message_published",
                    delivery_tag, "Successfully published message"
                );
                set_ready(self.ready, true);
                Ok(())
            }
            // The target closes the channel for some errors, for example when the
            // exchange does not exist.
            Err(failure) if !self.target.status().connected() => Err(failure),
            Err(failure) => {
                error!(
                    event = "message_failed",
                    delivery_tag,
                    error = %failure,
                    "Failed to forward message, putting it back"
                );
                set_ready(self.ready, false);
                sleep(RETRY_DELAY).await;
                self.source
                    .basic_nack(delivery_tag, requeue(false))
                    .await
                    .map_err(Failure::amqp("Cannot put a message back"))
            }
        }
    }

    /// Returns when the target broker has taken responsibility for the message.
    async fn publish(&self, message: Message) -> Result<()> {
        let message = self
            .transformer
            .transform(message)
            .await
            .map_err(Failure::Transform)?;
        let confirmation = self
            .target
            .basic_publish(
                self.config.target_exchange.clone(),
                self.config.target_routing_key.clone(),
                // Without `mandatory` the broker drops a message that matches no
                // queue, and still confirms it.
                BasicPublishOptions {
                    mandatory: true,
                    ..BasicPublishOptions::default()
                },
                &message.data,
                message.properties,
            )
            .await
            .map_err(Failure::amqp("Cannot publish"))?
            .await
            .map_err(Failure::amqp("No confirmation from the target"))?;
        match confirmation {
            Confirmation::Ack(None) => Ok(()),
            Confirmation::Ack(Some(returned)) => {
                Err(Failure::Refused(returned.reply_text.to_string()))
            }
            Confirmation::Nack(_) | Confirmation::NotRequested => {
                Err(Failure::Refused("not confirmed".to_owned()))
            }
        }
    }
}

fn log_received(data: &[u8], delivery_tag: u64) {
    // Checking a large body for UTF-8 is not free.
    if !enabled!(Level::INFO) {
        return;
    }
    let text = std::str::from_utf8(data).ok();
    let (preview, dots) = text.map_or(("<binary data>", ""), preview);
    info!(
        event = "message_received",
        message_size = data.len(),
        delivery_tag,
        content_type = if text.is_some() { "text" } else { "binary" },
        preview = %format_args!("{preview}{dots}"),
        "Received message"
    );
}

/// The first 200 bytes, or less to not cut a character, and dots if that is not all.
fn preview(text: &str) -> (&str, &'static str) {
    let start = &text[..text.floor_char_boundary(200)];
    (start, if start.len() < text.len() { "..." } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_the_start_of_the_text() {
        assert_eq!(preview("hello"), ("hello", ""));
        let exact = "a".repeat(200);
        assert_eq!(preview(&exact), (&*exact, ""));
        assert_eq!(preview(&"a".repeat(201)), (&*exact, "..."));
    }

    #[test]
    fn preview_does_not_cut_a_character() {
        let text = format!("{}é", "a".repeat(199));
        assert_eq!(preview(&text), (&*"a".repeat(199), "..."));
    }
}
