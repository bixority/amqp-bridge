use crate::error::{BridgeError, Result};
use lapin::types::ShortString;
use lapin::uri::AMQPUri;
use std::fmt::Display;
use std::num::NonZeroU16;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Config {
    pub health_service_addr: String,
    pub health_service_port: u16,
    pub source_dsn: AMQPUri,
    pub source_queue: ShortString,
    pub target_dsn: AMQPUri,
    pub target_exchange: ShortString,
    pub target_routing_key: ShortString,
    /// How many messages may be on their way at the same time. Only 1 keeps their order.
    pub prefetch: NonZeroU16,
}

impl Config {
    /// Build a configuration from environment variables.
    ///
    /// Required variables: `SOURCE_DSN`, `TARGET_DSN`.
    /// Optional variables: `SOURCE_QUEUE`, `TARGET_EXCHANGE`, `TARGET_ROUTING_KEY`,
    /// `PREFETCH`, `HEALTH_SERVICE_PORT`, `HEALTH_SERVICE_ADDR`.
    ///
    /// # Errors
    /// Returns an error if a required variable is missing or a value is not valid.
    pub fn from_env() -> Result<Self> {
        Self::from_get_var(|name| std::env::var(name).ok())
    }

    fn from_get_var(get_var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let required =
            |name| get_var(name).ok_or_else(|| BridgeError::Config(format!("{name} is not set")));
        let or_default = |name, default: &str| get_var(name).unwrap_or_else(|| default.to_owned());
        // AMQP allows 255 bytes.
        let short = |name, default: &str| {
            ShortString::try_new(or_default(name, default))
                .map_err(|reason| BridgeError::Config(format!("{name}: {reason}")))
        };
        // An empty exchange name is valid, an empty number is a variable left blank.
        let number = |name| get_var(name).filter(|value| !value.is_empty());

        Ok(Self {
            source_dsn: parse("SOURCE_DSN", &required("SOURCE_DSN")?)?,
            source_queue: short("SOURCE_QUEUE", "old")?,
            target_dsn: parse("TARGET_DSN", &required("TARGET_DSN")?)?,
            target_exchange: short("TARGET_EXCHANGE", "new_xchg")?,
            target_routing_key: short("TARGET_ROUTING_KEY", "update")?,
            prefetch: number("PREFETCH")
                .map_or(Ok(NonZeroU16::MIN), |value| parse("PREFETCH", &value))?,
            health_service_addr: or_default("HEALTH_SERVICE_ADDR", "0.0.0.0"),
            health_service_port: number("HEALTH_SERVICE_PORT")
                .map_or(Ok(8080), |value| parse("HEALTH_SERVICE_PORT", &value))?,
        })
    }
}

/// The error names the variable and not its value, which can hold a password.
fn parse<T: FromStr<Err: Display>>(name: &str, value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|reason| BridgeError::Config(format!("{name}: {reason}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DSNS: [(&str, &str); 2] = [("SOURCE_DSN", "amqp://src"), ("TARGET_DSN", "amqp://dst")];

    fn config(variables: &[(&str, &str)]) -> Result<Config> {
        Config::from_get_var(|name| {
            let (_, value) = variables.iter().rfind(|(key, _)| *key == name)?;
            Some((*value).to_owned())
        })
    }

    fn with_dsns(variables: &[(&str, &str)]) -> Result<Config> {
        config(&[&DSNS, variables].concat())
    }

    fn message(result: Result<Config>) -> String {
        result.expect_err("an error").to_string()
    }

    #[test]
    fn both_dsns_are_required() {
        assert_eq!(
            message(config(&[])),
            "Configuration error: SOURCE_DSN is not set"
        );
        assert_eq!(
            message(config(&DSNS[..1])),
            "Configuration error: TARGET_DSN is not set"
        );
    }

    #[test]
    fn the_rest_has_defaults() -> Result<()> {
        let config = with_dsns(&[("PREFETCH", ""), ("HEALTH_SERVICE_PORT", "")])?;
        assert_eq!(config.source_dsn.authority.host, "src");
        assert_eq!(config.target_dsn.authority.host, "dst");
        assert_eq!(config.source_queue.as_str(), "old");
        assert_eq!(config.target_exchange.as_str(), "new_xchg");
        assert_eq!(config.target_routing_key.as_str(), "update");
        assert_eq!(config.prefetch.get(), 1);
        assert_eq!(config.health_service_port, 8080);
        assert_eq!(config.health_service_addr, "0.0.0.0");
        Ok(())
    }

    #[test]
    fn variables_replace_the_defaults() -> Result<()> {
        let config = with_dsns(&[
            ("SOURCE_QUEUE", "q1"),
            ("TARGET_EXCHANGE", ""),
            ("TARGET_ROUTING_KEY", "rk1"),
            ("PREFETCH", "50"),
            ("HEALTH_SERVICE_PORT", "9000"),
            ("HEALTH_SERVICE_ADDR", "127.0.0.1"),
        ])?;
        assert_eq!(config.source_queue.as_str(), "q1");
        assert_eq!(config.target_exchange.as_str(), "");
        assert_eq!(config.target_routing_key.as_str(), "rk1");
        assert_eq!(config.prefetch.get(), 50);
        assert_eq!(config.health_service_port, 9000);
        assert_eq!(config.health_service_addr, "127.0.0.1");
        Ok(())
    }

    #[test]
    fn bad_values_are_errors() {
        let long = "x".repeat(256);
        for (name, value) in [
            ("SOURCE_QUEUE", long.as_str()),
            ("TARGET_EXCHANGE", &long),
            ("TARGET_ROUTING_KEY", &long),
            ("PREFETCH", "0"),
            ("PREFETCH", "65536"),
            ("HEALTH_SERVICE_PORT", "http"),
        ] {
            let message = message(with_dsns(&[(name, value)]));
            assert!(message.contains(name), "{message}");
        }
    }

    #[test]
    fn a_bad_dsn_is_reported_without_its_password() {
        for dsn in [
            "amqp://user:sec#ret@host",
            "amqp://user:sec/ret@host",
            "amqp://user:secret@host:port",
            "http://user:secret@host",
            "user:secret@host",
        ] {
            let message = message(config(&[("SOURCE_DSN", dsn)]));
            assert!(message.contains("SOURCE_DSN: "), "{message}");
            assert!(!message.contains("sec"), "{message}");
        }
    }
}
