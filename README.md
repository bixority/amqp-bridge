# AMQP Message Bridge

A service that moves messages from a queue on one AMQP broker to an exchange on another.
Also available as a library, so that other programs can change the messages on their way.

- A message is acknowledged at the source only after the target has confirmed it.
- A message that the target does not take stays in the source queue and is tried again.
- Reconnects every 5 seconds after a connection is lost.
- Health endpoints for containers, JSON logs in the format of Python loggers.

## Quick start

You need Rust 1.100 or newer and two AMQP brokers. Of RabbitMQ, the latest release is supported.

```bash
git clone https://github.com/bixority/amqp-bridge
cd amqp-bridge
cargo build --release

SOURCE_DSN=amqp://user:password@source-host:5672/%2f \
TARGET_DSN=amqp://user:password@target-host:5672/%2f \
./target/release/amqp-bridge
```

`make release` builds a static Linux binary, `target/amqp-bridge`. It needs the musl target and `musl-tools`.

## Configuration

| Variable | Default | |
|---|---|---|
| `SOURCE_DSN` | required | Broker to read from |
| `SOURCE_QUEUE` | `old` | Must exist |
| `TARGET_DSN` | required | Broker to write to |
| `TARGET_EXCHANGE` | `new_xchg` | Must exist. Empty is the default exchange |
| `TARGET_ROUTING_KEY` | `update` | |
| `PREFETCH` | `1` | How many messages are on their way at the same time. Limited by the channels that the target allows for a connection, 256 by default in RabbitMQ. Must not be higher than `max-channels`, if that limit is set for the user at the target |
| `HEALTH_SERVICE_ADDR` | `0.0.0.0` | |
| `HEALTH_SERVICE_PORT` | `8080` | |
| `LOG_FORMAT` | `json` | `pretty` for a format that is easier to read |
| `RUST_LOG` | `info` | `error`, `warn`, `info`, `debug` or `trace` |

The virtual host is the part of a DSN after the slash. The default one is `/%2f`, or no slash at all; a DSN that
ends with `/` names a virtual host without a name. Special characters in a password must be escaped, for example
`/` as `%2F`.

The bridge does not start with a configuration that is not valid.

## Delivery

```text
source queue → receive → transform → publish → confirmed by the target → acknowledge
```

**No loss.** The bridge acknowledges a message only when the target broker has confirmed that it is in a queue. In all
other cases the message goes back to the source queue. How safe a confirmed message is depends on the target: a
message that is not persistent, or a queue that is not durable, does not survive a restart of that broker.

**Duplicates are possible.** If a connection is lost between the confirmation and the acknowledgement, the message is
sent again. If the exchange routes to several queues and one of them refuses the message, the others get a copy with
every try. Consumers should expect that.

**Messages the target does not take** stay in the source queue and are tried again after a second. Meanwhile `/ready`
answers 503. This happens when no queue is bound for the routing key, a target queue is full and refuses messages, the
exchange does not exist, the message is too large for the target, or a transformer fails.

A message that can never be delivered is tried for ever. To give up at some point, set a message TTL and a dead letter
exchange for the source queue.

**Order and speed.** With `PREFETCH=1` messages keep their order, and each one waits until the one before is
acknowledged. The time to reach the brokers then limits the speed. A higher value is faster but does not keep the order,
and lets messages pass one that is not deliverable. As many undeliverable messages as `PREFETCH` allows stop the rest.

## Health endpoints

| Path | 200 | 503 |
|---|---|---|
| `/healthz` | The process runs | |
| `/startup` | The process runs | |
| `/ready` | Messages can flow | Not connected, the target did not take the last message, or it has not answered for 5 seconds |

`/healthz` does not depend on the brokers, because a restart of the bridge does not repair them.

## Logs

