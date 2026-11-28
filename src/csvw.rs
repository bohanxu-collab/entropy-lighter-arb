//! [A] Python-compatible CSV and JSON writers (+ minimal readers).
//!
//! Spec: risk-io.md §0 (CSV dialect, JSON), §6.4 (recorder `_open`), §7.2 (telemetry `_Csv`), §8.4 (trades
//! CSV header check), §8.5-8.6 (lots / ledger JSON); engine-3.md §14; INDEX.md §4 hazard 14.
//!
//! CSV dialect = Python `csv.writer(fh)` on a file opened with `newline=""`: `,` separator, `\r\n` line
//! terminator, minimal quoting (only fields containing `,` `"` `\r` `\n` are quoted, `"` doubled),
//! `None` -> empty, int as is, float -> `repr_f64`, bool -> `True`/`False`.
//!
//! JSON = Python `json.dump(obj, fh)`: separators `", "` / `": "`, floats via `repr_f64`, `inf` ->
//! `Infinity`, `nan` -> `NaN`, insertion-ordered objects, no trailing newline, `ensure_ascii=True`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crate::pyfmt::repr_f64;

/// One CSV field, rendered like Python's csv module renders the object.
#[derive(Debug, Clone, PartialEq)]
pub enum CsvField {
    /// `str` (quoted only if needed).
    Str(String),
    /// raw Python `float` -> `repr_f64`.
    F(f64),
    /// Python `int`.
    I(i64),
    /// Python `bool` -> `True` / `False`.
    B(bool),
    /// `None` -> empty field.
    None,
}

impl From<&str> for CsvField {
    fn from(v: &str) -> Self {
        CsvField::Str(v.to_string())
    }
}
impl From<String> for CsvField {
    fn from(v: String) -> Self {
        CsvField::Str(v)
    }
}
impl From<&String> for CsvField {
    fn from(v: &String) -> Self {
        CsvField::Str(v.clone())
    }
}
impl From<f64> for CsvField {
    fn from(v: f64) -> Self {
        CsvField::F(v)
    }
}
impl From<i64> for CsvField {
    fn from(v: i64) -> Self {
        CsvField::I(v)
    }
}
impl From<i32> for CsvField {
    fn from(v: i32) -> Self {
        CsvField::I(v as i64)
    }
}
impl From<bool> for CsvField {
    fn from(v: bool) -> Self {
        CsvField::B(v)
    }
}
impl From<Option<f64>> for CsvField {
    fn from(v: Option<f64>) -> Self {
        v.map_or(CsvField::None, CsvField::F)
    }
}
impl From<Option<String>> for CsvField {
    fn from(v: Option<String>) -> Self {
        v.map_or(CsvField::None, CsvField::Str)
    }
}
impl From<Option<i64>> for CsvField {
    fn from(v: Option<i64>) -> Self {
        v.map_or(CsvField::None, CsvField::I)
    }
}

impl CsvField {
    /// The text the csv module writes before quoting (`str(obj)`, `None` -> "").
    fn text(&self) -> String {
        match self {
            CsvField::Str(s) => s.clone(),
            CsvField::F(x) => repr_f64(*x),
            CsvField::I(i) => i.to_string(),
            CsvField::B(b) => if *b { "True" } else { "False" }.to_string(),
            CsvField::None => String::new(),
        }
    }
}

