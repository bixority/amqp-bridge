use crate::conf::Config;
use crate::transform::{Message, MessageTransformer};
use futures_util::{StreamExt, TryStreamExt};
use lapin::message::Delivery;
use lapin::options::{
    BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicNackOptions,
    BasicPublishOptions, BasicQosOptions, ConfirmSelectOptions,
};
use lapin::types::FieldTable;
use lapin::uri::AMQPUri;
use lapin::{Channel, Confirmation, Connection, ConnectionProperties, ConnectionStatus, Consumer};
use std::fmt::Display;
use std::io;
use std::pin::pin;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{Level, enabled, error, info, warn};

const CONSUMER_TAG: &str = "bridge_consumer";
/// A broker can accept a connection and then never answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long messages on their way may take to finish after `stop`. Shorter than the
/// limit for the whole shutdown, so that there is time to give messages back.
const FINISH_LIMIT: Duration = Duration::from_secs(4);
/// How long the source broker may take to accept messages back.
const GIVE_BACK_LIMIT: Duration = Duration::from_secs(5);
/// When a target that has not answered counts as one that takes no messages.
const SLOW_TARGET: Duration = Duration::from_secs(5);
/// How long a message that the target did not take waits before it goes back.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The code for closing a connection without a complaint.
const REPLY_SUCCESS: u16 = 200;

const PUT_BACK: BasicNackOptions = BasicNackOptions {
    multiple: false,
    requeue: true,
};

const UNPOISONED: &str = "nothing panics while it holds the lock";

/// Why messages stopped, or why one message was not forwarded. Only for the log.
type Failure = String;
type Result<T> = std::result::Result<T, Failure>;

fn because<E: Display>(context: &str) -> impl Fn(E) -> Failure {
    move |error| format!("{context}: {error}")
}

/// Tells whether messages can flow, and wakes the watchers only on a change.
pub(crate) fn set_ready(ready: &watch::Sender<bool>, value: bool) {
    ready.send_if_modified(|ready| std::mem::replace(ready, value) != value);
}

/// Connects to both brokers and forwards messages until something fails, or until
/// `stop` turns true and the messages on their way are settled.
pub(crate) async fn run(
    config: &Config,
    ready: &watch::Sender<bool>,
    transformer: &impl MessageTransformer,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let (source, target) = tokio::select! {
        connections = open(config) => connections?,
        _ = stop.wait_for(|stop| *stop) => return Ok(()),
    };
    // Each message on its way needs an own channel to the target.
    let channel_max = target.configuration().channel_max();
    let prefetch = config.prefetch.get().min(channel_max);
    source
        .basic_qos(prefetch, BasicQosOptions::default())
        .await
        .map_err(because("Cannot set the prefetch"))?;
    let consumer = source
        .basic_consume(
            config.source_queue.clone(),
            CONSUMER_TAG.into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .map_err(because("Cannot consume from the source queue"))?;

    info!(
        event = "consumer_started",
        prefetch, "Connected, waiting for messages"
    );
    set_ready(ready, true);

    let bridge = Bridge {
        source: &source,
        target: &target,
        idle: Mutex::default(),
        config,
        ready,
        transformer,
    };
    let result = tokio::select! {
        biased;
        result = bridge.forward_all(consumer, prefetch, stop.clone()) => result,
        failure = watch_target(target.status(), ready) => Err(failure),
        () = async {
            let _ = stop.wait_for(|stop| *stop).await;
            sleep(FINISH_LIMIT).await;
        } => Ok(()),
    };

    // Give back what is not acknowledged before the connection closes: a quorum
    // queue counts a lost connection as a failed delivery, and drops the message
    // the 21st time. The consumer goes first, or it would get them again.
    let _ = timeout(GIVE_BACK_LIMIT, async {
        let options = BasicCancelOptions::default();
        let _ = source.basic_cancel(CONSUMER_TAG.into(), options).await;
        let all = BasicNackOptions {
            multiple: true,
            ..PUT_BACK
        };
        source.basic_nack(0, all).await
    })
    .await;
    result
}

/// Opens the channel to receive from, and the connection to publish to.
async fn open(config: &Config) -> Result<(Channel, Connection)> {
    let source = connect(&config.source_dsn, "source").await?;
    let target = connect(&config.target_dsn, "target").await?;
    // The channel keeps its connection open.
    let source = source
        .create_channel()
        .await
        .map_err(because("Cannot open a channel to the source broker"))?;
    Ok((source, target))
}

async fn connect(uri: &AMQPUri, broker: &str) -> Result<Connection> {
    // Not more than the host: if special characters in the password are not
    // escaped, parts of it can end up in every other part of the DSN.
    info!(
        event = "connecting",
        broker,
        host = uri.authority.host,
        "Connecting"
    );
    let properties = ConnectionProperties::default().with_connection_name("amqp-bridge".into());
    timeout(
        CONNECT_TIMEOUT,
        Connection::connect_uri(uri.clone(), properties),
    )
    .await
    .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
    .map_err(|error| format!("Cannot connect to the {broker} broker: {error}"))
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
    "The connection to the target broker is lost".to_owned()
}

/// Two open connections and what is needed to forward messages between them.
struct Bridge<'a, T> {
    source: &'a Channel,
    target: &'a Connection,
    /// Channels to the target that no message uses now.
    idle: Mutex<Vec<Channel>>,
    config: &'a Config,
    ready: &'a watch::Sender<bool>,
    transformer: &'a T,
}

