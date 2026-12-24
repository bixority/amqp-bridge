//! End-to-end tests against a real broker.
//!
//! ```bash
//! AMQP_TEST_DSN=amqp://guest:guest@127.0.0.1:5672/%2f cargo test -- --ignored
//! ```

use amqp_bridge::{Config, Message, MessageTransformer, TransformError, run_with_recovery};
use lapin::options::{
    BasicAckOptions, BasicGetOptions, BasicPublishOptions, ConfirmSelectOptions,
    ExchangeDeclareOptions, ExchangeDeleteOptions, QueueBindOptions, QueueDeclareOptions,
    QueueDeleteOptions,
};
use lapin::types::{AMQPValue, FieldTable, ShortString};
use lapin::{BasicProperties, Channel, Connection, ConnectionProperties, ExchangeKind};
use std::collections::BTreeSet;
use std::error::Error;
use std::net::SocketAddr;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

type TestResult = Result<(), Box<dyn Error>>;

const DEADLINE: Duration = Duration::from_secs(30);

fn dsn() -> String {
    std::env::var("AMQP_TEST_DSN").expect("AMQP_TEST_DSN must point to a test broker")
}

/// The test DSN with another address.
fn dsn_at(address: SocketAddr) -> String {
    let dsn = dsn();
    let (user, rest) = dsn.split_once('@').expect("a DSN with credentials");
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    format!("{user}@{address}/{path}")
}

/// The running binary, killed at the end of the test.
struct Bridge {
    process: Child,
    port: u16,
}

impl Bridge {
    /// Forwards from `<name>.source` to `<name>.exchange`.
    async fn start(name: &str, variables: &[(&str, &str)]) -> std::io::Result<Self> {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .await?
            .local_addr()?
            .port();
        let process = Command::new(env!("CARGO_BIN_EXE_amqp-bridge"))
            .env("SOURCE_DSN", dsn())
            .env("SOURCE_QUEUE", format!("{name}.source"))
            .env("TARGET_DSN", dsn())
            .env("TARGET_EXCHANGE", format!("{name}.exchange"))
            .env("TARGET_ROUTING_KEY", "key")
            .env("HEALTH_SERVICE_ADDR", "127.0.0.1")
            .env("HEALTH_SERVICE_PORT", port.to_string())
            .envs(variables.iter().copied())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { process, port })
    }

    async fn status(&self, path: &str) -> std::io::Result<u16> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
        let request =
            format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        let code = response
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok());
        Ok(code.unwrap_or(0))
    }

    async fn wait_for_ready(&self, expected: u16) -> TestResult {
        let start = Instant::now();
        while start.elapsed() < DEADLINE {
            if self
                .status("/ready")
                .await
                .is_ok_and(|code| code == expected)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
        Err(format!("/ready did not become {expected}").into())
    }

    /// Sends SIGTERM and returns how the bridge ended, and how fast.
    async fn terminate(&mut self) -> Result<(ExitStatus, Duration), Box<dyn Error>> {
        let id = self.process.id().ok_or("the bridge has ended")?;
        let start = Instant::now();
        Command::new("kill").arg(id.to_string()).status().await?;
        let status = timeout(DEADLINE, self.process.wait()).await??;
        Ok((status, start.elapsed()))
    }
}

/// The queues and the exchange of one test, on the broker that is both source and target.
struct Broker {
    name: &'static str,
    channel: Channel,
    _connection: Connection,
}

impl Broker {
    /// Declares `<name>.source`.
    async fn new(name: &'static str, source: &[(&str, AMQPValue)]) -> Result<Self, lapin::Error> {
        let connection = Connection::connect(&dsn(), ConnectionProperties::default()).await?;
        let channel = connection.create_channel().await?;
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await?;
        let broker = Self {
            name,
            channel,
            _connection: connection,
        };
        // An earlier run can have left messages.
        for queue in ["source", "target"] {
            broker
                .channel
                .queue_delete(broker.named(queue), QueueDeleteOptions::default())
                .await?;
        }
        broker
            .channel
            .exchange_delete(broker.named("exchange"), ExchangeDeleteOptions::default())
            .await?;
        broker.declare_queue("source", source).await?;
        Ok(broker)
    }

    /// With the exchange, and `<name>.target` bound to it.
    async fn with_target(name: &'static str) -> Result<Self, lapin::Error> {
        let broker = Self::new(name, &[]).await?;
        broker.declare_exchange(ExchangeKind::Direct).await?;
        broker.bind_target(&[], &[]).await?;
        Ok(broker)
    }

    fn named(&self, what: &str) -> ShortString {
        format!("{}.{what}", self.name).into()
    }