fn quote_if_needed(s: &str) -> String {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Render one row including the trailing `\r\n`.
/// excel dialect, QUOTE_MINIMAL; a row consisting of ONE empty field (`""` or `None`) is written as
/// `""` (CPython `_csv.c` quotes a lone empty field so the line is not blank); an empty row is `\r\n`.
pub fn csv_line(fields: &[CsvField]) -> String {
    if fields.len() == 1 {
        let t = fields[0].text();
        if t.is_empty() {
            return "\"\"\r\n".to_string();
        }
    }
    let mut out = fields.iter().map(|f| quote_if_needed(&f.text())).collect::<Vec<_>>().join(",");
    out.push_str("\r\n");
    out
}

/// First line of a text file as Python's `open(path).readline().strip()` sees it (universal newlines:
/// `\n`, `\r\n` and a lone `\r` end the line; `strip()` removes surrounding whitespace). Reads at most
/// 64 KiB. Invalid UTF-8 is an error (Python raises UnicodeDecodeError).
///
/// PY-QUIRK: `TextIOWrapper.readline()` decodes whole 8192-byte chunks (`buffer.read1(_CHUNK_SIZE)`), so an
/// invalid UTF-8 byte ANYWHERE in the chunk(s) read so far raises UnicodeDecodeError even when the first
/// line itself is clean (`b'a,b\r\nx,\xff'`). A sequence cut by the chunk end is kept pending (only an
/// error at EOF), and a `\r` as the last decoded byte is held back until the next chunk (universal
/// newlines must see whether `\n` follows).
fn first_line_stripped(path: &Path) -> io::Result<String> {
    const CHUNK: usize = 8192;
    let mut f = File::open(path)?;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let start = buf.len();
        buf.resize(start + CHUNK, 0);
        let mut n = 0;
        while n < CHUNK {
            let k = f.read(&mut buf[start + n..])?;
            if k == 0 {
                break;
            }
            n += k;
        }
        buf.truncate(start + n);
        let eof = n == 0;
        if let Err(e) = std::str::from_utf8(&buf) {
            if e.error_len().is_some() || eof {
                return Err(io::Error::new(io::ErrorKind::InvalidData, e));
            }
        }
        let valid = match std::str::from_utf8(&buf) {
            Ok(_) => buf.len(),
            Err(e) => e.valid_up_to(),
        };
        let end = buf[..valid].iter().position(|&b| b == b'\n' || b == b'\r');
        // a `\r` that is the last decoded byte is held back unless EOF
        let end = match end {
            Some(i) if buf[i] == b'\r' && i + 1 == valid && !eof => None,
            other => other,
        };
        if end.is_some() || eof {
            let e = end.unwrap_or(valid);
            let line = std::str::from_utf8(&buf[..e]).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(line.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)).to_string());
        }
    }
}