impl<T: MessageTransformer> Bridge<'_, T> {
    /// Forwards up to `prefetch` messages at the same time, until `stop` turns true.
    async fn forward_all(
        &self,
        consumer: Consumer,
        prefetch: u16,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        consumer
            .take_until(async {
                let _ = stop.wait_for(|stop| *stop).await;
            })
            .map_err(because("The source consumer failed"))
            .try_for_each_concurrent(usize::from(prefetch), |delivery| self.forward(delivery))
            .await?;
        if *stop.borrow() {
            Ok(())
        } else {
            Err("The source broker ended the consumer".to_owned())
        }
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
                    .map_err(because("Cannot acknowledge a message"))?;
                info!(
                    event = "message_published",
                    delivery_tag, "Successfully published message"
                );
                set_ready(self.ready, true);
                Ok(())
            }
            Err(failure) if !self.target.status().connected() => Err(failure),
            Err(failure) => {
                error!(
                    event = "message_failed",
                    delivery_tag,
                    error = failure,
                    "Failed to forward message, putting it back"
                );
                set_ready(self.ready, false);
                sleep(RETRY_DELAY).await;
                self.source
                    .basic_nack(delivery_tag, PUT_BACK)
                    .await
                    .map_err(because("Cannot put a message back"))
            }
        }
    }

    /// Returns when the target broker has taken responsibility for the message,
    /// however long that takes.
    async fn publish(&self, message: Message) -> Result<()> {
        let message = self
            .transformer
            .transform(message)
            .await
            .map_err(because("Message transformation failed"))?;
        let mut attempt = pin!(self.publish_confirmed(message));
        if let Ok(result) = timeout(SLOW_TARGET, &mut attempt).await {
            return result;
        }
        warn!(
            event = "target_slow",
            "The target broker does not confirm a message, still waiting"
        );
        set_ready(self.ready, false);
        attempt.await
    }

    async fn publish_confirmed(&self, message: Message) -> Result<()> {
        // A returned message does not say which publish it belongs to. So no other
        // message uses the channel until this one is confirmed.
        let idle = self.idle.lock().expect(UNPOISONED).pop();
        let channel = match idle {
            Some(channel) => channel,
            None => match self.open_channel().await {
                Ok(channel) => channel,
                Err(failure) => {
                    // lapin does not use the number of a channel again after the
                    // broker closed it. When none is left, only another connection
                    // helps.
                    let _ = self.target.close(REPLY_SUCCESS, "".into()).await;
                    return Err(failure);
                }
            },
        };
        // Without `mandatory` the broker drops a message that matches no queue, and
        // still confirms it.
        let options = BasicPublishOptions {
            mandatory: true,
            ..BasicPublishOptions::default()
        };
        // The target closes the channel for some errors, for example when the
        // exchange does not exist. Then the next message opens another one.
        let confirmation = channel
            .basic_publish(
                self.config.target_exchange.clone(),
                self.config.target_routing_key.clone(),
                options,
                &message.data,
                message.properties,
            )
            .await
            .map_err(because("Cannot publish"))?
            .await
            .map_err(because("No confirmation from the target"))?;
        self.idle.lock().expect(UNPOISONED).push(channel);

        match confirmation {
            Confirmation::Ack(None) => Ok(()),
            Confirmation::Ack(Some(returned)) => Err(format!(
                "The target broker did not take the message: {}",
                returned.reply_text
            )),
            Confirmation::Nack(_) | Confirmation::NotRequested => {
                Err("The target broker did not take the message: not confirmed".to_owned())
            }
        }
    }

    async fn open_channel(&self) -> Result<Channel> {
        let failure = because("Cannot open a channel to the target broker");
        let channel = self.target.create_channel().await.map_err(&failure)?;
        // Without this the target confirms nothing, and a publish counts as done
        // as soon as it is written to the socket.
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await
            .map_err(&failure)?;
        Ok(channel)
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