    async fn declare_queue(
        &self,
        what: &str,
        arguments: &[(&str, AMQPValue)],
    ) -> Result<(), lapin::Error> {
        let mut table = table(arguments);
        table.insert("x-expires".into(), 60_000.into());
        let options = QueueDeclareOptions::durable();
        self.channel
            .queue_declare(self.named(what), options, table)
            .await?;
        Ok(())
    }

    async fn declare_exchange(&self, kind: ExchangeKind) -> Result<(), lapin::Error> {
        let options = ExchangeDeclareOptions {
            durable: true,
            auto_delete: true,
            ..ExchangeDeclareOptions::default()
        };
        self.channel
            .exchange_declare(self.named("exchange"), kind, options, FieldTable::default())
            .await
    }

    async fn bind_target(
        &self,
        queue: &[(&str, AMQPValue)],
        binding: &[(&str, AMQPValue)],
    ) -> Result<(), lapin::Error> {
        self.declare_queue("target", queue).await?;
        self.channel
            .queue_bind(
                self.named("target"),
                self.named("exchange"),
                "key".into(),
                QueueBindOptions::default(),
                table(binding),
            )
            .await
    }

    async fn send(&self, body: &[u8], properties: BasicProperties) -> Result<(), lapin::Error> {
        self.channel
            .basic_publish(
                ShortString::default(),
                self.named("source"),
                BasicPublishOptions::default(),
                body,
                properties,
            )
            .await?
            .await?;
        Ok(())
    }

    /// The next message in `<name>.target`, waiting for it if needed.
    async fn receive(&self) -> Result<(Vec<u8>, BasicProperties), Box<dyn Error>> {
        let start = Instant::now();
        while start.elapsed() < DEADLINE {
            if let Some(message) = self
                .channel
                .basic_get(self.named("target"), BasicGetOptions::default())
                .await?
            {
                message.ack(BasicAckOptions::default()).await?;
                return Ok((message.delivery.data, message.delivery.properties));
            }
            sleep(Duration::from_millis(5)).await;
        }
        Err(format!("no message in {}.target", self.name).into())
    }

    async fn receive_text(&self) -> Result<String, Box<dyn Error>> {
        Ok(String::from_utf8(self.receive().await?.0)?)
    }
}

fn table(arguments: &[(&str, AMQPValue)]) -> FieldTable {
    let mut table = FieldTable::default();
    for (name, value) in arguments {
        table.insert((*name).into(), value.clone());
    }
    table
}

fn text(value: &str) -> AMQPValue {
    AMQPValue::LongString(value.into())
}

