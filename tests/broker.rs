//! End-to-end tests against real brokers, which testcontainers starts and removes.
//!
//! They need Docker. With Podman, start its socket and name it in `DOCKER_HOST`:
//!
//! ```bash
//! systemctl --user start podman.socket
//! export DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock
//! ```

#![recursion_limit = "256"]

mod support;

use amqp_bridge::{Config, Message, MessageTransformer, TransformError, run_with_recovery};
use lapin::options::QueueDeleteOptions;
use lapin::types::AMQPValue;
use lapin::{BasicProperties, ExchangeKind};
use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use support::{
    Bridge, Broker, DEADLINE, EXCHANGE, KEY, Result, SOURCE_QUEUE, TARGET_QUEUE, brokers,
    brokers_with_target, dsn, strict_quorum_queue, table, text, wait_for_ready,
};
use testcontainers::core::IntoContainerPort;
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn forwards_payload_and_properties_in_order() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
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
        source.send(body, properties.clone()).await?;
    }
    for body in bodies {
        let (data, received) = target.receive().await?;
        assert!(data == body, "body of {} bytes changed", body.len());
        assert_eq!(received, properties);
    }
    Ok(())
}

#[tokio::test]
async fn keeps_messages_that_match_no_queue() -> Result<()> {
    let (source, target) = brokers(&strict_quorum_queue()).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;
    source.send("message", BasicProperties::default()).await?;
    bridge.wait_for_ready(503).await?;

    // Some retries later the message is still there.
    sleep(Duration::from_secs(5)).await;
    assert_eq!(bridge.status("/ready").await?, 503);
    assert_eq!(bridge.status("/healthz").await?, 200);
    target.bind_target(&[], &[]).await?;
    assert_eq!(target.receive_text().await?, "message");
    bridge.wait_for_ready(200).await
}

#[tokio::test]
async fn keeps_messages_while_the_exchange_is_missing() -> Result<()> {
    let (source, target) = brokers(&strict_quorum_queue()).await?;
    source.send("message", BasicProperties::default()).await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;

    // The target closes the channel each time.
    bridge.wait_for_ready(503).await?;
    sleep(Duration::from_secs(5)).await;
    assert_eq!(bridge.status("/healthz").await?, 200);
    target.declare_exchange(ExchangeKind::Direct).await?;
    target.bind_target(&[], &[]).await?;
    assert_eq!(target.receive_text().await?, "message");
    Ok(())
}

/// lapin does not use the number of a channel again after the broker closed it.
#[tokio::test]
async fn goes_on_after_the_target_closed_many_channels() -> Result<()> {
    let (source, target) = brokers(&[]).await?;
    source.send_numbers(4).await?;
    let four_channels = format!("{}?channel_max=4", target.dsn());
    let bridge = Bridge::start(&source.dsn(), &four_channels, 4).await?;

    // Four channels are closed every second.
    bridge.wait_for_ready(503).await?;
    sleep(Duration::from_secs(4)).await;
    target.declare_exchange(ExchangeKind::Direct).await?;
    target.bind_target(&[], &[]).await?;
    target.receive_each_number_once(4).await?;
    bridge.wait_for_ready(200).await
}

#[tokio::test]
async fn keeps_messages_while_the_target_queue_is_full() -> Result<()> {
    let (source, target) = brokers(&[]).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    let one_message = [
        ("x-max-length", AMQPValue::LongInt(1)),
        ("x-overflow", text("reject-publish")),
    ];
    target.bind_target(&one_message, &[]).await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;
    source.send_numbers(5).await?;
    bridge.wait_for_ready(503).await?;
    target.receive_numbers(5).await
}

#[tokio::test]
async fn other_messages_pass_a_refused_one() -> Result<()> {
    let (source, target) = brokers(&[]).await?;
    target.declare_exchange(ExchangeKind::Headers).await?;
    let wanted = [("wanted", text("yes"))];
    target.bind_target(&[], &wanted).await?;
    source.send("refused", BasicProperties::default()).await?;
    let properties = BasicProperties::default().with_headers(table(&wanted));
    for number in 0..20 {
        source.send(number.to_string(), properties.clone()).await?;
    }
    let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 2).await?;
    let start = Instant::now();
    target.receive_numbers(20).await?;
    // One at a time, each of them would wait a second for the refused one.
    assert!(start.elapsed() < Duration::from_secs(10), "too slow");
    bridge.terminate().await?;
    let (left, _) = source.receive_back().await?;
    assert_eq!(left, b"refused");
    Ok(())
}