fn mkdir_parent(path: &Path) -> io::Result<()> {
    if let Some(d) = path.parent() {
        if !d.as_os_str().is_empty() {
            std::fs::create_dir_all(d)?;
        }
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Telemetry `_Csv` semantics (telemetry.py:44-70): lazy open on the first row; if the file exists, is
/// non-empty and its first line (stripped) != header -> `rename(path, path + ".old")` WITHOUT a log line;
/// header written if the file is new or empty; append mode; flush after every row; `close()` resets to
/// unopened. The recorder (recorder.py:114-131) uses [`LazyCsv::with_rotation_log`] to get its WARNING.
#[derive(Debug)]
pub struct LazyCsv {
    pub path: PathBuf,
    pub header: Vec<&'static str>,
    /// `Some(logger)` -> log `"%s has an old header — rotated to %s.old"` (recorder) on rotation.
    pub rotation_log: Option<&'static str>,
    fh: Option<File>,
}

impl LazyCsv {
    pub fn new(path: PathBuf, header: Vec<&'static str>) -> Self {
        LazyCsv { path, header, rotation_log: None, fh: None }
    }
    pub fn with_rotation_log(mut self, logger: &'static str) -> Self {
        self.rotation_log = Some(logger);
        self
    }
    /// True once the file has been opened (recorder tests: no file before the first row).
    pub fn is_open(&self) -> bool {
        self.fh.is_some()
    }
    /// Open (recorder `_open` / `_Csv.row` first half): mkdir -p, header check + rotation, append-open,
    /// header row when new/empty. Returns whether the header was written. The recorder logs its
    /// `recording 1-minute orderbook data -> %s` INFO itself after this.
    pub fn open(&mut self) -> io::Result<bool> {
        mkdir_parent(&self.path)?;
        let header_line = self.header.join(",");
        let size = std::fs::metadata(&self.path).map(|m| m.len()).ok();
        if let Some(sz) = size {
            if sz > 0 && first_line_stripped(&self.path)? != header_line {
                if let Some(logger) = self.rotation_log {
                    let p = self.path.to_string_lossy().to_string();
                    crate::logfmt::emit(
                        crate::logfmt::Level::Warning,
                        logger,
                        "%s has an old header — rotated to %s.old",
                        &[p.clone().into(), p.into()],
                    );
                }
                std::fs::rename(&self.path, with_suffix(&self.path, ".old"))?;
            }
        }
        let new = std::fs::metadata(&self.path).map(|m| m.len() == 0).unwrap_or(true);
        let mut fh = OpenOptions::new().create(true).append(true).open(&self.path)?;
        if new {
            let fields: Vec<CsvField> = self.header.iter().map(|h| CsvField::from(*h)).collect();
            fh.write_all(csv_line(&fields).as_bytes())?;
            fh.flush()?;
        }
        self.fh = Some(fh);
        Ok(new)
    }
    /// Open lazily (mkdir -p), then write + flush one row.
    pub fn row(&mut self, fields: &[CsvField]) -> io::Result<()> {
        if self.fh.is_none() {
            self.open()?;
        }
        match self.fh.as_mut() {
            Some(fh) => {
                fh.write_all(csv_line(fields).as_bytes())?;
                fh.flush()
            }
            None => Err(io::Error::other("csv file not open")),
        }
    }
    /// Close the file (next `row` re-opens and re-checks the header).
    pub fn close(&mut self) {
        self.fh = None;
    }
}

/// Trades-CSV semantics (`engine._log_csv`, engine.py:2658-2684; risk-io.md §8.4): mkdir -p; if the file
/// EXISTS (any size, even empty) and its first line (stripped) != header -> replace to `.old` (clobbers);
/// `new = !exists`; open-append-close; header row if new; then the row.
// PY-QUIRK: risk-io.md §12 item 13 — an empty existing file is also rotated to `.old`.
pub fn append_row_rotating(path: &Path, header: &[&str], fields: &[CsvField]) -> io::Result<()> {
    mkdir_parent(path)?;
    if path.exists() && first_line_stripped(path)? != header.join(",") {
        std::fs::rename(path, with_suffix(path, ".old"))?;
    }
    let new = !path.exists();
    let mut fh = OpenOptions::new().create(true).append(true).open(path)?;
    let mut buf = String::new();
    if new {
        let h: Vec<CsvField> = header.iter().map(|s| CsvField::from(*s)).collect();
        buf.push_str(&csv_line(&h));
    }
    buf.push_str(&csv_line(fields));
    fh.write_all(buf.as_bytes())?;
    fh.flush()
}

/// Parse one CSV record (no embedded newlines needed; handles quoted fields). Used by readers.
/// excel dialect reader: `"` starts a quoted field only at the start of a field, `""` inside quotes is
/// a literal quote, text after a closing quote is appended (Python's lenient behaviour). A trailing
/// `\r\n`/`\n` is ignored. An empty line gives `[]` (Python yields an empty row).
pub fn parse_csv_line(line: &str) -> Vec<String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut field = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    let mut at_start = true;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if at_start => {
                in_quotes = true;
                at_start = false;
            }
            ',' => {
                out.push(std::mem::take(&mut field));
                at_start = true;
            }
            _ => {
                field.push(c);
                at_start = false;
            }
        }
    }
    out.push(field);
    out
}

/// One `csv.DictReader` row with Python's exact shape: short rows map the missing trailing fieldnames
/// to `None` (`restval`), long rows put the extras under the `None` key (`restkey`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DictRow {
    pub fields: HashMap<String, Option<String>>,
    pub rest: Option<Vec<String>>,
}

impl DictRow {
    /// `row[key]`: `Err(KeyError)` if the fieldname does not exist, `Ok(None)` for a short row
    /// (Python then gets `None`, so `float(row[key])` raises TypeError, not KeyError/ValueError).
    pub fn get(&self, key: &str) -> Result<Option<&str>, DictKeyError> {
        match self.fields.get(key) {
            Some(v) => Ok(v.as_deref()),
            None => Err(DictKeyError(key.to_string())),
        }
    }
}

/// Python `KeyError(key)` from a `DictRow` lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct DictKeyError(pub String);