/// Drops a message after its second counted delivery. The default limit is 20.
fn strict_quorum_queue() -> [(&'static str, AMQPValue); 2] {
    [
        ("x-queue-type", text("quorum")),
        ("x-delivery-limit", AMQPValue::LongInt(1)),
    ]
}

/// Forwards connections to the broker until aborted; aborting cuts them all.
fn proxy(listener: TcpListener) -> JoinHandle<()> {
    let dsn = dsn();
    let address = dsn
        .rsplit('@')
        .next()
        .and_then(|rest| rest.split('/').next());
    let broker = address.unwrap_or_default().to_owned();
    tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((mut client, _)) = listener.accept().await {
            let broker = broker.clone();
            connections.spawn(async move {
                if let Ok(mut server) = TcpStream::connect(broker).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    })
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn forwards_payload_and_properties_in_order() -> TestResult {
    let broker = Broker::with_target("forward").await?;
    let bridge = Bridge::start("forward", &[]).await?;
    bridge.wait_for_ready(200).await?;
    assert_eq!(bridge.status("/healthz").await?, 200);
    assert_eq!(bridge.status("/startup").await?, 200);

    let properties = BasicProperties::default()
        .with_message_id("id".into())
        .with_delivery_mode(2)
        .with_headers(table(&[("header", AMQPValue::LongLongInt(7))]));
    let large = vec![b'x'; 300_000];
    // The log shows the first 200 bytes, which end inside a character here.
    let split_character = "a".repeat(199) + "é";
    let bodies: [&[u8]; 5] = [
        b"text",
        &[0xFF, 0x00, 0xFE],
        b"",
        &large,
        split_character.as_bytes(),
    ];
    for body in bodies {
        broker.send(body, properties.clone()).await?;
    }
    for body in bodies {
        let (data, received) = broker.receive().await?;
        assert!(data == body, "body of {} bytes changed", body.len());
        assert_eq!(received, properties);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn keeps_messages_that_match_no_queue() -> TestResult {
    let broker = Broker::new("unroutable", &strict_quorum_queue()).await?;
    broker.declare_exchange(ExchangeKind::Direct).await?;
    let bridge = Bridge::start("unroutable", &[]).await?;
    bridge.wait_for_ready(200).await?;
    broker.send(b"message", BasicProperties::default()).await?;
    bridge.wait_for_ready(503).await?;

    // Some retries later the message is still there.
    sleep(Duration::from_secs(5)).await;
    assert_eq!(bridge.status("/ready").await?, 503);
    assert_eq!(bridge.status("/healthz").await?, 200);
    broker.bind_target(&[], &[]).await?;
    assert_eq!(broker.receive_text().await?, "message");
    bridge.wait_for_ready(200).await
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn keeps_messages_while_the_exchange_is_missing() -> TestResult {
    let broker = Broker::new("missing", &strict_quorum_queue()).await?;
    broker.send(b"message", BasicProperties::default()).await?;
    let bridge = Bridge::start("missing", &[]).await?;

    // The target closes the channel each time: this is three connections.
    sleep(Duration::from_secs(12)).await;
    assert_eq!(bridge.status("/healthz").await?, 200);
    broker.declare_exchange(ExchangeKind::Direct).await?;
    broker.bind_target(&[], &[]).await?;
    assert_eq!(broker.receive_text().await?, "message");
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn keeps_messages_while_the_target_queue_is_full() -> TestResult {
    let broker = Broker::new("full", &[]).await?;
    broker.declare_exchange(ExchangeKind::Direct).await?;
    let one_message = [
        ("x-max-length", AMQPValue::LongInt(1)),
        ("x-overflow", text("reject-publish")),
    ];
    broker.bind_target(&one_message, &[]).await?;
    let bridge = Bridge::start("full", &[]).await?;
    for number in 0..5 {
        let body = format!("{number}");
        broker
            .send(body.as_bytes(), BasicProperties::default())
            .await?;
    }
    bridge.wait_for_ready(503).await?;
    for number in 0..5 {
        assert_eq!(broker.receive_text().await?, format!("{number}"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn other_messages_pass_a_refused_one() -> TestResult {
    let broker = Broker::new("pass", &[]).await?;
    broker.declare_exchange(ExchangeKind::Headers).await?;
    broker.bind_target(&[], &[("good", text("yes"))]).await?;
    broker.send(b"refused", BasicProperties::default()).await?;
    let good = BasicProperties::default().with_headers(table(&[("good", text("yes"))]));
    for number in 0..20 {
        broker
            .send(format!("{number}").as_bytes(), good.clone())
            .await?;
    }
    let mut bridge = Bridge::start("pass", &[("PREFETCH", "2")]).await?;
    for number in 0..20 {
        assert_eq!(broker.receive_text().await?, format!("{number}"));
    }
    assert!(bridge.terminate().await?.0.success());
    let left = broker
        .channel
        .basic_get(broker.named("source"), BasicGetOptions::default())
        .await?
        .ok_or("the refused message is lost")?;
    assert_eq!(left.delivery.data, b"refused");
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn reconnects_after_an_idle_target_connection_is_cut() -> TestResult {
    let broker = Broker::with_target("reconnect").await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let first = proxy(listener);
    let bridge = Bridge::start("reconnect", &[("TARGET_DSN", &dsn_at(address))]).await?;
    bridge.wait_for_ready(200).await?;
    broker.send(b"before", BasicProperties::default()).await?;
    assert_eq!(broker.receive_text().await?, "before");

    first.abort();
    let _ = first.await;
    bridge.wait_for_ready(503).await?;
    broker.send(b"after", BasicProperties::default()).await?;

    proxy(TcpListener::bind(address).await?);
    assert_eq!(broker.receive_text().await?, "after");
    bridge.wait_for_ready(200).await
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn loses_nothing_when_the_target_is_cut_under_load() -> TestResult {
    const COUNT: u32 = 3_000;
    let broker = Broker::with_target("load").await?;
    for number in 0..COUNT {
        broker
            .send(number.to_string().as_bytes(), BasicProperties::default())
            .await?;
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let first = proxy(listener);
    let target = dsn_at(address);
    let _bridge = Bridge::start("load", &[("TARGET_DSN", &target), ("PREFETCH", "50")]).await?;

    let mut missing: BTreeSet<u32> = (0..COUNT).collect();
    while missing.len() > COUNT as usize - 200 {
        missing.remove(&broker.receive_text().await?.parse()?);
    }
    first.abort();
    let _ = first.await;
    proxy(TcpListener::bind(address).await?);
    while !missing.is_empty() {
        missing.remove(&broker.receive_text().await?.parse()?);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn sigterm_ends_the_bridge() -> TestResult {
    let broker = Broker::with_target("sigterm").await?;
    let mut bridge = Bridge::start("sigterm", &[("PREFETCH", "20")]).await?;
    bridge.wait_for_ready(200).await?;
    for number in 0..500 {
        broker
            .send(format!("{number}").as_bytes(), BasicProperties::default())
            .await?;
    }
    let (status, time) = bridge.terminate().await?;
    assert!(status.success(), "{status}");
    assert!(time < Duration::from_secs(2), "{time:?}");

    // What was published is acknowledged, so a second bridge repeats nothing.
    let _second = Bridge::start("sigterm", &[]).await?;
    for number in 0..500 {
        assert_eq!(broker.receive_text().await?, format!("{number}"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn sigterm_gives_a_failed_message_back() -> TestResult {
    let broker = Broker::new("back", &strict_quorum_queue()).await?;
    broker.declare_exchange(ExchangeKind::Direct).await?;
    broker.send(b"message", BasicProperties::default()).await?;
    for _ in 0..3 {
        let mut bridge = Bridge::start("back", &[]).await?;
        // It has failed once and waits to put the message back.
        sleep(Duration::from_millis(500)).await;
        let (status, time) = bridge.terminate().await?;
        assert!(status.success(), "{status}");
        assert!(time < Duration::from_secs(2), "{time:?}");
    }
    broker.bind_target(&[], &[]).await?;
    let _bridge = Bridge::start("back", &[]).await?;
    assert_eq!(broker.receive_text().await?, "message");
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn sigterm_ends_a_bridge_that_is_connecting() -> TestResult {
    let _broker = Broker::with_target("silent").await?;
    // Accepts connections and never answers.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let target = dsn_at(listener.local_addr()?);
    let mut bridge = Bridge::start("silent", &[("TARGET_DSN", &target)]).await?;
    let _connection = timeout(DEADLINE, listener.accept()).await??;
    let (status, time) = bridge.terminate().await?;
    assert!(status.success(), "{status}");
    assert!(time < Duration::from_secs(2), "{time:?}");
    Ok(())
}

/// Fails the first three times, then marks the message.
struct Unsteady(AtomicU32);

impl MessageTransformer for Unsteady {
    async fn transform(&self, mut message: Message) -> Result<Message, TransformError> {
        tokio::task::yield_now().await;
        if self.0.fetch_add(1, Ordering::Relaxed) < 3 {
            return Err("not yet".into());
        }
        message.data.make_ascii_uppercase();
        Ok(message)
    }
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn tries_again_after_a_transformer_error() -> TestResult {
    let broker = Broker::new("transform", &strict_quorum_queue()).await?;
    broker.declare_exchange(ExchangeKind::Direct).await?;
    broker.bind_target(&[], &[]).await?;
    broker.send(b"message", BasicProperties::default()).await?;

    let config = Config {
        health_service_addr: String::new(),
        health_service_port: 0,
        source_dsn: dsn().parse()?,
        source_queue: "transform.source".to_owned(),
        target_dsn: dsn().parse()?,
        target_exchange: "transform.exchange".to_owned(),
        target_routing_key: "key".to_owned(),
        prefetch: std::num::NonZeroU16::MIN,
    };
    let (stop, mut stopped) = watch::channel(false);
    let (ready, is_ready) = watch::channel(false);
    let start = Instant::now();
    let bridge = tokio::spawn(async move {
        let shutdown = async move {
            let _ = stopped.wait_for(|stopped| *stopped).await;
        };
        run_with_recovery(&config, shutdown, &ready, &Unsteady(AtomicU32::new(0))).await;
    });
    assert_eq!(broker.receive_text().await?, "MESSAGE");
    assert!(start.elapsed() > Duration::from_secs(3), "retried too fast");

    stop.send_replace(true);
    timeout(DEADLINE, bridge).await??;
    assert!(!*is_ready.borrow());
    Ok(())
}

#[tokio::test]
async fn a_bad_configuration_ends_the_bridge() -> TestResult {
    let output = Command::new(env!("CARGO_BIN_EXE_amqp-bridge"))
        .env("SOURCE_DSN", "amqp://user:sec#ret@host")
        .env("LOG_FORMAT", "json")
        .env_remove("RUST_LOG")
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(1));
    for text in [output.stdout, output.stderr] {
        let text = String::from_utf8(text)?;
        assert!(text.contains("Configuration error: SOURCE_DSN"), "{text}");
        assert!(!text.contains("sec"), "{text}");
    }
    Ok(())
}
