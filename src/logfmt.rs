//! [A] Python `logging` reproduction.
//!
//! Spec: risk-io.md §3 (setup, exact line layout, exceptions, consumers), INDEX.md §4 hazard 13,
//! engine-1.md §9 (catalogue), engine-3.md §17 (catalogue). Python: main.py:34-52.
//!
//! Line layout: `HH:MM:SS.mmm LEVEL__ name: message` = `"%(asctime)s.%(msecs)03d %(levelname)-7s %(name)s: %(message)s"`
//! with `datefmt="%H:%M:%S"` in box-local time (box TZ = Etc/UTC), milliseconds TRUNCATED, level padded
//! to 7 (`CRITICAL` is 8, unpadded). Root level INFO (DEBUG dropped). UTF-8 (em dash U+2014, Chinese).
//!
//! Sinks: LIVE mode -> stderr (systemd appends to logs/console-TKN.log, exactly like Python).
//! SHADOW mode -> `<log-dir>/engine-rs-<SYM>.log` (never stderr->console-*.log; alerts.py tails that glob).
//!
//! Format strings are copied verbatim from the Python source and rendered by
//! [`crate::pyfmt::percent_format`]. Use the macros: `log_info!(names::ENGINE, "[ARB] %s: ...", a, b)`.

use crate::pyfmt::PyArg;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Python logging levels used by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

impl Level {
    /// `%(levelname)-7s`: `DEBUG  `, `INFO   `, `WARNING`, `ERROR  `, `CRITICAL`.
    pub fn padded(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG  ",
            Level::Info => "INFO   ",
            Level::Warning => "WARNING",
            Level::Error => "ERROR  ",
            Level::Critical => "CRITICAL",
        }
    }
    /// `getattr(logging, level, logging.INFO)` on an upper-cased config string (config.py:595, main.py:36).
    pub fn from_config(s: &str) -> Level {
        match s {
            // `logging.NOTSET` (0) on the root logger lets every record through, like DEBUG here.
            "DEBUG" | "NOTSET" => Level::Debug,
            "WARNING" | "WARN" => Level::Warning,
            "ERROR" => Level::Error,
            "CRITICAL" | "FATAL" => Level::Critical,
            _ => Level::Info,
        }
    }
}

/// Logger names that appear in the engine output (risk-io.md §3.2).
pub mod names {
    pub const ENGINE: &str = "engine";
    pub const HL: &str = "hl";
    pub const LIGHTER: &str = "lighter";
    pub const FEEDS: &str = "feeds";
    pub const RECORDER: &str = "recorder";
    pub const TELEMETRY: &str = "telemetry";
    pub const ROOT: &str = "root";
    /// Rust-only lines (shadow simulation, mirror). Never emitted in LIVE mode.
    pub const SHADOW: &str = "shadow";
}

/// Where log lines go.
#[derive(Debug, Clone)]
pub enum Sink {
    /// LIVE mode, like Python `StreamHandler()` (stderr).
    Stderr,
    /// SHADOW mode: append to this file (created with parents). Must be inside `--log-dir`.
    File(PathBuf),
    /// Tests: keep lines in memory (see [`capture_take`]).
    Memory,
}

/// Global logging state (one per process, like Python's root logger + its single handler).
struct LogState {
    sink: Sink,
    min_level: Level,
    file: Option<File>,
}

static STATE: Mutex<Option<LogState>> = Mutex::new(None);

/// Lines written to `Sink::Memory` (global; drained by [`capture_take`] when this thread is not capturing).
static MEMORY: Mutex<Vec<String>> = Mutex::new(Vec::new());