Each line is a JSON object with `timestamp`, `level`, `logger`, `message` and the fields of the event. The cause of a
failure is in `error`. The log contains the first 200 bytes of every text message at the level `info`; `RUST_LOG=warn`
switches that off. DSNs are not logged.

## Containers

```bash
podman build -t amqp-bridge .
podman run -d \
  -e SOURCE_DSN="amqp://user:password@source-host:5672/%2f" \
  -e TARGET_DSN="amqp://user:password@target-host:5672/%2f" \
  -p 8080:8080 \
  amqp-bridge
```

`podman compose up --build` starts the bridge with two brokers to try it out. Messages for `queue_a` on
port 5671 arrive in `queue_b` on port 5672. To use other settings, copy `.env.template` to `.env`.

## Library

```bash
cargo add amqp-bridge
cargo add tokio --features macros,rt
```

A transformer gets every message before it is published:

```rust,no_run
use amqp_bridge::{
    BridgeResult, Config, LogFormat, Message, MessageTransformer, TransformError, init_logging,
    run_with_ctrl_c,
};

struct Uppercase;

impl MessageTransformer for Uppercase {
    async fn transform(&self, mut message: Message) -> Result<Message, TransformError> {
        message.data.make_ascii_uppercase();
        Ok(message)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> BridgeResult<()> {
    init_logging(LogFormat::from_env());
    let config = Config::from_env()?;
    run_with_ctrl_c(&config, &Uppercase).await
}
```

- `PassThrough` is the transformer that changes nothing.
- `run_bridge_until` ends with a future of yours instead of a signal.
- `run_with_recovery` runs without the health server, for programs that have their own.
- The types of `message.properties` are in `amqp_bridge::lapin`.

### Changes in 0.4

For a running bridge:

- A message that matches no queue at the target was dropped. Now it stays in the source queue, and with `PREFETCH=1`
  the messages behind it wait.
- A value that is not valid ends the program. Before, a bad `HEALTH_SERVICE_PORT` meant 8080.
- `/healthz` and `/startup` always answer 200. Only `/ready` depends on the brokers.
- Only `LOG_FORMAT=pretty` selects the format for people. Before, every value except `json` did.
- In the log, `error` replaces `exc_type`, `exc_value` and `exc_traceback`, and `preview` is always a string. Failures
  are the events `bridge_failed` and `message_failed`.

For a program that uses the library:

- A transformer owns the message and is a plain `async fn`: no `async_trait`, no lifetimes. It can return any error.
- The functions borrow the configuration and the transformer. Pass `&PassThrough` instead of `None`.
- The DSNs in `Config` are parsed (`"amqp://…".parse()`), names are `lapin::types::ShortString`, and `prefetch` is new.
- `watch::Sender<bool>` replaces the shared health state.

## Development

```bash
cargo test
```

The end-to-end tests start RabbitMQ with [testcontainers](https://rust.testcontainers.org) and need Docker. With
Podman, start its socket first:

```bash
systemctl --user start podman.socket
export DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock
```

One test checks the container image and runs only when asked:

```bash
podman build -t localhost/amqp-bridge:test .
AMQP_BRIDGE_IMAGE=localhost/amqp-bridge:test cargo test -- --ignored
```

| File | |
|---|---|
| `src/main.rs` | The program |
| `src/lib.rs` | Public functions, reconnection loop |
| `src/bridge.rs` | One connection: receive, publish, acknowledge |
| `src/transform.rs` | Message and transformer |
| `src/conf.rs` | Configuration |
| `src/health.rs` | Health endpoints |
| `src/logging.rs` | Log format |
| `src/error.rs` | Errors |

## Troubleshooting

- `Cannot connect to the source broker`, or target: check host, port, user, password and virtual host. The reason
  follows in the same line.
- `Cannot consume from the source queue`: the queue does not exist, or the user may not read from it.
- `NO_ROUTE`: no queue is bound to the target exchange for the routing key.
- `NOT_FOUND - no exchange`: create the target exchange.