/// Split a file's text into CSV records the way Python's `open()` (universal newlines) + `csv.reader`
/// does for files without quoted newlines: `\r\n`, `\n` and lone `\r` end a line. A final line without
/// a newline is still a record.
fn split_records(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\n' || b[i] == b'\r' {
            out.push(&text[start..i]);
            if b[i] == b'\r' && i + 1 < b.len() && b[i + 1] == b'\n' {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < b.len() {
        out.push(&text[start..]);
    }
    out
}

/// `csv.DictReader(open(path))` with Python's exact row shapes (see [`DictRow`]). Blank lines are
/// skipped (DictReader skips `[]` rows); the first record is the fieldnames. Invalid UTF-8 -> error
/// (Python raises UnicodeDecodeError, which aborts the whole read).
pub fn read_dict_rows_py(path: &Path) -> io::Result<Vec<DictRow>> {
    let text = std::fs::read_to_string(path)?;
    let mut recs = split_records(&text).into_iter().map(parse_csv_line);
    let fieldnames = match recs.next() {
        Some(f) => f,
        None => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    for row in recs {
        if row.is_empty() {
            continue;
        }
        let mut d = DictRow::default();
        for (i, k) in fieldnames.iter().enumerate() {
            // dict(zip(...)): a later duplicate fieldname overwrites an earlier one
            d.fields.insert(k.clone(), row.get(i).cloned());
        }
        if row.len() > fieldnames.len() {
            d.rest = Some(row[fieldnames.len()..].to_vec());
        }
        out.push(d);
    }
    Ok(out)
}

/// Minimal `csv.DictReader`: header from the first line; each later line -> map (missing trailing
/// fields absent -> lookups give `None` == Python KeyError path). Used by the midline seed
/// (engine.py:2069-2081), the mirror (live trades CSV) and `compare`.
/// NOTE: Python gives `None` (not KeyError) for a short row; use [`read_dict_rows_py`] where that
/// difference matters (the midline seed: `int(None)` raises TypeError, which aborts the whole seed).
pub fn read_dict_rows(path: &Path) -> io::Result<Vec<HashMap<String, String>>> {
    Ok(read_dict_rows_py(path)?
        .into_iter()
        .map(|r| r.fields.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect())
        .collect())
}

/// Python object model for `json.dump`. Objects keep insertion order.
#[derive(Debug, Clone, PartialEq)]
pub enum PyJson {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<PyJson>),
    Obj(Vec<(String, PyJson)>),
}

fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_float(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else if x == f64::INFINITY {
        "Infinity".into()
    } else if x == f64::NEG_INFINITY {
        "-Infinity".into()
    } else {
        repr_f64(x)
    }
}

fn json_into(v: &PyJson, out: &mut String) {
    match v {
        PyJson::Null => out.push_str("null"),
        PyJson::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        PyJson::Int(i) => out.push_str(&i.to_string()),
        PyJson::Float(x) => out.push_str(&json_float(*x)),
        PyJson::Str(s) => json_str(s, out),
        PyJson::List(items) => {
            out.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                json_into(it, out);
            }
            out.push(']');
        }
        PyJson::Obj(items) => {
            out.push('{');
            for (i, (k, it)) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                json_str(k, out);
                out.push_str(": ");
                json_into(it, out);
            }
            out.push('}');
        }
    }
}

/// `json.dumps(obj)` with Python defaults (see module docs). `ensure_ascii=True`: every char outside
/// 0x20..=0x7e (incl. DEL) is `\uXXXX` (UTF-16 surrogate pairs above U+FFFF).
pub fn json_dumps(v: &PyJson) -> String {
    let mut out = String::new();
    json_into(v, &mut out);
    out
}

/// Atomic write used by `_lots_save` (engine.py:937-947): mkdir -p dirname (or "."), write `path + ".tmp"`,
/// `rename(tmp, path)`.
pub fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    mkdir_parent(path)?;
    let tmp = with_suffix(path, ".tmp");
    {
        let mut fh = File::create(&tmp)?;
        fh.write_all(contents.as_bytes())?;
        fh.flush()?;
    }
    std::fs::rename(&tmp, path)
}

/// Read a whole file as lines (helper for log readers): universal newlines, lossy UTF-8.
pub fn read_lines_lossy(path: &Path) -> io::Result<Vec<String>> {
    let f = File::open(path)?;
    let mut r = BufReader::new(f);
    let mut bytes = Vec::new();
    r.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(split_records(&text).into_iter().map(|s| s.to_string()).collect())
}

/// Number of bytes in `path` (0 if missing) — cheap append detector for the mirror's trades-CSV watcher.
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}
