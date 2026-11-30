//! Forwards `tracing` events from the core and glue to `switch_log_printf`, tagging lines with a
//! `session` UUID when present.

use std::fmt::Write;

use tracing::field::Field;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;

/// Installs the global `tracing` subscriber that forwards log events to FreeSWITCH.
pub fn install() {
    // Ignore errors when reloaded without the shared library being unmapped in between.
    let _ =
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(FreeswitchLog));
}

#[derive(Debug)]
struct FreeswitchLog;

impl<S: Subscriber> Layer<S> for FreeswitchLog {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut line = Line::default();
        event.record(&mut line);
        let meta = event.metadata();
        // `tracing` has no level above ERROR; target `"crit"` maps contained panics to LOG_CRIT.
        let level = match *meta.level() {
            _ if meta.target() == "crit" => freeswitch::LOG_CRIT,
            Level::ERROR => freeswitch::LOG_ERROR,
            Level::WARN => freeswitch::LOG_WARNING,
            Level::INFO => freeswitch::LOG_INFO,
            Level::DEBUG | Level::TRACE => freeswitch::LOG_DEBUG,
        };
        let text = line.format();
        freeswitch::log(
            level,
            line.session.as_deref(),
            meta.file().unwrap_or("mod_audio_fork"),
            meta.line().unwrap_or(0),
            &text,
        );
    }
}

#[derive(Debug, Default)]
struct Line {
    message: String,
    fields: String,
    session: Option<String>,
}

impl Line {
    fn format(&self) -> String {
        if self.fields.is_empty() {
            self.message.clone()
        } else if self.message.is_empty() {
            self.fields.trim_start().to_string()
        } else {
            format!("{}{}", self.message, self.fields)
        }
    }
}

impl tracing::field::Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "session" => self.session = Some(format!("{value:?}")),
            name => {
                let _ = write!(self.fields, " {name}={value:?}");
            }
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "session" => self.session = Some(value.to_string()),
            _ => self.record_debug(field, &value),
        }
    }
}