thread_local! {
    /// Per-thread capture buffer for tests (`None` = not capturing).
    static CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

fn lock_state() -> std::sync::MutexGuard<'static, Option<LogState>> {
    // A panic while holding the lock must not silence logging forever.
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Install the global sink and root level. Call once from `main` before anything logs.
/// Also the equivalent of `logging.getLogger("websockets").setLevel(WARNING)` (nothing to do in Rust).
/// `Sink::File`: parents are created (`os.makedirs(dirname, exist_ok=True)`) and the file is opened in
/// append mode immediately (Python `FileHandler(delay=False)`, mode `"a"`).
pub fn init(sink: Sink, min_level: Level) -> std::io::Result<()> {
    let file = match &sink {
        Sink::File(p) => {
            if let Some(d) = p.parent() {
                if !d.as_os_str().is_empty() {
                    std::fs::create_dir_all(d)?;
                }
            }
            Some(OpenOptions::new().create(true).append(true).open(p)?)
        }
        _ => None,
    };
    *lock_state() = Some(LogState { sink, min_level, file });
    Ok(())
}

/// Current root level (INFO when [`init`] was never called).
pub fn min_level() -> Level {
    lock_state().as_ref().map(|s| s.min_level).unwrap_or(Level::Info)
}

/// `logger.isEnabledFor(level)` on the root level.
pub fn enabled(level: Level) -> bool {
    level >= min_level()
}

/// Render one record line without the trailing newline: `HH:MM:SS.mmm LEVEL__ name: msg`.
/// `ts` is wall-clock seconds (clock::now()); time is box-local, ms truncated (`%03d` of the fraction).
/// Python 3.12 `LogRecord`: `msecs = int((ct - int(ct)) * 1000)`; `asctime` from `time.localtime(ct)`.
pub fn format_line(ts: f64, level: Level, logger: &str, msg: &str) -> String {
    let (h, m, s, ms) = crate::clock::local_hms_ms(ts);
    format!("{:02}:{:02}:{:02}.{:03} {} {}: {}", h, m, s, ms, level.padded(), logger, msg)
}

/// Write already-formatted text (one or more lines, without the final newline) to the sink and/or the
/// thread's capture buffer. I/O errors are swallowed (Python `Handler.handleError` prints to stderr and
/// carries on; we cannot do better).
fn write_record(text: &str) {
    let captured = CAPTURE.with(|c| {
        let mut c = c.borrow_mut();
        match c.as_mut() {
            Some(buf) => {
                buf.extend(text.split('\n').map(|l| l.to_string()));
                true
            }
            None => false,
        }
    });
    let mut st = lock_state();
    let line = format!("{}\n", text);
    match st.as_mut() {
        Some(LogState { sink: Sink::File(_), file: Some(f), .. }) => {
            let _ = f.write_all(line.as_bytes());
        }
        Some(LogState { sink: Sink::Memory, .. }) => {
            if !captured {
                let mut m = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
                m.extend(text.split('\n').map(|l| l.to_string()));
            }
        }
        Some(LogState { sink: Sink::Stderr, .. }) | None => {
            if !captured {
                let _ = std::io::stderr().lock().write_all(line.as_bytes());
            }
        }
        Some(_) => {}
    }
}

/// Python logging's `handleError` output when `msg % args` raises (the record itself is dropped).
fn logging_error_block(fmt: &str, args: &[PyArg], err: &str) -> String {
    let exc = if err.starts_with("cannot convert float NaN") { "ValueError" } else { "TypeError" };
    format!(
        "--- Logging error ---\nTraceback (most recent call last):\n  File \"<rust>\", line 0, in <logging>\n{}: {}\nCall stack:\n  File \"<rust>\", line 0, in <logging>\nMessage: {}\nArguments: {}",
        exc,
        err,
        crate::pyfmt::repr_str(fmt),
        crate::pyfmt::repr_args_tuple(args)
    )
}

/// `LogRecord.getMessage()`: `msg % args` only when `args` is non-empty (so `"100%"` with no args is
/// printed verbatim, and `"%%"` stays `"%%"`).
// PY-QUIRK: risk-io.md §3 — logging applies `%` only if args are given.
fn get_message(fmt: &str, args: &[PyArg]) -> Result<String, String> {
    if args.is_empty() {
        Ok(fmt.to_string())
    } else {
        crate::pyfmt::try_percent_format(fmt, args)
    }
}

/// Emit `log.<level>(fmt, *args)` on logger `logger`. Filtered by the root level. Never panics on I/O
/// errors (Python logging swallows handler errors). A formatting error writes Python's
/// `--- Logging error ---` block instead of the record (debug builds panic on an argument-count
/// mismatch, which is a porting bug).
pub fn emit(level: Level, logger: &str, fmt: &str, args: &[PyArg]) {
    if !enabled(level) {
        return;
    }
    let ts = crate::clock::now();
    match get_message(fmt, args) {
        Ok(msg) => write_record(&format_line(ts, level, logger, &msg)),
        Err(e) => {
            debug_assert!(
                !(e.starts_with("not enough arguments") || e.starts_with("not all arguments")),
                "log format {:?} with {} args: {}",
                fmt,
                args.len(),
                e
            );
            write_record(&logging_error_block(fmt, args, &e));
        }
    }
}

/// `log.exception(fmt, *args)`: ERROR line, then a Python-shaped traceback block so the alert/watchdog
/// contract keeps working if Rust ever runs live (risk-io.md §3.3, Open question 3):
/// ```text
/// HH:MM:SS.mmm ERROR   engine: evaluate failed
/// Traceback (most recent call last):
///   File "<rust>", line 0, in <engine>
/// RustError: <err>
/// ```
pub fn emit_exception(logger: &str, err: &dyn std::fmt::Display, fmt: &str, args: &[PyArg]) {
    if !enabled(Level::Error) {
        return;
    }
    let ts = crate::clock::now();
    match get_message(fmt, args) {
        Ok(msg) => {
            let text = format!(
                "{}\nTraceback (most recent call last):\n  File \"<rust>\", line 0, in <{}>\nRustError: {}",
                format_line(ts, Level::Error, logger, &msg),
                logger,
                err
            );
            write_record(&text);
        }
        Err(e) => {
            debug_assert!(
                !(e.starts_with("not enough arguments") || e.starts_with("not all arguments")),
                "log format {:?} with {} args: {}",
                fmt,
                args.len(),
                e
            );
            write_record(&logging_error_block(fmt, args, &e));
        }
    }
}

/// `print(text, file=sys.stderr)` (main.py `config error: …` / `startup error: …`). In SHADOW mode the
/// same text is ALSO written to the shadow log file (stderr of a shadow process is not a console-*.log).
pub fn print_stderr(text: &str) {
    let line = format!("{}\n", text);
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
    CAPTURE.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.extend(text.split('\n').map(|l| l.to_string()));
        }
    });
    let mut st = lock_state();
    if let Some(LogState { sink: Sink::File(_), file: Some(f), .. }) = st.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

