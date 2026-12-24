//! End-to-end tests of the binary against a real broker.
//!
//! ```bash
//! AMQP_TEST_DSN=amqp://guest:guest@127.0.0.1:5672/%2f cargo test -- --ignored
//! ```

use lapin::options::{
    BasicAckOptions, BasicGetOptions, BasicPublishOptions, ExchangeDeclareOptions,
    QueueBindOptions, QueueDeclareOptions,
};
use lapin::types::{FieldTable, ShortString};
use lapin::{BasicProperties, Channel, Connection, ConnectionProperties, ExchangeKind};
use std::error::Error;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::sleep;

type TestResult = Result<(), Box<dyn Error>>;

const DEADLINE: Duration = Duration::from_secs(20);

fn dsn() -> String {
    std::env::var("AMQP_TEST_DSN").expect("AMQP_TEST_DSN must point to a test broker")
}

/// The running binary, killed at the end of the test.
struct Bridge(Child);

impl Bridge {
    fn start(name: &str, target_dsn: &str, health_port: u16) -> std::io::Result<Self> {
        Command::new(env!("CARGO_BIN_EXE_amqp-bridge"))
            .env("SOURCE_DSN", dsn())
            .env("SOURCE_QUEUE", format!("{name}.source"))
            .env("TARGET_DSN", target_dsn)
            .env("TARGET_EXCHANGE", format!("{name}.exchange"))
            .env("TARGET_ROUTING_KEY", "key")
            .env("HEALTH_SERVICE_ADDR", "127.0.0.1")
            .env("HEALTH_SERVICE_PORT", health_port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .map(Self)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Declares `<name>.source`, and `<name>.exchange` bound to `<name>.target`.
async fn topology(name: &str) -> Result<(Connection, Channel), lapin::Error> {
    let connection = Connection::connect(&dsn(), ConnectionProperties::default()).await?;
    let channel = connection.create_channel().await?;
    let mut expires = FieldTable::default();
    expires.insert("x-expires".into(), 60_000.into());
    for queue in ["source", "target"] {
        channel
            .queue_declare(
                format!("{name}.{queue}").into(),
                QueueDeclareOptions::durable(),
                expires.clone(),
            )
            .await?;
    }
    channel
        .exchange_declare(
            format!("{name}.exchange").into(),
            ExchangeKind::Direct,
            ExchangeDeclareOptions {
                durable: true,
                auto_delete: true,
                ..ExchangeDeclareOptions::default()
            },
            FieldTable::default(),
        )
        .await?;
    channel
        .queue_bind(
            format!("{name}.target").into(),
            format!("{name}.exchange").into(),
            "key".into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        )
        .await?;
    Ok((connection, channel))
}

async fn publish(
    channel: &Channel,
    queue: &str,
    data: &[u8],
    properties: BasicProperties,
) -> Result<(), lapin::Error> {
    channel
        .basic_publish(
            ShortString::default(),
            queue.into(),
            BasicPublishOptions::default(),
            data,
            properties,
        )
        .await?;
    Ok(())
}

/// Takes the next message from `queue`, waiting for it if needed.
async fn receive(
    channel: &Channel,
    queue: &str,
) -> Result<(Vec<u8>, BasicProperties), Box<dyn Error>> {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if let Some(message) = channel
            .basic_get(queue.into(), BasicGetOptions::default())
            .await?
        {
            message.ack(BasicAckOptions::default()).await?;
            return Ok((message.delivery.data, message.delivery.properties));
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(format!("no message in {queue}").into())
}

async fn status(port: u16, path: &str) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0))
}

async fn wait_for_status(port: u16, path: &str, expected: u16) -> TestResult {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if status(port, path).await.is_ok_and(|code| code == expected) {
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(format!("{path} did not become {expected}").into())
}

/// Forwards connections to the broker until aborted; aborting cuts them all.
fn proxy(listener: TcpListener) -> JoinHandle<()> {
    let dsn = dsn();
    let broker = dsn
        .rsplit('@')
        .next()
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default()
        .to_owned();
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

async fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))
        .await?
        .local_addr()?
        .port())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn forwards_payload_and_properties_in_order() -> TestResult {
    let (_connection, channel) = topology("forward").await?;
    let port = free_port().await?;
    let _bridge = Bridge::start("forward", &dsn(), port)?;
    wait_for_status(port, "/ready", 200).await?;
    assert_eq!(status(port, "/healthz").await?, 200);
    assert_eq!(status(port, "/startup").await?, 200);

    let mut headers = FieldTable::default();
    headers.insert("header".into(), lapin::types::AMQPValue::LongLongInt(7));
    let properties = BasicProperties::default()
        .with_message_id("id".into())
        .with_delivery_mode(2)
        .with_headers(headers);
    let large = vec![b'x'; 300_000];
    let bodies: [&[u8]; 4] = [b"text", &[0xFF, 0x00, 0xFE], b"", &large];
    for body in bodies {
        publish(&channel, "forward.source", body, properties.clone()).await?;
    }
    for body in bodies {
        let (data, received) = receive(&channel, "forward.target").await?;
        assert!(data == body, "body of {} bytes changed", body.len());
        assert_eq!(received, properties);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a broker, see the top of this file"]
async fn reconnects_after_the_target_connection_is_cut() -> TestResult {
    let (_connection, channel) = topology("reconnect").await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let target_dsn = {
        let dsn = dsn();
        let (scheme_and_user, rest) = dsn.split_once('@').ok_or("a DSN with credentials")?;
        let path = rest.split_once('/').map_or("", |(_, path)| path);
        format!("{scheme_and_user}@{address}/{path}")
    };
    let first = proxy(listener);
    let port = free_port().await?;
    let _bridge = Bridge::start("reconnect", &target_dsn, port)?;
    wait_for_status(port, "/ready", 200).await?;
    publish(
        &channel,
        "reconnect.source",
        b"before",
        BasicProperties::default(),
    )
    .await?;
    assert_eq!(receive(&channel, "reconnect.target").await?.0, b"before");

    first.abort();
    let _ = first.await;
    sleep(Duration::from_millis(200)).await;
    publish(
        &channel,
        "reconnect.source",
        b"after",
        BasicProperties::default(),
    )
    .await?;
    wait_for_status(port, "/ready", 503).await?;

    proxy(TcpListener::bind(address).await?);
    assert_eq!(receive(&channel, "reconnect.target").await?.0, b"after");
    assert_eq!(status(port, "/ready").await?, 200);
    Ok(())
}
