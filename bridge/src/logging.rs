//! Forwards the engine's `tracing` messages to the app, which writes them to the
//! unified log, so that `log show` can tell what a running app did and why, such
//! as what made it rescan. Messages below `INFO` are not formatted at all.
use std::{
    ffi::{CString, c_char},
    fmt::{Debug, Write},
};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    Layer,
    filter::LevelFilter,
    layer::{Context, SubscriberExt},
};

/// Receives each message with its level: 0 error, 1 warning, 2 info. It is
/// called on whichever thread logs, so it must be thread-safe.
pub type LogHandler = extern "C" fn(level: u8, message: *const c_char);

struct Forward(LogHandler);

impl<S: Subscriber> Layer<S> for Forward {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut text = Message::default();
        event.record(&mut text);
        let level = match *event.metadata().level() {
            Level::ERROR => 0,
            Level::WARN => 1,
            Level::INFO => 2,
            Level::DEBUG => 3,
            Level::TRACE => 4,
        };
        let message = text.message + &text.fields;
        if let Ok(message) = CString::new(message.replace('\0', "")) {
            (self.0)(level, message.as_ptr());
        }
    }
}

/// The message followed by any other fields as ` name=value`.
#[derive(Default)]
struct Message {
    message: String,
    fields: String,
}

impl Visit for Message {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value}", field.name());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
}

/// Sends engine messages to `handler`, which must stay callable from any thread
/// for the rest of the process. Only the first call installs a handler.
#[unsafe(no_mangle)]
pub extern "C" fn cn_set_log_handler(handler: LogHandler) {
    let subscriber = tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(Forward(handler));
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        ffi::{CStr, c_char},
        sync::{Mutex, Once},
    };

    static LOGGED: Mutex<Vec<(u8, String)>> = Mutex::new(Vec::new());

    extern "C" fn record(level: u8, message: *const c_char) {
        let message = unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned();
        LOGGED.lock().unwrap().push((level, message));
    }

    /// Installs a handler that keeps every message, once per test process, and
    /// returns the messages logged so far that contain `text`.
    pub(crate) fn logged(text: &str) -> Vec<(u8, String)> {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| super::cn_set_log_handler(record));
        LOGGED
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, message)| message.contains(text))
            .cloned()
            .collect()
    }

    #[test]
    fn messages_reach_the_handler_with_their_level_and_fields() {
        logged("");
        tracing::warn!(paths = 3, "forwarding check {}", "one");
        tracing::info!("forwarding check two");
        tracing::debug!("forwarding check three");
        assert_eq!(
            logged("forwarding check"),
            [
                (1, "forwarding check one paths=3".to_string()),
                (2, "forwarding check two".to_string()),
            ]
        );
    }
}
