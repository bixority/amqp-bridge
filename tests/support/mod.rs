//! Brokers in containers and the running bridge.

use lapin::options::{
    BasicAckOptions, BasicGetOptions, BasicPublishOptions, ConfirmSelectOptions,
    ExchangeDeclareOptions, QueueBindOptions, QueueDeclareOptions,
};
use lapin::types::{AMQPValue, FieldTable, ShortString};
use lapin::{BasicProperties, Channel, Connection, ConnectionProperties, ExchangeKind};
use std::collections::BTreeSet;
use std::error::Error;
use std::net::SocketAddr;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use testcontainers::core::{ExecCommand, IntoContainerPort};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ContainerRequest, GenericImage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const DEADLINE: Duration = Duration::from_secs(30);
const STARTUP_LIMIT: Duration = Duration::from_mins(2);

pub const SOURCE_QUEUE: &str = "source";
pub const EXCHANGE: &str = "exchange";
pub const TARGET_QUEUE: &str = "target";
pub const KEY: &str = "key";

/// A broker in a container, which is removed at the end of the test.
pub struct Broker {
    container: ContainerAsync<GenericImage>,
    pub address: String,
    /// Keeps its connection open.
    pub channel: Channel,
}

impl Broker {
    /// The latest release is the only one that is supported.
    pub fn image() -> ContainerRequest<GenericImage> {
        GenericImage::new("docker.io/library/rabbitmq", "latest")
            .with_exposed_port(5672.tcp())
            .into()
    }

    pub async fn start(image: impl Fn() -> ContainerRequest<GenericImage>) -> Result<Self> {
        // Rootless Podman chooses the port before it binds it, so another program can
        // take it in between.
        let mut attempts = 1;
        let container = loop {
            match image().start().await {
                Err(error) if attempts < 5 && error.to_string().contains("in use") => attempts += 1,
                result => break result?,
            }
        };
        let host = container.get_host().await?;
        let port = container.get_host_port_ipv4(5672).await?;
        let address = format!("{host}:{port}");
        let channel = connect(&address).await?;
        Ok(Self {
            container,
            address,
            channel,
        })
    }

    pub fn dsn(&self) -> String {
        dsn(&self.address)
    }

    pub async fn rabbitmqctl(&self, arguments: &[&str]) -> Result<()> {
        let command = ["rabbitmqctl"].iter().chain(arguments).copied();
        let mut result = self.container.exec(ExecCommand::new(command)).await?;
        // Podman has an exit code for a command that still runs. The output ends
        // when the command does.
        let output = result.stderr_to_vec().await?;
        match result.exit_code().await? {
            Some(0) => Ok(()),
            _ => Err(String::from_utf8(output)?.into()),
        }
    }

    /// Closes all connections and refuses new ones.
    pub async fn shut_down(&self) -> Result<()> {
        self.rabbitmqctl(&["stop_app"]).await
    }

    /// Leaves all connections open and answers nothing.
    pub async fn freeze(&self) -> Result<()> {
        Ok(self.container.pause().await?)
    }

    pub async fn thaw(&self) -> Result<()> {
        Ok(self.container.unpause().await?)
    }

    pub async fn bring_back(&mut self) -> Result<()> {
        self.rabbitmqctl(&["start_app"]).await?;
        self.channel = connect(&self.address).await?;
        Ok(())
    }

    pub async fn declare_queue(&self, name: &str, arguments: &[(&str, AMQPValue)]) -> Result<()> {
        let options = QueueDeclareOptions::durable();
        self.channel
            .queue_declare(name.into(), options, table(arguments))
            .await?;
        Ok(())
    }

    pub async fn declare_exchange(&self, kind: ExchangeKind) -> Result<()> {
        let options = ExchangeDeclareOptions {
            durable: true,
            ..ExchangeDeclareOptions::default()
        };
        self.channel
            .exchange_declare(EXCHANGE.into(), kind, options, FieldTable::default())
            .await?;
        Ok(())
    }

    /// Declares the target queue and binds it to the exchange.
    pub async fn bind_target(
        &self,
        queue: &[(&str, AMQPValue)],
        binding: &[(&str, AMQPValue)],
    ) -> Result<()> {
        self.declare_queue(TARGET_QUEUE, queue).await?;
        self.channel
            .queue_bind(
                TARGET_QUEUE.into(),
                EXCHANGE.into(),
                KEY.into(),
                QueueBindOptions::default(),
                table(binding),
            )
            .await?;
        Ok(())
    }

    /// Puts a message into the source queue.
    pub async fn send(&self, body: impl AsRef<[u8]>, properties: BasicProperties) -> Result<()> {
        self.channel
            .basic_publish(
                ShortString::default(),
                SOURCE_QUEUE.into(),
                BasicPublishOptions::default(),
                body.as_ref(),
                properties,
            )
            .await?
            .await?;
        Ok(())
    }

    pub async fn send_numbers(&self, count: u32) -> Result<()> {
        for number in 0..count {
            self.send(number.to_string(), BasicProperties::default())
                .await?;
        }
        Ok(())
    }

    /// The next message in `queue`, if there is one now.
    pub async fn get(&self, queue: &str) -> Result<Option<(Vec<u8>, BasicProperties)>> {
        let options = BasicGetOptions::default();
        let Some(message) = self.channel.basic_get(queue.into(), options).await? else {
            return Ok(None);
        };
        message.ack(BasicAckOptions::default()).await?;
        Ok(Some((message.delivery.data, message.delivery.properties)))
    }