#[tokio::test]
async fn other_messages_pass_one_that_closes_the_channel() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let limit = "persistent_term:put(max_message_size, 1000).";
    target.rabbitmqctl(&["eval", limit]).await?;
    let too_large = [b'x'; 2_000];
    source.send(too_large, BasicProperties::default()).await?;
    source.send_numbers(20).await?;
    let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 10).await?;
    target.receive_each_number_once(20).await?;
    bridge.wait_for_ready(503).await?;
    bridge.terminate().await?;
    let (left, _) = source.receive_back().await?;
    assert!(left == too_large);
    Ok(())
}

#[tokio::test]
async fn does_not_take_one_message_for_another() -> Result<()> {
    let (source, target) = brokers(&[]).await?;
    target.declare_exchange(ExchangeKind::Headers).await?;
    let wanted = [("wanted", text("yes"))];
    target.bind_target(&[], &wanted).await?;
    // The broker confirms them at the same time, and returns every second one.
    let properties = BasicProperties::default().with_headers(table(&wanted));
    for number in 0..100 {
        source.send(number.to_string(), properties.clone()).await?;
        source.send("refused", BasicProperties::default()).await?;
    }
    let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 200).await?;
    target.receive_each_number_once(100).await?;
    bridge.terminate().await?;
    for _ in 0..100 {
        let (left, _) = source.receive_back().await?;
        assert_eq!(left, b"refused");
    }
    assert_eq!(source.get(SOURCE_QUEUE).await?, None);
    Ok(())
}

#[tokio::test]
async fn waits_for_a_target_that_is_down() -> Result<()> {
    let (source, mut target) = brokers_with_target().await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;

    // No message is on its way that could fail.
    target.shut_down().await?;
    bridge.wait_for_ready(503).await?;
    assert_eq!(bridge.status("/healthz").await?, 200);
    source.send_numbers(3).await?;
    target.bring_back().await?;
    target.receive_numbers(3).await?;
    bridge.wait_for_ready(200).await
}

#[tokio::test]
async fn waits_for_a_source_that_is_down() -> Result<()> {
    let (mut source, target) = brokers_with_target().await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;

    source.shut_down().await?;
    bridge.wait_for_ready(503).await?;
    source.bring_back().await?;
    source.send_numbers(3).await?;
    target.receive_numbers(3).await?;
    bridge.wait_for_ready(200).await
}

#[tokio::test]
async fn is_not_ready_while_the_target_blocks_publishers() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;

    // The broker blocks a connection when it publishes during a memory alarm.
    let limit = "set_vm_memory_high_watermark";
    target.rabbitmqctl(&[limit, "absolute", "1"]).await?;
    let mut count = 0;
    let start = Instant::now();
    while bridge.status("/ready").await? == 200 {
        assert!(start.elapsed() < DEADLINE, "always ready");
        source
            .send(count.to_string(), BasicProperties::default())
            .await?;
        count += 1;
        sleep(Duration::from_millis(100)).await;
    }
    target.rabbitmqctl(&[limit, "0.6"]).await?;
    target.receive_numbers(count).await?;
    bridge.wait_for_ready(200).await
}

#[tokio::test]
async fn is_not_ready_while_the_target_does_not_answer() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;
    target.freeze().await?;
    source.send_numbers(2).await?;
    bridge.wait_for_ready(503).await?;
    target.thaw().await?;
    bridge.wait_for_ready(200).await?;
    target.receive_each_number_once(2).await
}

#[tokio::test]
async fn connects_again_after_the_source_queue_is_deleted() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let delete_queue = async || {
        let options = QueueDeleteOptions::default();
        let channel = &source.channel;
        channel.queue_delete(SOURCE_QUEUE.into(), options).await
    };
    let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    bridge.wait_for_ready(200).await?;
    delete_queue().await?;
    bridge.wait_for_ready(503).await?;
    source.declare_queue(SOURCE_QUEUE, &[]).await?;
    source.send_numbers(1).await?;
    target.receive_numbers(1).await?;

    // SIGTERM also ends a bridge that waits to connect again.
    delete_queue().await?;
    bridge.wait_for_ready(503).await?;
    bridge.terminate().await
}

/// Forwards connections to `address` until aborted. Aborting cuts them all.
fn proxy(listener: TcpListener, address: String) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((mut client, _)) = listener.accept().await {
            let address = address.clone();
            connections.spawn(async move {
                if let Ok(mut server) = TcpStream::connect(address).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    })
}

#[tokio::test]
async fn loses_nothing_when_the_target_is_cut_under_load() -> Result<()> {
    const COUNT: u32 = 3_000;
    let (source, target) = brokers_with_target().await?;
    source.send_numbers(COUNT).await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let first = proxy(listener, target.address.clone());
    let target_dsn = dsn(&address.to_string());
    let _bridge = Bridge::start(&source.dsn(), &target_dsn, 50).await?;

    let mut missing: BTreeSet<u32> = (0..COUNT).collect();
    while missing.len() > COUNT as usize - 200 {
        missing.remove(&target.receive_text().await?.parse()?);
    }
    first.abort();
    let _ = first.await;
    proxy(TcpListener::bind(address).await?, target.address.clone());
    while !missing.is_empty() {
        missing.remove(&target.receive_text().await?.parse()?);
    }
    Ok(())
}