/// [`print_stderr`] for a panic hook: never blocks on the log lock (a panic raised while this thread
/// holds it would otherwise deadlock); the file copy is skipped when the lock is busy.
pub fn print_stderr_try(text: &str) {
    let line = format!("{}\n", text);
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
    let mut st = match STATE.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    if let Some(LogState { sink: Sink::File(_), file: Some(f), .. }) = st.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Parsed console/engine log line (used by `src/bin/compare.rs` and tests).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedLine {
    pub hh: u32,
    pub mm: u32,
    pub ss: u32,
    pub ms: u32,
    pub level: Level,
    pub logger: String,
    pub msg: String,
}

fn two_digits(b: &[u8]) -> Option<u32> {
    if b.len() == 2 && b[0].is_ascii_digit() && b[1].is_ascii_digit() {
        Some(((b[0] - b'0') * 10 + (b[1] - b'0')) as u32)
    } else {
        None
    }
}

/// Parse `^(\d\d):(\d\d):(\d\d)\.(\d{3}) (LEVEL) +(name): (msg)$`. Traceback / continuation lines -> None.
/// A trailing `\r`/`\n` is ignored. The logger name is the text up to the first `": "`.
pub fn parse_line(line: &str) -> Option<ParsedLine> {
    let line = line.trim_end_matches(['\n', '\r']);
    let b = line.as_bytes();
    if b.len() < 14 || b[2] != b':' || b[5] != b':' || b[8] != b'.' || b[12] != b' ' {
        return None;
    }
    let hh = two_digits(&b[0..2])?;
    let mm = two_digits(&b[3..5])?;
    let ss = two_digits(&b[6..8])?;
    if !b[9..12].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let ms = line[9..12].parse().ok()?;
    let rest = &line[13..];
    let (level, after) = [
        ("DEBUG", Level::Debug),
        ("INFO", Level::Info),
        ("WARNING", Level::Warning),
        ("ERROR", Level::Error),
        ("CRITICAL", Level::Critical),
    ]
    .iter()
    .find_map(|(name, lv)| rest.strip_prefix(name).map(|a| (*lv, a)))?;
    if !after.starts_with(' ') {
        return None;
    }
    let after = after.trim_start_matches(' ');
    let sep = after.find(": ")?;
    let logger = &after[..sep];
    if logger.is_empty() || logger.contains(' ') {
        return None;
    }
    Some(ParsedLine {
        hh,
        mm,
        ss,
        ms,
        level,
        logger: logger.to_string(),
        msg: after[sep + 2..].to_string(),
    })
}

/// Start capturing emitted lines in memory on THIS thread (tests). Lines are still filtered by level.
/// While capturing, records do not go to stderr (a `Sink::File` still receives them).
pub fn capture_start() {
    CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
}

/// Take and clear the captured lines of this thread. Each element is one FULL output line
/// (`HH:MM:SS.mmm LEVEL   name: msg`, or a traceback / logging-error continuation line); use
/// [`parse_line`] to get `ParsedLine::msg`. Capturing stays on. When this thread is not capturing,
/// the global `Sink::Memory` buffer is drained instead.
pub fn capture_take() -> Vec<String> {
    let mine = CAPTURE.with(|c| c.borrow_mut().as_mut().map(std::mem::take));
    match mine {
        Some(v) => v,
        None => std::mem::take(&mut *MEMORY.lock().unwrap_or_else(|e| e.into_inner())),
    }
}

/// Stop capturing on this thread (lines go to the sink again).
pub fn capture_stop() {
    CAPTURE.with(|c| *c.borrow_mut() = None);
}

/// Captured message texts only (`ParsedLine::msg` of every parsable captured line), then cleared.
pub fn capture_take_msgs() -> Vec<String> {
    capture_take().iter().filter_map(|l| parse_line(l)).map(|p| p.msg).collect()
}

/// `log.debug(fmt, *args)`.
#[macro_export]
macro_rules! log_debug {
    ($logger:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit($crate::logfmt::Level::Debug, $logger, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
/// `log.info(fmt, *args)`.
#[macro_export]
macro_rules! log_info {
    ($logger:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit($crate::logfmt::Level::Info, $logger, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
/// `log.warning(fmt, *args)`.
#[macro_export]
macro_rules! log_warning {
    ($logger:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit($crate::logfmt::Level::Warning, $logger, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
/// `log.error(fmt, *args)`.
#[macro_export]
macro_rules! log_error {
    ($logger:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit($crate::logfmt::Level::Error, $logger, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
/// `log.critical(fmt, *args)`.
#[macro_export]
macro_rules! log_critical {
    ($logger:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit($crate::logfmt::Level::Critical, $logger, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
/// `log.exception(fmt, *args)` while handling `$err` (anything `Display`).
#[macro_export]
macro_rules! log_exception {
    ($logger:expr, $err:expr, $fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::logfmt::emit_exception($logger, &$err, $fmt, &[$($crate::pyfmt::PyArg::from($arg)),*])
    };
}
