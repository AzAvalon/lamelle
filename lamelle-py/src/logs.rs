//! The library's events in Python's `logging`: an event of target `lamelle_core::store::fetch` is a
//! record of the logger `lamelle.store.fetch`, with the event's message, file and line.
//!
//! Python decides what is shown: each record is checked with the logger's `isEnabledFor`. The
//! library's events reach Python from DEBUG, those of the libraries under it (object_store,
//! HTTP) from WARN.
//!
//! Before it takes the GIL, an event of lamelle is dropped when it is below the lowest level any
//! `lamelle` logger took when last read. That level is read again, with the GIL already held,
//! when the module is imported, when an engine is made and at each open: a level lowered later
//! (`logging.basicConfig(level=logging.DEBUG)` after the opens) applies from the next engine or
//! open. Raising a level needs no refresh: `isEnabledFor` drops the record.

use std::{
    fmt,
    sync::atomic::{AtomicU8, Ordering},
};

use pyo3::{prelude::*, types::PyTuple};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    level_filters::LevelFilter,
    span,
};

/// Sends every event it lets through to `logging`.
struct ToLogging {
    /// The lowest `logging` level a `lamelle` logger took when last read (`refresh`): lamelle's
    /// events below it are dropped without the GIL. 0 (every level) until the first read.
    lamelle_min: AtomicU8,
}

impl ToLogging {
    /// Reads the lowest effective level of the `lamelle` loggers that exist, and
    /// `logging.disable`'s level.
    fn read_min(py: Python<'_>) -> PyResult<u8> {
        let logging = py.import("logging")?;
        let mut min = logging
            .call_method1("getLogger", ("lamelle",))?
            .call_method0("getEffectiveLevel")?
            .extract::<i64>()?;
        let logger_type = logging.getattr("Logger")?;
        let manager = logging.getattr("root")?.getattr("manager")?;
        // a copy: another thread may add a logger while `getEffectiveLevel` runs
        let loggers = manager.getattr("loggerDict")?.call_method0("copy")?;
        for item in loggers.call_method0("items")?.try_iter()? {
            let (name, logger): (String, Bound<'_, PyAny>) = item?.extract()?;
            if name.starts_with("lamelle.") && logger.is_instance(&logger_type)? {
                let level = logger.call_method0("getEffectiveLevel")?.extract::<i64>()?;
                min = min.min(level);
            }
        }
        // `logging.disable(n)` drops every record at `n` and below
        let disabled = manager.getattr("disable")?.extract::<i64>()?;
        min = min.max(disabled.saturating_add(1));
        Ok(u8::try_from(min.max(0)).unwrap_or(u8::MAX))
    }
}

/// The message of an event.
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// `logging`'s number for `level`.
fn python_level(level: Level) -> u8 {
    match level {
        Level::ERROR => 40,
        Level::WARN => 30,
        Level::INFO => 20,
        Level::DEBUG => 10,
        Level::TRACE => 5,
    }
}

/// Whether `target` is lamelle's.
fn own(target: &str) -> bool {
    target == "lamelle_core" || target.starts_with("lamelle_core::")
}

/// The library's own events from DEBUG, the others from WARN.
fn wanted(meta: &Metadata<'_>) -> bool {
    let most = if own(meta.target()) {
        Level::DEBUG
    } else {
        Level::WARN
    };
    *meta.level() <= most
}

/// Hands one record to the logger of `target`, when that logger takes `level`.
fn handle(py: Python<'_>, meta: &Metadata<'_>, message: String) -> PyResult<()> {
    // The implementation crate changed names; Python logging filters did not.
    let target = meta.target();
    let name = if own(target) {
        target.replacen("lamelle_core", "lamelle", 1)
    } else {
        target.to_owned()
    }
    .replace("::", ".");
    let level = python_level(*meta.level());
    let logger = py.import("logging")?.call_method1("getLogger", (&name,))?;
    // `handle` does not check the logger's level, and the check saves the record
    if !logger.call_method1("isEnabledFor", (level,))?.is_truthy()? {
        return Ok(());
    }
    let none = py.None();
    let record = logger.call_method1(
        "makeRecord",
        (
            name,
            level,
            meta.file(),
            meta.line().unwrap_or_default(),
            message,
            PyTuple::empty(py),
            &none,
            &none,
            &none,
        ),
    )?;
    logger.call_method1("handle", (record,))?;
    Ok(())
}

impl Subscriber for ToLogging {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        wanted(meta)
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if own(meta.target())
            && python_level(*meta.level()) < self.lamelle_min.load(Ordering::Relaxed)
        {
            return;
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        // not during the interpreter's shutdown, nor before it starts
        let _ = Python::try_attach(|py| {
            // an exception raised before this event stays the one the caller sees
            let before = PyErr::take(py);
            if let Err(e) = handle(py, meta, message.0) {
                e.write_unraisable(py, None);
            }
            if let Some(e) = before {
                e.restore(py);
            }
        });
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Sends the events of this process to `logging`. One subscriber per process: a second import
/// (another interpreter) keeps the first.
pub(crate) fn forward(py: Python<'_>) {
    let _ = tracing::subscriber::set_global_default(ToLogging {
        lamelle_min: AtomicU8::new(0),
    });
    refresh(py);
}

/// Reads the `lamelle` loggers' lowest level again (see the module's comment). A failed read
/// keeps every level.
pub(crate) fn refresh(py: Python<'_>) {
    tracing::dispatcher::get_default(|dispatch| {
        if let Some(to) = dispatch.downcast_ref::<ToLogging>() {
            let min = ToLogging::read_min(py).unwrap_or(0);
            to.lamelle_min.store(min, Ordering::Relaxed);
        }
    });
}
