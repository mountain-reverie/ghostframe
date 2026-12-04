// SPDX-License-Identifier: AGPL-3.0-or-later
//! Test support for tests that capture `tracing` output through a scoped
//! (thread-local) subscriber.

/// Keep tracing-core's dispatcher registry out of its "just one" mode for as
/// long as the returned value lives.
///
/// tracing-core caches each callsite's `Interest` globally. A callsite is
/// registered by whichever thread first executes it. While the registry
/// believes exactly one dispatcher exists (`Dispatchers::has_just_one`,
/// tracing-core `callsite.rs`), that registration asks only the *registering
/// thread's* current dispatcher (`Rebuilder::JustOne` -> `get_default`). In
/// a parallel suite that thread is usually another test with no subscriber,
/// the answer is `Interest::never()`, and it is cached for every thread.
/// The capturing test's own `set_default` cannot repair it: the callsite was
/// not registered yet when the cache was rebuilt, so the event is silently
/// skipped.
///
/// With two live dispatchers the registry takes the read-locked path and
/// combines the answer of every live dispatcher, the capturing test's
/// included, so the interest is at worst `sometimes` and each thread's own
/// `enabled` decides.
///
/// Call this BEFORE installing the capturing subscriber and bind it so it is
/// dropped AFTER the subscriber's guard (declare it first).
#[must_use = "bind it to a variable that outlives the capturing subscriber"]
pub(crate) fn pin_dispatcher_registry() -> tracing::Dispatch {
    tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
}

/// One event captured by [`captured`].
#[derive(Debug)]
pub(crate) struct Line {
    pub level: String,
    pub target: String,
    pub message: String,
    pub total: Option<u64>,
    /// Every field of the event, as logged (`message` included).
    pub fields: serde_json::Value,
}

#[derive(Default, Clone)]
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Run `f` under a JSON subscriber at `filter`; the events it logged.
pub(crate) fn captured(filter: &str, f: impl FnOnce()) -> Vec<Line> {
    use tracing_subscriber::util::SubscriberInitExt;
    let cap = Capture::default();
    let _pin = pin_dispatcher_registry();
    let guard = tracing_subscriber::fmt()
        .json()
        .with_writer(cap.clone())
        .with_target(true)
        .with_env_filter(filter)
        .set_default();
    f();
    drop(guard);
    let text = String::from_utf8(cap.0.lock().unwrap().clone()).expect("utf8");
    text.lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).expect("a JSON line");
            Line {
                level: v["level"].as_str().unwrap_or_default().to_string(),
                target: v["target"].as_str().unwrap_or_default().to_string(),
                message: v["fields"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                total: v["fields"]["total"].as_u64(),
                fields: v["fields"].clone(),
            }
        })
        .collect()
}

/// Run `f` under the plain (non-JSON) formatter at `filter`: every event as one
/// line, `LEVEL target: message field=value ...`, the fields in the order the
/// event declared them. No timestamps and no colours, so the text is a function
/// of what was logged. Where the order and the exact rendering of the fields
/// matter (the journal lines the e2e and the docs parse), not the parsed
/// [`Line`]s of [`captured`], whose JSON object sorts its keys.
pub(crate) fn captured_text(filter: &str, f: impl FnOnce()) -> String {
    use tracing_subscriber::util::SubscriberInitExt;
    let cap = Capture::default();
    let _pin = pin_dispatcher_registry();
    let guard = tracing_subscriber::fmt()
        .with_writer(cap.clone())
        .with_ansi(false)
        .without_time()
        .with_target(true)
        .with_env_filter(filter)
        .set_default();
    f();
    drop(guard);
    let bytes = cap.0.lock().unwrap().clone();
    String::from_utf8(bytes).expect("utf8")
}