    /// The next message in `queue`, waiting for it if needed.
    async fn receive_from(&self, queue: &str) -> Result<(Vec<u8>, BasicProperties)> {
        let start = Instant::now();
        while start.elapsed() < DEADLINE {
            if let Some(message) = self.get(queue).await? {
                return Ok(message);
            }
            sleep(Duration::from_millis(5)).await;
        }
        Err(format!("no message in the queue {queue}").into())
    }

    /// The next message in the target queue.
    pub async fn receive(&self) -> Result<(Vec<u8>, BasicProperties)> {
        self.receive_from(TARGET_QUEUE).await
    }

    /// The next message that a bridge gave back. The broker needs a moment for that
    /// after the bridge has ended.
    pub async fn receive_back(&self) -> Result<(Vec<u8>, BasicProperties)> {
        self.receive_from(SOURCE_QUEUE).await
    }

    pub async fn receive_text(&self) -> Result<String> {
        Ok(String::from_utf8(self.receive().await?.0)?)
    }

    pub async fn receive_numbers(&self, count: u32) -> Result<()> {
        for number in 0..count {
            assert_eq!(self.receive_text().await?, number.to_string());
        }
        Ok(())
    }

    /// Like `receive_numbers`, in any order. The target queue is empty then.
    pub async fn receive_each_number_once(&self, count: u32) -> Result<()> {
        let mut missing: BTreeSet<u32> = (0..count).collect();
        while !missing.is_empty() {
            let number = self.receive_text().await?.parse()?;
            assert!(missing.remove(&number), "{number} came twice");
        }
        assert_eq!(self.get(TARGET_QUEUE).await?, None);
        Ok(())
    }
}

/// Two brokers. The first one has the source queue.
pub async fn brokers(source_queue: &[(&str, AMQPValue)]) -> Result<(Broker, Broker)> {
    let (source, target) =
        tokio::try_join!(Broker::start(Broker::image), Broker::start(Broker::image))?;
    source.declare_queue(SOURCE_QUEUE, source_queue).await?;
    Ok((source, target))
}

/// The second one also has the exchange, and the target queue bound to it.
pub async fn brokers_with_target() -> Result<(Broker, Broker)> {
    let (source, target) = brokers(&[]).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    target.bind_target(&[], &[]).await?;
    Ok((source, target))
}

/// Connects as soon as the broker is up.
async fn connect(address: &str) -> Result<Channel> {
    let dsn = dsn(address);
    let start = Instant::now();
    loop {
        let attempt = Connection::connect(&dsn, ConnectionProperties::default());
        match timeout(Duration::from_secs(5), attempt).await {
            Ok(Ok(connection)) => {
                let channel = connection.create_channel().await?;
                channel
                    .confirm_select(ConfirmSelectOptions::default())
                    .await?;
                return Ok(channel);
            }
            _ if start.elapsed() < STARTUP_LIMIT => sleep(Duration::from_millis(100)).await,
            result => return Err(format!("no broker at {address}: {:?}", result.err()).into()),
        }
    }
}

pub fn dsn(address: &str) -> String {
    format!("amqp://guest:guest@{address}/%2f")
}

pub fn table(arguments: &[(&str, AMQPValue)]) -> FieldTable {
    let mut table = FieldTable::default();
    for (name, value) in arguments {
        table.insert((*name).into(), value.clone());
    }
    table
}

pub fn text(value: &str) -> AMQPValue {
    AMQPValue::LongString(value.into())
}

/// Drops a message after its second failed delivery. The default limit is 20.
pub fn strict_quorum_queue() -> [(&'static str, AMQPValue); 2] {
    [
        ("x-queue-type", text("quorum")),
        ("x-delivery-limit", AMQPValue::LongInt(1)),
    ]
}

/// The running program, killed at the end of the test.
pub struct Bridge {
    process: Child,
    health: SocketAddr,
}

impl Bridge {
    pub async fn start(source: &str, target: &str, prefetch: u16) -> Result<Self> {
        let health = TcpListener::bind(("127.0.0.1", 0)).await?.local_addr()?;
        let process = Command::new(env!("CARGO_BIN_EXE_amqp-bridge"))
            .env("SOURCE_DSN", source)
            .env("SOURCE_QUEUE", SOURCE_QUEUE)
            .env("TARGET_DSN", target)
            .env("TARGET_EXCHANGE", EXCHANGE)
            .env("TARGET_ROUTING_KEY", KEY)
            .env("PREFETCH", prefetch.to_string())
            .env("HEALTH_SERVICE_ADDR", health.ip().to_string())
            .env("HEALTH_SERVICE_PORT", health.port().to_string())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { process, health })
    }

    pub async fn status(&self, path: &str) -> std::io::Result<u16> {
        status(self.health, path).await
    }

    pub async fn wait_for_ready(&self, expected: u16) -> Result<()> {
        wait_for_ready(self.health, expected).await
    }

    /// Sends SIGTERM and checks that the program ends well, and fast.
    pub async fn terminate(&mut self) -> Result<()> {
        let id = self.process.id().ok_or("the bridge has ended")?;
        let start = Instant::now();
        Command::new("kill").arg(id.to_string()).status().await?;
        let status: ExitStatus = timeout(DEADLINE, self.process.wait()).await??;
        assert!(status.success(), "{status}");
        assert!(start.elapsed() < Duration::from_secs(2), "too slow");
        Ok(())
    }
}

async fn status(health: SocketAddr, path: &str) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect(health).await?;
    let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let code = response.split(' ').nth(1);
    Ok(code.and_then(|code| code.parse().ok()).unwrap_or(0))
}

pub async fn wait_for_ready(health: SocketAddr, expected: u16) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if status(health, "/ready")
            .await
            .is_ok_and(|code| code == expected)
        {
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(format!("/ready did not become {expected}").into())
}