#[tokio::test]
async fn sigterm_ends_the_bridge() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 20).await?;
    bridge.wait_for_ready(200).await?;
    source.send_numbers(500).await?;
    bridge.terminate().await?;

    // What was published is acknowledged, so a second bridge repeats nothing.
    let _second = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    target.receive_each_number_once(500).await
}

#[tokio::test]
async fn sigterm_gives_a_failed_message_back() -> Result<()> {
    let (source, target) = brokers(&strict_quorum_queue()).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    source.send("message", BasicProperties::default()).await?;
    for _ in 0..3 {
        let mut bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
        // It has failed once and waits to put the message back.
        sleep(Duration::from_millis(500)).await;
        bridge.terminate().await?;
    }
    target.bind_target(&[], &[]).await?;
    let _bridge = Bridge::start(&source.dsn(), &target.dsn(), 1).await?;
    assert_eq!(target.receive_text().await?, "message");
    Ok(())
}

#[tokio::test]
async fn sigterm_ends_a_bridge_that_is_connecting() -> Result<()> {
    // Accepts connections and never answers.
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let silent_dsn = dsn(&silent.local_addr()?.to_string());
    let mut bridge = Bridge::start(&silent_dsn, &silent_dsn, 1).await?;
    let _connection = timeout(DEADLINE, silent.accept()).await??;
    bridge.terminate().await
}

/// Fails the first three times, then changes the message.
struct Unsteady(AtomicU32);

impl MessageTransformer for Unsteady {
    async fn transform(
        &self,
        mut message: Message,
    ) -> std::result::Result<Message, TransformError> {
        tokio::task::yield_now().await;
        if self.0.fetch_add(1, Ordering::Relaxed) < 3 {
            return Err("not yet".into());
        }
        message.data.make_ascii_uppercase();
        Ok(message)
    }
}

/// The bridge as a part of another program.
struct Library {
    stop: watch::Sender<bool>,
    ready: watch::Receiver<bool>,
    bridge: JoinHandle<()>,
}

impl Library {
    fn start(
        source: &Broker,
        target: &Broker,
        prefetch: u16,
        transformer: impl MessageTransformer + Send + 'static,
    ) -> Result<Self> {
        let config = Config {
            health_service_addr: String::new(),
            health_service_port: 0,
            source_dsn: source.dsn().parse()?,
            source_queue: SOURCE_QUEUE.into(),
            target_dsn: target.dsn().parse()?,
            target_exchange: EXCHANGE.into(),
            target_routing_key: KEY.into(),
            prefetch: prefetch.try_into()?,
        };
        let (stop, mut stopped) = watch::channel(false);
        let (is_ready, ready) = watch::channel(false);
        let bridge = tokio::spawn(async move {
            let shutdown = async move {
                let _ = stopped.wait_for(|stopped| *stopped).await;
            };
            run_with_recovery(&config, shutdown, &is_ready, &transformer).await;
        });
        Ok(Self {
            stop,
            ready,
            bridge,
        })
    }

    async fn stop(self) -> Result<()> {
        self.stop.send_replace(true);
        timeout(DEADLINE, self.bridge).await??;
        assert!(!*self.ready.borrow());
        Ok(())
    }
}

#[tokio::test]
async fn tries_again_after_a_transformer_error() -> Result<()> {
    let (source, target) = brokers(&strict_quorum_queue()).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    target.bind_target(&[], &[]).await?;
    source.send("message", BasicProperties::default()).await?;

    let start = Instant::now();
    let bridge = Library::start(&source, &target, 1, Unsteady(AtomicU32::new(0)))?;
    assert_eq!(target.receive_text().await?, "MESSAGE");
    assert!(start.elapsed() > Duration::from_secs(3), "retried too fast");
    bridge.stop().await
}

/// Does what the message says.
struct Obedient;

impl MessageTransformer for Obedient {
    async fn transform(&self, message: Message) -> std::result::Result<Message, TransformError> {
        match message.data.as_slice() {
            b"fail" => return Err("as told".into()),
            b"panic" => panic!("as told"),
            b"wait for ever" => std::future::pending().await,
            _ => sleep(Duration::from_millis(1_500)).await,
        }
        Ok(message)
    }
}

