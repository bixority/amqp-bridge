use serde::ser::{SerializeMap, Serializer};
use std::fmt::{self, Display};
use tracing::{Event, Level, Subscriber};
use tracing_serde::SerdeMapVisitor;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    PythonJson,
    Pretty,
}

impl LogFormat {
    /// `LOG_FORMAT=pretty` selects the format for people, everything else JSON.
    #[must_use]
    pub fn from_env() -> Self {
        Self::parse(&std::env::var("LOG_FORMAT").unwrap_or_default())
    }

    fn parse(name: &str) -> Self {
        if name.eq_ignore_ascii_case("pretty") {
            Self::Pretty
        } else {
            Self::PythonJson
        }
    }
}

/// Writes each event as one JSON object per line: `timestamp`, `level` (with the
/// level names of Python's `logging` module), `logger`, `message` and the fields
/// of the event. Values recorded with `%` or `?` are always strings.
struct PythonJsonFormatter;

impl<S, N> FormatEvent<S, N> for PythonJsonFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        write_event(&mut writer, event).map_err(|_| fmt::Error)?;
        writer.write_char('\n')
    }
}

fn write_event(writer: &mut Writer<'_>, event: &Event<'_>) -> serde_json::Result<()> {
    let metadata = event.metadata();
    let level = match *metadata.level() {
        Level::ERROR => "ERROR",
        Level::WARN => "WARNING",
        Level::INFO => "INFO",
        Level::DEBUG | Level::TRACE => "DEBUG",
    };

    let mut json = serde_json::Serializer::new(IoWriter(writer));
    let mut map = json.serialize_map(None)?;
    map.serialize_entry("timestamp", &format_args!("{Now}"))?;
    map.serialize_entry("level", level)?;
    map.serialize_entry("logger", metadata.target())?;

    let mut fields = SerdeMapVisitor::new(map);
    event.record(&mut fields);
    fields.finish()
}

struct Now;

impl Display for Now {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        SystemTime.format_time(&mut Writer::new(f))
    }
}

/// Lets `serde_json`, which wants an `io::Write`, write into a `Writer`.
struct IoWriter<'a, 'w>(&'a mut Writer<'w>);

impl std::io::Write for IoWriter<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = std::str::from_utf8(buf).map_err(std::io::Error::other)?;
        self.0.write_str(text).map_err(std::io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Initialize the tracing subscriber based on the desired format.
///
/// `RUST_LOG` selects what is logged. Without it that is `info`.
///
/// Do not name the field of an event `timestamp`, `level` or `logger`: the JSON line
/// would have that key twice.
pub fn init_logging(format: LogFormat) {
    let filter = EnvFilter::builder()
        .with_default_directive(Level::INFO.into())
        .from_env_lossy();
    let subscriber = tracing_subscriber::fmt().with_env_filter(filter);

    match format {
        LogFormat::PythonJson => subscriber.event_format(PythonJsonFormatter).init(),
        LogFormat::Pretty => subscriber
            .pretty()
            .with_file(false)
            .with_line_number(false)
            .init(),
    }

    // A misspelled level is taken for the name of a module, which leaves the
    // rest without any log.
    if !tracing::enabled!(Level::ERROR) {
        eprintln!("RUST_LOG switches off the log of amqp-bridge, errors included");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing::{error, info, trace, warn};
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The line the real formatter writes for `event`, without its timestamp.
    fn logged(event: fn()) -> Value {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let layer = tracing_subscriber::fmt::layer()
            .event_format(PythonJsonFormatter)
            .with_writer(move || writer.clone());
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), event);

        let bytes = buffer.0.lock().expect("lock").clone();
        let text = String::from_utf8(bytes).expect("UTF-8");
        assert_eq!(text.matches('\n').count(), 1, "one line per event: {text}");
        let mut line: Value = serde_json::from_str(&text).expect("JSON");
        let timestamp = line
            .as_object_mut()
            .and_then(|line| line.remove("timestamp"));
        let timestamp = timestamp
            .as_ref()
            .and_then(Value::as_str)
            .expect("timestamp");
        assert_eq!(timestamp.len(), "2026-12-24T09:57:59.519578Z".len());
        line
    }

    fn expected(level: &str, message: &str) -> Value {
        json!({"level": level, "logger": module_path!(), "message": message})
    }

    #[test]
    fn only_pretty_is_not_json() {
        for name in ["pretty", "PRETTY"] {
            assert_eq!(LogFormat::parse(name), LogFormat::Pretty);
        }
        for name in ["", "json", "JSON", "typo"] {
            assert_eq!(LogFormat::parse(name), LogFormat::PythonJson);
        }
    }

    #[test]
    fn levels_have_python_names() {
        assert_eq!(logged(|| error!("x")), expected("ERROR", "x"));
        assert_eq!(logged(|| warn!("x")), expected("WARNING", "x"));
        assert_eq!(logged(|| info!("x")), expected("INFO", "x"));
        assert_eq!(logged(|| trace!("x")), expected("DEBUG", "x"));
    }

    #[test]
    fn messages_are_not_changed() {
        assert_eq!(
            logged(|| info!("\"a\"\n\u{1} {}", "\"b\"")),
            expected("INFO", "\"a\"\n\u{1} \"b\"")
        );
    }

    #[test]
    fn displayed_values_stay_strings() {
        for body in [r#"{"a":1}"#, "42", "1.10", "true", "null", "\"q\"", "text"] {
            BODY.set(body);
            let line = logged(|| info!(preview = %BODY.get(), "x"));
            assert_eq!(line["preview"], body);
        }
    }

    thread_local!(static BODY: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") });

    #[test]
    fn numbers_and_booleans_keep_their_type() {
        let line = logged(|| info!(i = -1, u = u64::MAX, f = 1.5, b = true, "x"));
        assert_eq!(line["i"], -1);
        assert_eq!(line["u"], u64::MAX);
        assert_eq!(line["f"], 1.5);
        assert_eq!(line["b"], true);
    }

    #[test]
    fn errors_are_plain_fields() {
        let line = logged(|| error!(error = %std::fmt::Error, "x"));
        assert_eq!(line["error"], std::fmt::Error.to_string());
    }
}