#[tokio::test]
async fn finishes_only_the_message_in_flight_when_it_stops() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    source.send_numbers(3).await?;
    let mut bridge = Library::start(&source, &target, 1, Obedient)?;
    bridge.ready.wait_for(|ready| *ready).await?;
    sleep(Duration::from_millis(300)).await;
    bridge.stop().await?;

    target.receive_numbers(1).await?;
    assert_eq!(target.get(TARGET_QUEUE).await?, None);
    for number in ["1", "2"] {
        let (left, _) = source.receive_back().await?;
        assert_eq!(left, number.as_bytes());
    }
    Ok(())
}

#[tokio::test]
async fn gives_back_a_message_that_never_finishes_when_it_stops() -> Result<()> {
    let (source, target) = brokers(&strict_quorum_queue()).await?;
    let body = "wait for ever";
    source.send(body, BasicProperties::default()).await?;
    let mut bridge = Library::start(&source, &target, 1, Obedient)?;
    bridge.ready.wait_for(|ready| *ready).await?;
    sleep(Duration::from_millis(300)).await;
    bridge.stop().await?;

    let (left, properties) = source.receive_back().await?;
    assert_eq!(left, body.as_bytes());
    let headers = properties.headers().clone().unwrap_or_default();
    let failed_deliveries = headers.inner().get("x-delivery-count");
    assert_eq!(failed_deliveries, None);
    Ok(())
}

#[tokio::test]
async fn a_failed_message_does_not_take_others_back() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    // The first one is still on its way when the second one is put back.
    source.send("slow", BasicProperties::default()).await?;
    source.send("fail", BasicProperties::default()).await?;
    let bridge = Library::start(&source, &target, 2, Obedient)?;
    assert_eq!(target.receive_text().await?, "slow");
    sleep(Duration::from_secs(2)).await;
    bridge.stop().await?;
    assert_eq!(target.get(TARGET_QUEUE).await?, None);
    let (left, _) = source.receive_back().await?;
    assert_eq!(left, b"fail");
    assert_eq!(source.get(SOURCE_QUEUE).await?, None);
    Ok(())
}

#[tokio::test]
async fn is_not_ready_after_a_panic() -> Result<()> {
    let (source, target) = brokers_with_target().await?;
    let mut bridge = Library::start(&source, &target, 1, Obedient)?;
    bridge.ready.wait_for(|ready| *ready).await?;
    source.send("panic", BasicProperties::default()).await?;
    assert!(timeout(DEADLINE, bridge.bridge).await?.is_err());
    assert!(!*bridge.ready.borrow());
    Ok(())
}

#[tokio::test]
async fn a_bad_configuration_ends_the_bridge() -> Result<()> {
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

/// The image has to be built first:
///
/// ```bash
/// podman build -t localhost/amqp-bridge:test .
/// AMQP_BRIDGE_IMAGE=localhost/amqp-bridge:test cargo test -- --ignored
/// ```
#[tokio::test]
#[ignore = "needs AMQP_BRIDGE_IMAGE"]
async fn the_container_image_forwards_and_stops() -> Result<()> {
    let image = std::env::var("AMQP_BRIDGE_IMAGE")?;
    let (name, tag) = image.rsplit_once(':').ok_or("a name with a tag")?;
    let id = std::process::id();
    let network = format!("amqp-bridge-test-{id}");
    let [source_name, target_name] = ["source", "target"].map(|role| format!("{role}-{id}"));
    let broker = async |name: &str| {
        Broker::start(|| {
            Broker::image()
                .with_network(network.as_str())
                .with_container_name(name)
        })
        .await
    };
    let (source, target) = tokio::try_join!(broker(&source_name), broker(&target_name))?;
    source.declare_queue(SOURCE_QUEUE, &[]).await?;
    target.declare_exchange(ExchangeKind::Direct).await?;
    target.bind_target(&[], &[]).await?;

    let bridge = GenericImage::new(name, tag)
        .with_exposed_port(8080.tcp())
        .with_network(network.as_str())
        .with_env_var("SOURCE_DSN", dsn(&source_name))
        .with_env_var("SOURCE_QUEUE", SOURCE_QUEUE)
        .with_env_var("TARGET_DSN", dsn(&target_name))
        .with_env_var("TARGET_EXCHANGE", EXCHANGE)
        .with_env_var("TARGET_ROUTING_KEY", KEY)
        .start()
        .await?;
    let health = SocketAddr::from((Ipv4Addr::LOCALHOST, bridge.get_host_port_ipv4(8080).await?));
    wait_for_ready(health, 200).await?;
    source.send_numbers(3).await?;
    target.receive_numbers(3).await?;
    assert_eq!(target.get(TARGET_QUEUE).await?, None);

    let start = Instant::now();
    bridge.stop().await?;
    assert!(start.elapsed() < Duration::from_secs(3), "killed");
    assert_eq!(bridge.exit_code().await?, Some(0));
    Ok(())
}
