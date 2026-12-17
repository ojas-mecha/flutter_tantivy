//! Generic, schema-driven index API.
//!
//! Unlike `tantivy_api` (which hard-codes the notes schema and a single global
//! index), this module lets the caller describe its own schema from Dart and
//! open any number of independent indexes, each in its own directory.
//!
//! Documents cross the FFI boundary as JSON objects (`{"field": value, ...}`),
//! so any schema works without generating a Rust struct per project.

use anyhow::{anyhow, bail, Context, Result};
use flutter_rust_bridge::frb;
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder, DFA};
use once_cell::sync::Lazy;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tantivy::collector::TopDocs;
use tantivy::directory::error::{LockError, OpenReadError};
use tantivy::directory::{Directory, MmapDirectory, INDEX_WRITER_LOCK};
use tantivy::index::SegmentComponent;
use tantivy::query::{
    AllQuery, BooleanQuery, FuzzyTermQuery, Occur, PhraseQuery, Query, QueryParser, TermQuery,
};
use tantivy::snippet::{collapse_overlapped_ranges, SnippetGenerator};
use tantivy::tokenizer::TextAnalyzer;
use tantivy::schema::{
    Field, FieldType, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions,
    Value,
};
use tantivy::{
    DocAddress, Index, IndexReader, IndexWriter, Order, ReloadPolicy, Searcher, TantivyDocument,
    TantivyError, Term,
};

/// Value type of a schema field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    I64,
    U64,
    F64,
    Bool,
}

/// One field of a user-defined schema.
#[derive(Debug, Clone)]
pub struct FieldDef {
    pub name: String,
    pub kind: FieldKind,
    /// Returned in documents read back from the index.
    pub stored: bool,
    /// Searchable / filterable. For `Text`, see `tokenized`.
    pub indexed: bool,
    /// Text only: true = full-text search (split into words),
    /// false = exact match only (ids, tags, enums).
    pub tokenized: bool,
    /// Column-oriented storage; required to sort by this field.
    pub fast: bool,
}

/// A user-defined schema.
#[derive(Debug, Clone)]
pub struct SchemaDef {
    pub fields: Vec<FieldDef>,
    /// Name of the unique-key field. Must be a `Text` field that is indexed and
    /// not tokenized; it drives upsert and delete-by-id.
    pub id_field: String,
}

/// Options for [`TantivyIndex::open`]. Every field has a default, so Dart can
/// write `IndexOptions()` and override only what it needs.
#[frb(non_opaque)]
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// What to do when the index on disk has a different schema, is
    /// corrupted, or was written in an incompatible format:
    /// - `true` deletes the index files and creates a fresh, empty index. Use
    ///   only when the index can be rebuilt from a source of truth.
    /// - `false` (default) returns an error and leaves the files untouched.
    ///
    /// Only tantivy's own files are deleted; other files in the directory are
    /// kept. Any other error (permission denied, disk full, I/O failure,
    /// index in use by another process) is returned and nothing is deleted.
    /// After a reset, [`TantivyIndex::was_reset`] is true.
    ///
    /// Schemas match by field name and options (order ignored); any other
    /// change requires rebuilding from source data. To preserve index-only
    /// data, migrate into a new directory (e.g. `.../index/v2`), copy, then
    /// delete the old one.
    #[frb(default = false)]
    pub reset_on_schema_change: bool,
    /// Total writer memory budget in MB (1 MB = 1,000,000 bytes), shared by
    /// `writer_threads`. Each thread needs 15–4000 MB. Default 15 (mobile);
    /// desktop / embedded Linux can use 50–200.
    #[frb(default = 15)]
    pub writer_memory_mb: u32,
    /// Indexing threads, 1–8. Default 1.
    #[frb(default = 1)]
    pub writer_threads: u32,
}

impl Default for IndexOptions {
    /// Rust-side only; Dart gets the same values from `const IndexOptions()`.
    #[frb(ignore)]
    fn default() -> Self {
        Self {
            reset_on_schema_change: false,
            writer_memory_mb: 15,
            writer_threads: 1,
        }
    }
}

/// tantivy's per-thread writer arena limits (15 MB min, just under 4 GiB max).
const MIN_MB_PER_THREAD: u32 = 15;
const MAX_MB_PER_THREAD: u32 = 4000;
/// Same cap tantivy applies when it picks the thread count itself.
const MAX_WRITER_THREADS: u32 = 8;

impl IndexOptions {
    fn validate(&self) -> Result<()> {
        if !(1..=MAX_WRITER_THREADS).contains(&self.writer_threads) {
            bail!(
                "writer_threads must be between 1 and {MAX_WRITER_THREADS}, got {}",
                self.writer_threads
            );
        }
        let per_thread = self.writer_memory_mb / self.writer_threads;
        if !(MIN_MB_PER_THREAD..=MAX_MB_PER_THREAD).contains(&per_thread) {
            bail!(
                "writer_memory_mb must give each thread {MIN_MB_PER_THREAD}–{MAX_MB_PER_THREAD} MB \
                 (got {} MB for {} thread(s))",
                self.writer_memory_mb,
                self.writer_threads
            );
        }
        Ok(())
    }

    fn writer_memory_bytes(&self) -> usize {
        self.writer_memory_mb as usize * 1_000_000
    }
}

/// Typo-tolerant / search-as-you-type matching for [`TantivyIndex::search`].
/// Every field has a default, so Dart can write `FuzzyOptions()`.
#[frb(non_opaque)]
#[derive(Debug, Clone)]
pub struct FuzzyOptions {
    /// Maximum edits (insert / delete / substitute) per word, 0–2.
    /// Default 1: `meating` matches `meeting`.
    #[frb(default = 1)]
    pub distance: u8,
    /// Also match words that start with the query word, so `meet` matches
    /// `meeting`. Default true (search-as-you-type).
    #[frb(default = true)]
    pub prefix: bool,
    /// Count swapping two adjacent letters as one edit (`fluttre` → `flutter`).
    /// Default true.
    #[frb(default = true)]
    pub transposition_cost_one: bool,
}

impl Default for FuzzyOptions {
    /// Rust-side only; Dart gets the same values from `const FuzzyOptions()`.
    #[frb(ignore)]
    fn default() -> Self {
        Self {
            distance: 1,
            prefix: true,
            transposition_cost_one: true,
        }
    }
}

/// Highest edit distance tantivy's fuzzy query supports.
const MAX_FUZZY_DISTANCE: u8 = 2;

/// Typo tolerance for one word. Short words allow fewer edits: with one
/// edit, a one-letter word becomes any letter and (with prefix) matches every
/// document. 1–2 characters: 0 edits, 3–5: 1, longer: 2; never more than
/// `requested`. Prefix matching still applies, so `x` finds words starting
/// with "x".
fn word_distance(word: &str, requested: u8) -> u8 {
    let auto = match word.chars().count() {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    };
    requested.min(auto)
}

/// How [`TantivyIndex::search`] reads the query text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuerySyntax {
    /// Plain text, as typed in a search box (the default). Every character
    /// is literal, so `it's`, `10:30`, `"`, `(` or `-` never act as syntax
    /// and never cause an error. Hits match any of the words.
    Plain,
    /// Query syntax (`title:word`, `"a phrase"`, `-word`, `AND` / `OR`,
    /// `(...)`), but never an error: parts it cannot read are dropped.
    Lenient,
    /// Query syntax; a syntax error or an unknown field is returned as an
    /// error. For queries the app builds itself.
    Strict,
}

/// Escapes `query` so tantivy's query grammar reads every character
/// literally: ASCII punctuation gets a backslash, and so do the operator
/// words. Other characters (letters of any script, emoji) are unchanged.
fn escape_plain(query: &str) -> String {
    let mut out = String::with_capacity(query.len() * 2);
    for word in query.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if matches!(word, "AND" | "OR" | "NOT" | "IN") {
            out.push('\\');
        }
        for c in word.chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out
}

fn parse_query(parser: &QueryParser, query: &str, syntax: QuerySyntax) -> Result<Box<dyn Query>> {
    Ok(match syntax {
        QuerySyntax::Strict => parser.parse_query(query)?,
        QuerySyntax::Lenient => parser.parse_query_lenient(query).0,
        QuerySyntax::Plain => parser.parse_query_lenient(&escape_plain(query)).0,
    })
}

/// Turns the single words of `query` searched in `fuzzy_fields` into fuzzy
/// queries, each with its own [`word_distance`]. Phrases stay exact, as with
/// tantivy's own fuzzy parsing; so do boosted words (`word^2`), whose inner
/// query tantivy does not expose.
fn fuzzify(query: &dyn Query, fuzzy_fields: &[Field], fz: &FuzzyOptions) -> Box<dyn Query> {
    if let Some(boolean) = query.downcast_ref::<BooleanQuery>() {
        let clauses = boolean
            .clauses()
            .iter()
            .map(|(occur, sub)| (*occur, fuzzify(sub.as_ref(), fuzzy_fields, fz)))
            .collect();
        return Box::new(BooleanQuery::new(clauses));
    }
    if let Some(term_query) = query.downcast_ref::<TermQuery>() {
        let term = term_query.term();
        if fuzzy_fields.contains(&term.field()) {
            if let Some(text) = term.value().as_str() {
                let distance = word_distance(text, fz.distance);
                let tc = fz.transposition_cost_one;
                if fz.prefix {
                    return Box::new(FuzzyTermQuery::new_prefix(term.clone(), distance, tc));
                }
                if distance > 0 {
                    return Box::new(FuzzyTermQuery::new(term.clone(), distance, tc));
                }
            }
        }
    }
    query.box_clone()
}

/// The most results one call may skip plus return. tantivy reserves room for
/// `2 × (offset + limit)` hits per segment before searching, and a failed
/// allocation aborts the process; 100,000 is about 5 MB per segment.
const MAX_RESULT_WINDOW: usize = 100_000;

fn check_window(offset: usize, limit: usize) -> Result<()> {
    match offset.checked_add(limit) {
        Some(n) if n <= MAX_RESULT_WINDOW => Ok(()),
        _ => bail!(
            "offset + limit must be at most {MAX_RESULT_WINDOW} (got offset {offset}, limit {limit}); \
             page through the results instead"
        ),
    }
}

/// A search hit. `doc_json` is the stored fields as a JSON object.
#[derive(Debug, Clone)]
pub struct IndexHit {
    pub score: f32,
    pub doc_json: String,
    /// One entry per requested snippet field that contains a matched word,
    /// in request order. Empty when no snippets were requested.
    pub snippets: Vec<FieldSnippet>,
}

/// Asks [`TantivyIndex::search`] for a highlighted excerpt of one field.
/// The field must be a stored, indexed, tokenized `Text` field.
#[frb(non_opaque)]
#[derive(Debug, Clone)]
pub struct SnippetField {
    pub field: String,
    /// Longest excerpt, in UTF-8 bytes (one byte per ASCII character; most
    /// other scripts take 2–4 bytes per character). The excerpt is the
    /// passage with the most matched words, cut at word boundaries.
    /// Default 150. `0` returns the whole value, with every match marked.
    #[frb(default = 150)]
    pub max_bytes: u32,
}

/// A highlighted part of [`FieldSnippet::text`], as UTF-16 offsets, so Dart
/// can use them directly: `text.substring(start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightRange {
    pub start: u32,
    pub end: u32,
}

/// An excerpt of one field with its matched words marked.
#[derive(Debug, Clone)]
pub struct FieldSnippet {
    pub field: String,
    /// The excerpt, or the whole value when `max_bytes` is 0.
    pub text: String,
    /// Matched words in `text`: sorted, not overlapping.
    pub highlights: Vec<HighlightRange>,
    /// The value has more text before / after the excerpt (show "…").
    pub truncated_start: bool,
    pub truncated_end: bool,
}

/// Builds a tantivy `Schema` from a `SchemaDef`.
fn build_schema(def: &SchemaDef) -> Result<Schema> {
    let mut builder = Schema::builder();
    for f in &def.fields {
        match f.kind {
            FieldKind::Text => {
                let mut opts = TextOptions::default();
                if f.indexed {
                    let indexing = if f.tokenized {
                        TextFieldIndexing::default()
                            .set_tokenizer("default")
                            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
                    } else {
                        TextFieldIndexing::default()
                            .set_tokenizer("raw")
                            .set_index_option(IndexRecordOption::Basic)
                    };
                    opts = opts.set_indexing_options(indexing);
                }
                if f.stored {
                    opts = opts.set_stored();
                }
                if f.fast {
                    opts = opts.set_fast(Some("raw"));
                }
                builder.add_text_field(&f.name, opts);
            }
            kind => {
                let mut opts = NumericOptions::default();
                if f.indexed {
                    opts = opts.set_indexed();
                }
                if f.stored {
                    opts = opts.set_stored();
                }
                if f.fast {
                    opts = opts.set_fast();
                }
                match kind {
                    FieldKind::I64 => builder.add_i64_field(&f.name, opts),
                    FieldKind::U64 => builder.add_u64_field(&f.name, opts),
                    FieldKind::F64 => builder.add_f64_field(&f.name, opts),
                    FieldKind::Bool => builder.add_bool_field(&f.name, opts),
                    FieldKind::Text => unreachable!(),
                };
            }
        }
    }

    let id = def
        .fields
        .iter()
        .find(|f| f.name == def.id_field)
        .ok_or_else(|| anyhow!("id_field '{}' is not in the schema", def.id_field))?;
    if id.kind != FieldKind::Text || !id.indexed || id.tokenized {
        bail!(
            "id_field '{}' must be a Text field with indexed=true and tokenized=false",
            def.id_field
        );
    }

    Ok(builder.build())
}

/// Flattens tantivy's `{"field": [v]}` JSON to `{"field": v}`.
/// Fields holding more than one value stay arrays.
fn doc_to_json(doc: &TantivyDocument, schema: &Schema) -> Result<String> {
    use tantivy::schema::document::Document as _;
    let mut value: serde_json::Value = serde_json::from_str(&doc.to_json(schema))?;
    if let Some(obj) = value.as_object_mut() {
        for v in obj.values_mut() {
            if let serde_json::Value::Array(arr) = v {
                if arr.len() == 1 {
                    *v = arr.pop().unwrap();
                }
            }
        }
    }
    Ok(value.to_string())
}

/// Shared state of one open index directory.
struct Inner {
    index: Index,
    schema: Schema,
    /// `None` once closed; dropping the writer releases the directory lock.
    writer: Mutex<Option<IndexWriter>>,
    reader: IndexReader,
    id_field: Field,
    /// Why `open` deleted and recreated this index, if it did.
    reset_reason: Option<String>,
}

/// Longest reset reason kept, in characters (see [`TantivyIndex::reset_reason`]).
const MAX_RESET_REASON_CHARS: usize = 500;

/// Indexes open in this process, by canonical directory.
///
/// tantivy allows one writer per directory, so a second `open` of the same
/// directory must reuse the first one. This matters on Flutter hot restart:
/// the Dart side forgets its handles but the Rust objects (and their locks)
/// stay alive, so a plain re-open would fail with `LockBusy`.
static OPEN: Lazy<Mutex<HashMap<PathBuf, Weak<Inner>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Locks [`OPEN`]. A panic elsewhere while it was held cannot leave the map
/// inconsistent (it only holds weak handles), so a poisoned lock is reused.
fn lock_open() -> MutexGuard<'static, HashMap<PathBuf, Weak<Inner>>> {
    OPEN.lock().unwrap_or_else(|poisoned| {
        OPEN.clear_poison();
        poisoned.into_inner()
    })
}

/// Locks the writer. If a panic happened while it was held, the batch being
/// written may be half applied: it is rolled back, so a later commit cannot
/// save part of it, and the index keeps working instead of failing on every
/// call until the app restarts.
fn lock_writer(inner: &Inner) -> MutexGuard<'_, Option<IndexWriter>> {
    inner.writer.lock().unwrap_or_else(|poisoned| {
        let mut guard = poisoned.into_inner();
        if let Some(writer) = guard.as_mut() {
            if let Err(e) = writer.rollback() {
                eprintln!("flutter_tantivy: rollback after a panic failed, closing the index: {e}");
                *guard = None;
            }
        }
        inner.writer.clear_poison();
        guard
    })
}

/// Opens or creates the index on disk. Errors are returned as-is so the
/// caller can decide whether a reset is appropriate.
fn open_on_disk(
    dir: &Path,
    wanted: &Schema,
    id_field: &str,
    options: &IndexOptions,
) -> Result<Inner> {
    let index = if Index::exists(&MmapDirectory::open(dir)?)? {
        let existing = Index::open_in_dir(dir)?;
        let mismatch = SchemaMismatch::between(&existing.schema(), wanted);
        if !mismatch.is_empty() {
            bail!(mismatch);
        }
        existing
    } else {
        Index::create_in_dir(dir, wanted.clone())?
    };
    // Keep the on-disk schema so existing segment field IDs still match.
    let schema = index.schema();

    let writer = index.writer_with_num_threads(
        options.writer_threads as usize,
        options.writer_memory_bytes(),
    )?;
    // Manual: the reader is reloaded right after each commit (see
    // `commit_and_reload`), so reads see every finished write without paying
    // for a reload per read and without a background file watcher.
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    // Opening the reader checks every segment file except the word positions:
    // without this, a damaged one only shows up later, when every search and
    // commit fails. Reads just the end of each file.
    for segment in index.searchable_segments()? {
        segment
            .open_read(SegmentComponent::Positions)
            .map_err(TantivyError::from)?;
    }

    Ok(Inner {
        id_field: schema.get_field(id_field)?,
        schema,
        index,
        writer: Mutex::new(Some(writer)),
        reader,
        reset_reason: None,
    })
}

/// Field-by-field diff between the on-disk schema and `wanted` (order ignored).
#[frb(ignore)]
#[derive(Debug, Default)]
struct SchemaMismatch {
    /// In the wanted schema only.
    added: Vec<String>,
    /// On disk only.
    removed: Vec<String>,
    /// In both, with different options: `name (on disk → wanted)`.
    changed: Vec<String>,
}

impl SchemaMismatch {
    fn between(existing: &Schema, wanted: &Schema) -> Self {
        let mut mismatch = Self::default();
        for (_, want) in wanted.fields() {
            match existing.get_field(want.name()) {
                Err(_) => mismatch.added.push(want.name().to_string()),
                Ok(field) => {
                    let have = existing.get_field_entry(field);
                    if have != want {
                        let (mut was, mut now) = (describe_field(have), describe_field(want));
                        if was == now {
                            // Differs in a detail the short form leaves out.
                            (was, now) = (format!("{:?}", have.field_type()), format!("{:?}", want.field_type()));
                        }
                        mismatch.changed.push(format!("{} ({was} → {now})", want.name()));
                    }
                }
            }
        }
        for (_, have) in existing.fields() {
            if wanted.get_field(have.name()).is_err() {
                mismatch.removed.push(have.name().to_string());
            }
        }
        mismatch
    }

    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

impl std::fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "index was created with a different schema")?;
        let parts = [("added", &self.added), ("removed", &self.removed), ("changed", &self.changed)];
        let mut sep = ": ";
        for (label, names) in parts {
            if !names.is_empty() {
                write!(f, "{sep}{label}: {}", names.join(", "))?;
                sep = "; ";
            }
        }
        Ok(())
    }
}
impl std::error::Error for SchemaMismatch {}

/// Short `FieldDef`-style summary for [`SchemaMismatch`], e.g. `Text stored indexed tokenized(default)`.
fn describe_field(entry: &tantivy::schema::FieldEntry) -> String {
    let (kind, text_indexing) = match entry.field_type() {
        FieldType::Str(opts) => ("Text", opts.get_indexing_options()),
        FieldType::I64(_) => ("I64", None),
        FieldType::U64(_) => ("U64", None),
        FieldType::F64(_) => ("F64", None),
        FieldType::Bool(_) => ("Bool", None),
        // Never created by this module; still described rather than hidden.
        other => return format!("{other:?}"),
    };
    let mut parts = vec![kind.to_string()];
    for (on, label) in [(entry.is_stored(), "stored"), (entry.is_indexed(), "indexed")] {
        if on {
            parts.push(label.to_string());
        }
    }
    if let Some(indexing) = text_indexing {
        if indexing.tokenizer() != "raw" {
            parts.push(format!("tokenized({})", indexing.tokenizer()));
        }
    }
    if entry.is_fast() {
        parts.push("fast".to_string());
    }
    parts.join(" ")
}

/// True when the directory is in use by another writer. Never reset in that
/// case: the index is fine, it just belongs to someone else.
///
/// Only `LockBusy` counts. A lock file that cannot be opened (permission
/// denied, read-only filesystem) is an I/O problem, not "in use", and is
/// reported as a normal open error.
/// A full-text field: indexed text split into words. Exact-match text
/// (`tokenized: false`, tantivy's "raw" tokenizer) and other kinds are not.
fn is_full_text(entry: &tantivy::schema::FieldEntry) -> bool {
    matches!(entry.field_type(), FieldType::Str(o)
        if o.get_indexing_options().is_some_and(|i| i.tokenizer() != "raw"))
}

fn is_lock_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<TantivyError>(),
        Some(TantivyError::LockFailure(LockError::LockBusy, _))
    )
}

/// True only when the index on disk can never be opened with the wanted
/// schema: a different schema, corrupted, missing or cut-short files (e.g.
/// after a power cut), or an incompatible format.
///
/// Everything else (permission denied, disk full, too many open files, a
/// transient I/O error, out of memory, a lock held elsewhere) says nothing
/// about the index itself, so it must never trigger a reset.
fn index_is_unusable(e: &anyhow::Error) -> bool {
    if e.downcast_ref::<SchemaMismatch>().is_some() {
        return true;
    }
    match e.downcast_ref::<TantivyError>() {
        // tantivy reports an incompatible format in two shapes, depending on
        // which layer detects it.
        Some(TantivyError::DataCorruption(_))
        | Some(TantivyError::IncompatibleIndex(_))
        | Some(TantivyError::OpenReadError(OpenReadError::IncompatibleIndex(_))) => true,
        // A file the index lists is gone.
        Some(TantivyError::OpenReadError(OpenReadError::FileDoesNotExist(_))) => true,
        // A file is empty, cut short or overwritten: tantivy reports its
        // unreadable footer as one of these two kinds. Any other kind is an
        // I/O problem, not a damaged file.
        Some(TantivyError::OpenReadError(OpenReadError::IoError { io_error, .. })) => matches!(
            io_error.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
        ),
        _ => false,
    }
}

/// Segment file extensions tantivy writes (`<uuid>.<ext>`), besides the
/// delete files `<uuid>.<opstamp>.del`.
const SEGMENT_EXTENSIONS: [&str; 6] = ["idx", "pos", "term", "store", "fast", "fieldnorm"];

/// True for files tantivy creates in an index directory: `meta.json`,
/// `.managed.json` and segment files. Lock files are left alone: they hold no
/// data, and the writer lock is held by the reset itself.
fn is_tantivy_file(name: &str) -> bool {
    if name == "meta.json" || name == ".managed.json" {
        return true;
    }
    let Some((uuid, ext)) = name.split_once('.') else {
        return false;
    };
    let is_uuid = uuid.len() == 32
        && uuid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let is_delete_file = ext
        .strip_suffix(".del")
        .is_some_and(|opstamp| !opstamp.is_empty() && opstamp.bytes().all(|b| b.is_ascii_digit()));
    is_uuid && (SEGMENT_EXTENSIONS.contains(&ext) || is_delete_file)
}

/// Deletes tantivy's files from `dir`, keeping every other file and folder.
///
/// Holds the writer lock while deleting, so an index that another process
/// is writing to is never deleted from under it.
fn remove_index_files(dir: &Path) -> Result<()> {
    let directory = MmapDirectory::open(dir)?;
    let _lock = directory.acquire_lock(&INDEX_WRITER_LOCK).map_err(|e| match e {
        LockError::LockBusy => anyhow!(e).context("the index is in use by another process"),
        LockError::IoError(_) => anyhow!(e).context("cannot lock the index directory"),
    })?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let is_index_file = entry.file_type()?.is_file()
            && entry.file_name().to_str().is_some_and(is_tantivy_file);
        if is_index_file {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Snippets
//
// tantivy's `SnippetGenerator::create` only knows a query's exact terms, and a
// fuzzy query has none, so a fuzzy hit would get no highlight. Instead, the
// words of the query are collected per field, each stored value is tokenized
// with the field's own tokenizer, and the tokens that match (exactly, or
// within the fuzzy distance) are handed to `SnippetGenerator::new`, which
// picks the best passage.
// ---------------------------------------------------------------------------

/// The words a query looks for in one field.
#[frb(ignore)]
#[derive(Default)]
struct FieldTerms {
    exact: HashSet<String>,
    /// Single words searched with fuzzy (and maybe prefix) matching.
    fuzzy: HashSet<String>,
}

/// Collects the words of a parsed query (before [`fuzzify`]), per field.
/// Words in `fuzzy_fields` that `fuzzify` turns into fuzzy queries (single
/// words, not phrases) go to `fuzzy`. Words under `-` / `NOT`
/// are skipped: they are not what the user is looking for.
fn collect_terms(query: &dyn Query, fuzzy_fields: &[Field], out: &mut HashMap<Field, FieldTerms>) {
    if let Some(boolean) = query.downcast_ref::<BooleanQuery>() {
        for (occur, sub) in boolean.clauses() {
            if *occur != Occur::MustNot {
                collect_terms(sub.as_ref(), fuzzy_fields, out);
            }
        }
    } else if let Some(term) = query.downcast_ref::<TermQuery>() {
        let term = term.term();
        add_term(term, fuzzy_fields.contains(&term.field()), out);
    } else if let Some(phrase) = query.downcast_ref::<PhraseQuery>() {
        for term in phrase.phrase_terms() {
            add_term(&term, false, out);
        }
    } else {
        // Boosts, ranges, ...: their terms, matched exactly.
        query.query_terms(&mut |term, _| add_term(term, false, out));
    }
}

fn add_term(term: &Term, fuzzy: bool, out: &mut HashMap<Field, FieldTerms>) {
    if let Some(text) = term.value().as_str() {
        let terms = out.entry(term.field()).or_default();
        if fuzzy {
            terms.fuzzy.insert(text.to_string());
        } else {
            terms.exact.insert(text.to_string());
        }
    }
}

/// Building an automaton builder is costly (distance 2 especially), so each
/// (distance, transposition) pair is built once per process, as tantivy does.
type BuilderCache = HashMap<(u8, bool), Arc<LevenshteinAutomatonBuilder>>;
static LEVENSHTEIN: Lazy<Mutex<BuilderCache>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn levenshtein(distance: u8, transposition_cost_one: bool) -> Arc<LevenshteinAutomatonBuilder> {
    LEVENSHTEIN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((distance, transposition_cost_one))
        .or_insert_with(|| {
            Arc::new(LevenshteinAutomatonBuilder::new(distance, transposition_cost_one))
        })
        .clone()
}

/// Decides whether a token of a stored value is one the query matched.
#[frb(ignore)]
struct WordMatcher {
    exact: HashSet<String>,
    fuzzy: Vec<DFA>,
}

impl WordMatcher {
    fn matches(&self, token: &str) -> bool {
        self.exact.contains(token)
            || self.fuzzy.iter().any(|dfa| matches!(dfa.eval(token), Distance::Exact(_)))
    }
}

/// Everything needed to build one field's snippet for each hit of a search.
#[frb(ignore)]
struct SnippetPlan {
    name: String,
    field: Field,
    max_bytes: usize,
    tokenizer: TextAnalyzer,
    matcher: WordMatcher,
    /// Word weights for passage selection (rarer word = higher), cached
    /// across the hits of one search.
    weights: HashMap<String, f32>,
}

impl SnippetPlan {
    /// The snippet of `text`, or `None` when it contains no matched word.
    fn snippet(&mut self, text: &str, searcher: &Searcher) -> Result<Option<FieldSnippet>> {
        let mut matched: Vec<Range<usize>> = Vec::new();
        let mut words: Vec<String> = Vec::new();
        {
            let mut stream = self.tokenizer.token_stream(text);
            while let Some(token) = stream.next() {
                if self.matcher.matches(&token.text) {
                    matched.push(token.offset_from..token.offset_to);
                    words.push(token.text.clone());
                }
            }
        }
        if matched.is_empty() {
            return Ok(None);
        }

        let (excerpt, ranges, truncated_start, truncated_end) = if self.max_bytes == 0 {
            (text.to_string(), matched, false, false)
        } else {
            let mut weighted = BTreeMap::new();
            for word in words {
                let weight = match self.weights.get(&word) {
                    Some(w) => *w,
                    None => {
                        let freq = searcher.doc_freq(&Term::from_field_text(self.field, &word))?;
                        let w = 1.0 / (1.0 + freq as f32);
                        self.weights.insert(word.clone(), w);
                        w
                    }
                };
                // tantivy looks words up lowercased.
                weighted.insert(word.to_lowercase(), weight);
            }
            let snippet =
                SnippetGenerator::new(weighted, self.tokenizer.clone(), self.field, self.max_bytes)
                    .snippet(text);
            let fragment = snippet.fragment();
            if fragment.is_empty() {
                return Ok(None);
            }
            let start = fragment_start(text, fragment, snippet.highlighted(), &matched);
            let end = start + fragment.len();
            (
                fragment.to_string(),
                snippet.highlighted().to_vec(),
                !text[..start].trim().is_empty(),
                !text[end..].trim().is_empty(),
            )
        };
        Ok(Some(FieldSnippet {
            field: self.name.clone(),
            highlights: utf16_ranges(&excerpt, &collapse_overlapped_ranges(&ranges)),
            text: excerpt,
            truncated_start,
            truncated_end,
        }))
    }
}

/// Byte offset of `fragment` in `text`. tantivy does not report it, so the
/// fragment is found again: the occurrence whose first highlight lines up
/// with a matched token (the same text can occur more than once).
fn fragment_start(
    text: &str,
    fragment: &str,
    highlighted: &[Range<usize>],
    matched: &[Range<usize>],
) -> usize {
    let mut found = text.match_indices(fragment).map(|(at, _)| at);
    let first = found.next().unwrap_or(0);
    let Some(h) = highlighted.first() else { return first };
    let lines_up = |at: usize| matched.contains(&(at + h.start..at + h.end));
    if lines_up(first) {
        first
    } else {
        found.find(|&at| lines_up(at)).unwrap_or(first)
    }
}

/// Converts sorted, non-overlapping byte ranges of `text` to UTF-16 offsets,
/// in one pass.
fn utf16_ranges(text: &str, ranges: &[Range<usize>]) -> Vec<HighlightRange> {
    let (mut byte, mut unit) = (0usize, 0usize);
    let mut at = |pos: usize| {
        unit += text[byte..pos].encode_utf16().count();
        byte = pos;
        unit as u32
    };
    ranges
        .iter()
        .map(|r| HighlightRange { start: at(r.start), end: at(r.end) })
        .collect()
}

/// An open index with a caller-defined schema.
#[frb(opaque)]
pub struct TantivyIndex {
    inner: Arc<Inner>,
}

impl TantivyIndex {
    /// Opens (or creates) the index in `dir_path` with `schema`.
    ///
    /// Opening a directory that is already open in this process returns the
    /// same index (safe across Flutter hot restart). That index keeps the
    /// writer settings it was first opened with; `writer_memory_mb` and
    /// `writer_threads` of later calls are ignored until it is closed.
    ///
    /// See [`IndexOptions::reset_on_schema_change`] for what happens when the
    /// index on disk has a different schema or cannot be read, and
    /// [`TantivyIndex::was_reset`] to find out whether it was reset.
    pub fn open(dir_path: String, schema: SchemaDef, options: IndexOptions) -> Result<Self> {
        options.validate()?;
        let reset_on_schema_change = options.reset_on_schema_change;
        let wanted = build_schema(&schema)?;
        std::fs::create_dir_all(&dir_path)?;
        let dir = std::fs::canonicalize(&dir_path)?;

        let mut open = lock_open();
        open.retain(|_, weak| weak.strong_count() > 0);

        if let Some(inner) = open.get(&dir).and_then(Weak::upgrade) {
            let usable = lock_writer(&inner).is_some();
            let mismatch = SchemaMismatch::between(&inner.schema, &wanted);
            if usable && mismatch.is_empty() {
                return Ok(Self { inner });
            }
            if usable && !reset_on_schema_change {
                return Err(anyhow!(mismatch).context(format!("index at '{dir_path}' is already open")));
            }
            // Release the old writer's lock so the directory can be reset.
            // Handles still pointing at it will report "closed".
            lock_writer(&inner).take();
            open.remove(&dir);
        }

        let inner = match open_on_disk(&dir, &wanted, &schema.id_field, &options) {
            Ok(inner) => inner,
            Err(e) if reset_on_schema_change && index_is_unusable(&e) => {
                // tantivy's corruption errors can quote the whole broken file.
                let reason: String = e.to_string().chars().take(MAX_RESET_REASON_CHARS).collect();
                eprintln!("flutter_tantivy: resetting index at '{dir_path}': {reason}");
                remove_index_files(&dir)
                    .with_context(|| format!("cannot reset index at '{dir_path}'"))?;
                let mut inner = open_on_disk(&dir, &wanted, &schema.id_field, &options)?;
                inner.reset_reason = Some(reason);
                inner
            }
            Err(e) if is_lock_error(&e) => {
                return Err(e.context(format!("index at '{dir_path}' is in use")))
            }
            Err(e) => return Err(e.context(format!("cannot open index at '{dir_path}'"))),
        };

        let inner = Arc::new(inner);
        open.insert(dir, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    /// True if `open` cleared and rebuilt the index (see [`IndexOptions::reset_on_schema_change`]).
    /// Keeps the original open state across same-process reuses (e.g. hot restart).
    #[frb(sync)]
    pub fn was_reset(&self) -> bool {
        self.inner.reset_reason.is_some()
    }

    /// Reason `open` reset the index (capped at 500 chars), or null/None otherwise.
    /// For diagnostics only; message format is not stable.
    #[frb(sync)]
    pub fn reset_reason(&self) -> Option<String> {
        self.inner.reset_reason.clone()
    }

    /// Releases the writer and the directory lock. Later writes on any handle
    /// to this index fail; the next `open` of the directory starts fresh.
    ///
    /// Async because dropping the writer waits for its indexing threads.
    pub fn close(&self) {
        lock_writer(&self.inner).take();
    }

    fn with_writer<T>(&self, f: impl FnOnce(&mut IndexWriter) -> Result<T>) -> Result<T> {
        let mut guard = lock_writer(&self.inner);
        let writer = guard
            .as_mut()
            .ok_or_else(|| anyhow!("index has been closed"))?;
        f(writer)
    }

    /// The only place that commits. Reloads the reader under the writer lock,
    /// so every read that starts after this returns sees the commit.
    fn commit_and_reload(&self, writer: &mut IndexWriter) -> Result<()> {
        writer.commit()?;
        self.inner
            .reader
            .reload()
            .context("changes were committed, but the reader failed to reload")?;
        Ok(())
    }

    /// Snapshot of the last commit. No I/O: the reader is reloaded on commit.
    fn searcher(&self) -> Searcher {
        self.inner.reader.searcher()
    }

    fn id_term(&self, id: &str) -> Term {
        Term::from_field_text(self.inner.id_field, id)
    }

    /// Loads a stored document as JSON, keeping only the `select` fields when
    /// given. The others are dropped before they are turned into JSON.
    fn load(
        &self,
        searcher: &Searcher,
        addr: DocAddress,
        select: Option<&[Field]>,
    ) -> Result<String> {
        self.to_json(searcher.doc::<TantivyDocument>(addr)?, select)
    }

    fn to_json(&self, mut doc: TantivyDocument, select: Option<&[Field]>) -> Result<String> {
        if let Some(select) = select {
            let mut selected = TantivyDocument::default();
            for (field, value) in doc.field_values() {
                if select.contains(&field) {
                    selected.add_field_value(field, value);
                }
            }
            doc = selected;
        }
        doc_to_json(&doc, &self.inner.schema)
    }

    /// Resolves and checks the requested snippet fields.
    fn snippet_fields(&self, wanted: &[SnippetField]) -> Result<Vec<(String, Field, usize)>> {
        let mut seen = HashSet::new();
        wanted
            .iter()
            .map(|s| {
                let field = self.field(&s.field)?;
                let entry = self.inner.schema.get_field_entry(field);
                if !entry.is_stored() || !is_full_text(entry) {
                    bail!(
                        "cannot make snippets of field '{}': it must be a Text field with \
                         stored, indexed and tokenized set",
                        s.field
                    );
                }
                if !seen.insert(field) {
                    bail!("snippet field '{}' is requested twice", s.field);
                }
                Ok((s.field.clone(), field, s.max_bytes as usize))
            })
            .collect()
    }

    /// Prepares the snippet fields the query has words for; the others can
    /// never get a snippet and are left out.
    fn snippet_plans(
        &self,
        wanted: &[(String, Field, usize)],
        parsed: &dyn Query,
        fuzzy_fields: &[Field],
        fuzzy: Option<&FuzzyOptions>,
    ) -> Result<Vec<SnippetPlan>> {
        let mut terms = HashMap::new();
        collect_terms(parsed, fuzzy_fields, &mut terms);

        let mut plans = Vec::new();
        for (name, field, max_bytes) in wanted {
            let Some(words) = terms.remove(field) else { continue };
            // The same per-word distance as the search (see `fuzzify`).
            let fuzzy = match fuzzy {
                Some(fz) => words
                    .fuzzy
                    .iter()
                    .map(|w| {
                        let b = levenshtein(word_distance(w, fz.distance), fz.transposition_cost_one);
                        if fz.prefix { b.build_prefix_dfa(w) } else { b.build_dfa(w) }
                    })
                    .collect(),
                None => Vec::new(),
            };
            plans.push(SnippetPlan {
                name: name.clone(),
                field: *field,
                max_bytes: *max_bytes,
                tokenizer: self.inner.index.tokenizer_for_field(*field)?,
                matcher: WordMatcher { exact: words.exact, fuzzy },
                weights: HashMap::new(),
            });
        }
        Ok(plans)
    }

    fn fields(&self, names: &[String]) -> Result<Vec<Field>> {
        names.iter().map(|name| self.field(name)).collect()
    }

    fn field(&self, name: &str) -> Result<Field> {
        self.inner.schema
            .get_field(name)
            .map_err(|_| anyhow!("field '{name}' not in schema"))
    }

    /// Applies deletes and upserts as one batch, with at most one commit.
    ///
    /// - All-or-nothing on bad input: every document is parsed before anything
    ///   is written, so one invalid document means no delete or upsert runs.
    /// - Order: `deletes` run first, then `upserts`. An id in both lists ends
    ///   up upserted. An id repeated in `upserts` keeps its last version.
    /// - Changes become visible to reads only once committed (`commit = true`
    ///   here, or a later `commit()`).
    pub fn apply(&self, upserts: Vec<String>, deletes: Vec<String>, commit: bool) -> Result<()> {
        let docs = upserts
            .iter()
            .map(|json| {
                let doc = TantivyDocument::parse_json(&self.inner.schema, json)?;
                let id = doc
                    .get_first(self.inner.id_field)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("document is missing its id field: {json}"))?
                    .to_string();
                Ok((id, doc))
            })
            .collect::<Result<Vec<_>>>()?;
        self.with_writer(|writer| {
            for id in &deletes {
                writer.delete_term(self.id_term(id));
            }
            for (id, doc) in docs {
                writer.delete_term(self.id_term(&id));
                writer.add_document(doc)?;
            }
            if commit {
                self.commit_and_reload(writer)?;
            }
            Ok(())
        })
    }

    /// Inserts or replaces (by id) documents given as JSON objects.
    /// Commits when `commit` is true. For many documents, pass them in one
    /// call (or use `apply`) rather than calling this in a loop: each commit
    /// writes to disk and creates a new segment.
    pub fn upsert(&self, docs_json: Vec<String>, commit: bool) -> Result<()> {
        self.apply(docs_json, Vec::new(), commit)
    }

    /// Deletes documents by id. Commits when `commit` is true.
    pub fn delete(&self, ids: Vec<String>, commit: bool) -> Result<()> {
        self.apply(Vec::new(), ids, commit)
    }

    /// Deletes every document and commits.
    pub fn clear(&self) -> Result<()> {
        self.with_writer(|writer| {
            writer.delete_all_documents()?;
            self.commit_and_reload(writer)
        })
    }

    /// Commits pending upserts/deletes and makes them visible to reads.
    pub fn commit(&self) -> Result<()> {
        self.with_writer(|writer| self.commit_and_reload(writer))
    }

    /// Returns the document with this id as JSON, if any. `select` limits
    /// which stored fields are returned; `None` returns all of them.
    ///
    /// Do not upsert a document read with `select`: an upsert replaces the
    /// whole document, so the fields left out would be lost.
    pub fn get_by_id(&self, id: String, select: Option<Vec<String>>) -> Result<Option<String>> {
        let select = select.map(|names| self.fields(&names)).transpose()?;
        let searcher = self.searcher();
        let query = TermQuery::new(self.id_term(&id), IndexRecordOption::Basic);
        let hits = searcher.search(&query, &TopDocs::with_limit(1).order_by_score())?;
        hits.first()
            .map(|(_, addr)| self.load(&searcher, *addr, select.as_deref()))
            .transpose()
    }

    /// Number of committed documents. Reads in-memory segment metadata only,
    /// so it stays sync.
    #[frb(sync)]
    pub fn count(&self) -> Result<usize> {
        Ok(self.searcher().num_docs() as usize)
    }

    /// Full-text search, best match first.
    ///
    /// `syntax` says how `query` is read; `None` = [`QuerySyntax::Plain`]:
    /// plain words, so search-box text never fails, whatever it contains.
    /// Pass `Lenient` or `Strict` for `field:word`, `"phrases"`, `-word`, ...
    ///
    /// `fields` are the fields searched by words without a `field:` prefix;
    /// empty = all full-text fields (text with `tokenized: true`), or all
    /// indexed text fields if there are none. Exact-match fields (ids, tags)
    /// are then searched only with `field:` (`Lenient` / `Strict` syntax).
    ///
    /// With `fuzzy`, words searched in full-text default fields also match
    /// typos and (with `prefix`) word beginnings. Typos allowed depend on the
    /// word's length, up to `distance`: none for 1–2 characters (prefix only,
    /// so `x` does not match every document), 1 for 3–5, 2 for longer words.
    /// Exact-match fields always match exactly, even when listed in `fields`
    /// or named with `field:`, so `id:n1` finds only `n1`. Words with an
    /// explicit `field:` prefix for a field outside the default fields stay
    /// exact too.
    ///
    /// `offset + limit` must be at most 100,000; `limit = 0` returns no hits.
    ///
    /// `select` limits which stored fields each hit returns; `None` returns
    /// all of them. It does not change which fields are searched (that is
    /// `fields`), nor the scores or order. Leave large fields out of result
    /// lists, so their text is not sent to Dart. See `get_by_id` before
    /// upserting such a document.
    ///
    /// `snippets` asks for a short excerpt of each listed field around the
    /// matched words, with those words marked (see [`FieldSnippet`]). Fuzzy
    /// and prefix matches are marked too, so `meet` marks `meeting`. A field
    /// gets a snippet only when the query searched it (as a default field or
    /// with `field:`) and the hit contains a matched word in it; words after
    /// `-` / `NOT` are never marked. A snippet field does not need to be in
    /// `select`, so a long field can be left out of `doc_json` and only its
    /// excerpt sent to Dart.
    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        query: String,
        fields: Vec<String>,
        offset: usize,
        limit: usize,
        fuzzy: Option<FuzzyOptions>,
        select: Option<Vec<String>>,
        snippets: Option<Vec<SnippetField>>,
        syntax: Option<QuerySyntax>,
    ) -> Result<Vec<IndexHit>> {
        if let Some(fz) = &fuzzy {
            if fz.distance > MAX_FUZZY_DISTANCE {
                bail!(
                    "fuzzy distance must be between 0 and {MAX_FUZZY_DISTANCE}, got {}",
                    fz.distance
                );
            }
        }
        check_window(offset, limit)?;
        let select = select.map(|names| self.fields(&names)).transpose()?;
        let snippet_fields = self.snippet_fields(snippets.as_deref().unwrap_or_default())?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.searcher();
        let schema = &self.inner.schema;
        let default_fields: Vec<Field> = if fields.is_empty() {
            let full_text: Vec<Field> =
                schema.fields().filter(|(_, e)| is_full_text(e)).map(|(f, _)| f).collect();
            if full_text.is_empty() {
                schema
                    .fields()
                    .filter(|(_, e)| matches!(e.field_type(), FieldType::Str(_)) && e.is_indexed())
                    .map(|(f, _)| f)
                    .collect()
            } else {
                full_text
            }
        } else {
            self.fields(&fields)?
        };
        // Typos and prefixes only make sense for words. On ids and tags they
        // would match nearly every value (`n5` is one edit from `n1`).
        let fuzzy_fields: Vec<Field> = match &fuzzy {
            Some(_) => default_fields
                .iter()
                .copied()
                .filter(|&f| is_full_text(schema.get_field_entry(f)))
                .collect(),
            None => Vec::new(),
        };
        let parser = QueryParser::for_index(&self.inner.index, default_fields);
        let parsed = parse_query(&parser, &query, syntax.unwrap_or(QuerySyntax::Plain))?;
        let fuzzified = fuzzy.as_ref().map(|fz| fuzzify(parsed.as_ref(), &fuzzy_fields, fz));
        let run = fuzzified.as_deref().unwrap_or(parsed.as_ref());
        let collector = TopDocs::with_limit(limit).and_offset(offset).order_by_score();
        let top = searcher.search(run, &collector)?;

        let mut plans = if top.is_empty() || snippet_fields.is_empty() {
            Vec::new()
        } else {
            self.snippet_plans(&snippet_fields, parsed.as_ref(), &fuzzy_fields, fuzzy.as_ref())?
        };
        top.into_iter()
            .map(|(score, addr)| {
                let doc = searcher.doc::<TantivyDocument>(addr)?;
                let mut snippets = Vec::new();
                for plan in &mut plans {
                    if let Some(text) = doc.get_first(plan.field).and_then(|v| v.as_str()) {
                        snippets.extend(plan.snippet(text, &searcher)?);
                    }
                }
                Ok(IndexHit { score, doc_json: self.to_json(doc, select.as_deref())?, snippets })
            })
            .collect()
    }

    /// Lists all documents ordered by a fast field (or index order when
    /// `order_by` is None). `offset + limit` must be at most 100,000;
    /// `limit = 0` returns no documents.
    ///
    /// `select` limits which stored fields are returned; `None` returns all of
    /// them. Leave large fields out when showing a list, so their text is not
    /// sent to Dart. See `get_by_id` before upserting such a document.
    pub fn list(
        &self,
        order_by: Option<String>,
        descending: bool,
        offset: usize,
        limit: usize,
        select: Option<Vec<String>>,
    ) -> Result<Vec<String>> {
        check_window(offset, limit)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let select = select.map(|names| self.fields(&names)).transpose()?;
        let searcher = self.searcher();
        let top = TopDocs::with_limit(limit).and_offset(offset);
        let order = if descending { Order::Desc } else { Order::Asc };

        let addrs: Vec<DocAddress> = match order_by {
            None => searcher
                .search(&AllQuery, &top.order_by_score())?
                .into_iter()
                .map(|(_, a)| a)
                .collect(),
            Some(name) => {
                let entry = self.inner.schema.get_field_entry(self.field(&name)?);
                if !entry.is_fast() {
                    bail!("field '{name}' must have fast=true to sort by it");
                }
                macro_rules! by {
                    ($t:ty) => {
                        searcher
                            .search(&AllQuery, &top.order_by_fast_field::<$t>(&name, order))?
                            .into_iter()
                            .map(|(_, a)| a)
                            .collect()
                    };
                }
                match entry.field_type() {
                    FieldType::I64(_) => by!(i64),
                    FieldType::U64(_) => by!(u64),
                    FieldType::F64(_) => by!(f64),
                    FieldType::Bool(_) => by!(bool),
                    FieldType::Str(_) => searcher
                        .search(&AllQuery, &top.order_by_string_fast_field(&name, order))?
                        .into_iter()
                        .map(|(_, a)| a)
                        .collect(),
                    _ => bail!("cannot sort by field '{name}'"),
                }
            }
        };

        addrs
            .into_iter()
            .map(|addr| self.load(&searcher, addr, select.as_deref()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    //! Tests use neutral fixture schemas, not any app's real schema: the module
    //! must work for whatever schema a consuming app defines.
    use super::*;
    use serde_json::{json, Value as Json};

    fn f(name: &str, kind: FieldKind, indexed: bool, tokenized: bool, fast: bool) -> FieldDef {
        FieldDef { name: name.into(), kind, stored: true, indexed, tokenized, fast }
    }

    /// Covers every `FieldKind`, and uses a non-default id field name.
    fn sample_schema() -> SchemaDef {
        SchemaDef {
            id_field: "key".into(),
            fields: vec![
                f("key", FieldKind::Text, true, false, false),
                f("body", FieldKind::Text, true, true, false),
                f("label", FieldKind::Text, true, false, true),
                f("flag", FieldKind::Bool, false, false, true),
                f("rank", FieldKind::I64, false, false, true),
                f("size", FieldKind::U64, false, false, true),
                f("weight", FieldKind::F64, false, false, true),
            ],
        }
    }

    fn doc(key: &str, body: &str, rank: i64) -> String {
        json!({
            "key": key, "body": body, "label": format!("L{rank}"), "flag": rank % 2 == 0,
            "rank": rank, "size": rank as u64 * 10, "weight": rank as f64 / 2.0,
        })
        .to_string()
    }

    fn keys(docs: &[String]) -> Vec<String> {
        docs.iter()
            .map(|j| serde_json::from_str::<Json>(j).unwrap()["key"].as_str().unwrap().to_string())
            .collect()
    }

    fn opts(reset_on_schema_change: bool) -> IndexOptions {
        IndexOptions { reset_on_schema_change, ..IndexOptions::default() }
    }

    fn temp_dir(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("ti_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.to_string_lossy().to_string()
    }

    #[test]
    fn reopen_in_same_process_reuses_index() {
        // Simulates Flutter hot restart: the first handle is never dropped.
        let path = temp_dir("reopen");
        let first = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        first.upsert(vec![doc("a", "x", 1)], true).unwrap();
        let leaked = Box::leak(Box::new(first));

        let second = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert_eq!(second.count().unwrap(), 1);
        second.upsert(vec![doc("b", "y", 2)], true).unwrap();
        assert_eq!(leaked.count().unwrap(), 2);

        // Same directory, changed schema: error without reset...
        let mut other = sample_schema();
        other.fields.push(f("extra", FieldKind::Text, true, false, false));
        assert!(TantivyIndex::open(path.clone(), other.clone(), opts(false)).is_err());
        // ...with reset, the live writer is released and the index recreated.
        let third = TantivyIndex::open(path.clone(), other, opts(true)).unwrap();
        assert_eq!(third.count().unwrap(), 0);
        assert!(second.upsert(vec![doc("c", "z", 3)], true).is_err());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn close_then_reopen() {
        let path = temp_dir("close");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        assert!(idx.commit().is_err());
        let again = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        assert_eq!(again.count().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn corrupted_index_is_reset_only_when_allowed() {
        let path = temp_dir("corrupt");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        drop(idx);
        std::fs::write(format!("{path}/meta.json"), "garbage").unwrap();

        assert!(TantivyIndex::open(path.clone(), sample_schema(), opts(false)).is_err());
        let fresh = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert_eq!(fresh.count().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// Every segment file of the index in `path` with this extension.
    fn segment_files(path: &str, ext: &str) -> Vec<PathBuf> {
        let files: Vec<_> = std::fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == ext))
            .collect();
        assert!(!files.is_empty(), "no .{ext} file");
        files
    }

    #[test]
    fn damaged_segment_files_are_reset_only_when_allowed() {
        let missing = |p: &Path| std::fs::remove_file(p).unwrap();
        let empty = |p: &Path| std::fs::write(p, "").unwrap();
        let cut_short = |p: &Path| {
            let bytes = std::fs::read(p).unwrap();
            std::fs::write(p, &bytes[..bytes.len() / 2]).unwrap();
        };
        let damages: [(&str, &dyn Fn(&Path)); 3] =
            [("missing", &missing), ("empty", &empty), ("cut short", &cut_short)];

        for ext in SEGMENT_EXTENSIONS.into_iter().chain(["del"]) {
            for (name, damage) in damages {
                let case = format!("{name} .{ext}");
                let path = temp_dir("damaged");
                let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
                idx.upsert(vec![doc("a", "hello", 1), doc("gone", "hello", 1)], true).unwrap();
                idx.delete(vec!["gone".into()], true).unwrap(); // writes a .del file
                idx.close();
                drop(idx);
                for file in segment_files(&path, ext) {
                    damage(&file);
                }

                // Not allowed: an error, and the other files are untouched.
                assert!(TantivyIndex::open(path.clone(), sample_schema(), opts(false)).is_err(), "{case}");
                let other = if ext == "store" { "idx" } else { "store" };
                segment_files(&path, other);

                // Allowed: an empty index that works again.
                let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).expect(&case);
                assert!(idx.was_reset(), "{case}");
                assert_eq!(idx.count().unwrap(), 0, "{case}");
                idx.upsert(vec![doc("b", "hello", 2)], true).unwrap();
                assert_eq!(idx.search("hello".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 1, "{case}");
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }

    #[test]
    fn unreadable_segment_file_never_resets() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir("unreadable_segment");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        drop(idx);

        let store = segment_files(&path, "store").remove(0);
        let set_mode = |mode| std::fs::set_permissions(&store, std::fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        if std::fs::read(&store).is_ok() {
            set_mode(0o644); // running as root: permissions are not enforced
            eprintln!("skipping unreadable_segment_file_never_resets: permissions not enforced");
            return;
        }
        let res = TantivyIndex::open(path.clone(), sample_schema(), opts(true));
        set_mode(0o644);
        assert!(res.is_err(), "a permission error must be returned, not reset");
        drop(res);

        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert!(!idx.was_reset());
        assert_eq!(idx.count().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn transient_error_never_resets() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir("transient");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        drop(idx);

        // An unreadable meta.json is an I/O error, not a broken index.
        let meta = format!("{path}/meta.json");
        let set_mode = |mode| std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        if std::fs::read(&meta).is_ok() {
            set_mode(0o644); // running as root: permissions are not enforced
            eprintln!("skipping transient_error_never_resets: permissions not enforced");
            return;
        }
        let res = TantivyIndex::open(path.clone(), sample_schema(), opts(true));
        set_mode(0o644);
        assert!(res.is_err(), "a permission error must be returned, not reset");
        drop(res);

        // Nothing was deleted: the data is back once the file is readable.
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert_eq!(idx.count().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reset_keeps_files_that_are_not_tantivy_s() {
        let path = temp_dir("keep_other");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        drop(idx);
        std::fs::write(format!("{path}/settings.json"), "{}").unwrap();
        std::fs::create_dir(format!("{path}/attachments")).unwrap();
        std::fs::write(format!("{path}/attachments/photo.jpg"), "jpg").unwrap();
        let segment_files = || {
            std::fs::read_dir(&path)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name().to_str().is_some_and(is_tantivy_file))
                .count()
        };
        assert!(segment_files() > 2, "expected meta.json, .managed.json and segment files");

        // Corruption reset.
        std::fs::write(format!("{path}/meta.json"), "garbage").unwrap();
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        idx.close();
        drop(idx);

        // Schema-change reset.
        let mut other = sample_schema();
        other.fields.push(f("extra", FieldKind::Text, true, false, false));
        let idx = TantivyIndex::open(path.clone(), other, opts(true)).unwrap();
        assert_eq!(idx.count().unwrap(), 0);

        assert_eq!(std::fs::read_to_string(format!("{path}/settings.json")).unwrap(), "{}");
        assert!(std::path::Path::new(&format!("{path}/attachments/photo.jpg")).exists());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reset_refuses_while_another_writer_holds_the_lock() {
        let path = temp_dir("locked_reset");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.close();
        drop(idx);
        std::fs::write(format!("{path}/meta.json"), "garbage").unwrap();

        // Stands in for a writer in another process.
        let dir = MmapDirectory::open(&path).unwrap();
        let lock = dir.acquire_lock(&INDEX_WRITER_LOCK).unwrap();
        assert!(TantivyIndex::open(path.clone(), sample_schema(), opts(true)).is_err());
        assert_eq!(std::fs::read_to_string(format!("{path}/meta.json")).unwrap(), "garbage");

        drop(lock);
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn only_a_busy_lock_is_reported_as_in_use() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir("lock_kinds");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        idx.close();
        drop(idx);
        let message = |res: Result<TantivyIndex>| format!("{:?}", res.err().expect("open should fail"));

        // Held by another writer: "in use", and nothing is reset even with
        // reset on.
        let dir = MmapDirectory::open(&path).unwrap();
        let lock = dir.acquire_lock(&INDEX_WRITER_LOCK).unwrap();
        let busy = message(TantivyIndex::open(path.clone(), sample_schema(), opts(true)));
        assert!(busy.contains("is in use"), "{busy}");
        drop(lock);

        // Lock file cannot be opened: an I/O error, not "in use".
        let lock_file = format!("{path}/.tantivy-writer.lock");
        std::fs::write(&lock_file, "").unwrap();
        let set_mode = |mode| std::fs::set_permissions(&lock_file, std::fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        if std::fs::OpenOptions::new().write(true).open(&lock_file).is_ok() {
            set_mode(0o644); // running as root: permissions are not enforced
            eprintln!("skipping the permission half: permissions not enforced");
        } else {
            let denied = message(TantivyIndex::open(path.clone(), sample_schema(), opts(true)));
            set_mode(0o644);
            assert!(!denied.contains("is in use"), "{denied}");
            assert!(denied.to_lowercase().contains("permission denied"), "{denied}");
        }

        // Both errors left the data alone.
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        assert_eq!(idx.count().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reordered_fields_keep_the_index() {
        let path = temp_dir("reorder");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello world", 1), doc("b", "rust search", 5)], true).unwrap();
        idx.close();
        drop(idx);

        let mut reordered = sample_schema();
        reordered.fields.reverse();
        let idx = TantivyIndex::open(path.clone(), reordered.clone(), opts(true)).unwrap();
        assert!(!idx.was_reset(), "{:?}", idx.reset_reason());
        assert_eq!(idx.count().unwrap(), 2);

        // Everything still works through the schema stored on disk.
        idx.upsert(vec![doc("c", "hello rust", 9)], true).unwrap();
        assert_eq!(keys(&idx.list(Some("rank".into()), true, 0, 10, None).unwrap()), ["c", "b", "a"]);
        assert_eq!(idx.search("hello".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 2);
        let a: Json = serde_json::from_str(&idx.get_by_id("a".into(), None).unwrap().unwrap()).unwrap();
        assert_eq!(a, serde_json::from_str::<Json>(&doc("a", "hello world", 1)).unwrap());
        let only_key = idx.get_by_id("b".into(), Some(vec!["key".into()])).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Json>(&only_key).unwrap(), json!({"key": "b"}));

        // Reopening in the same process (hot restart) in the original order
        // reuses the open index instead of failing.
        let again = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        assert_eq!(again.count().unwrap(), 3);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn schema_mismatch_lists_what_changed() {
        let base = build_schema(&sample_schema()).unwrap();
        let mut other = sample_schema();
        other.fields.retain(|fd| fd.name != "weight"); // removed
        other.fields.push(f("tags", FieldKind::Text, true, false, false)); // added
        let flag = other.fields.iter_mut().find(|fd| fd.name == "flag").unwrap();
        flag.fast = false; // changed
        let mismatch = SchemaMismatch::between(&base, &build_schema(&other).unwrap());
        assert_eq!(mismatch.added, ["tags"]);
        assert_eq!(mismatch.removed, ["weight"]);
        assert_eq!(mismatch.changed, ["flag (Bool stored fast → Bool stored)"]);
        assert_eq!(
            mismatch.to_string(),
            "index was created with a different schema: added: tags; removed: weight; \
             changed: flag (Bool stored fast → Bool stored)"
        );

        let mut reordered = sample_schema();
        reordered.fields.reverse();
        assert!(SchemaMismatch::between(&base, &build_schema(&reordered).unwrap()).is_empty());

        // A tokenizer change is spelled out too.
        let mut exact_body = sample_schema();
        exact_body.fields.iter_mut().find(|fd| fd.name == "body").unwrap().tokenized = false;
        let mismatch = SchemaMismatch::between(&base, &build_schema(&exact_body).unwrap());
        assert_eq!(mismatch.changed, ["body (Text stored indexed tokenized(default) → Text stored indexed)"]);
    }

    #[test]
    fn mismatch_details_reach_the_error_and_the_reset_reason() {
        let path = temp_dir("mismatch_details");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        assert!(!idx.was_reset());
        assert_eq!(idx.reset_reason(), None);
        let mut other = sample_schema();
        other.fields.push(f("tags", FieldKind::Text, true, false, false));

        // Still open in this process, reset off: error names the field.
        let err = format!("{:?}", TantivyIndex::open(path.clone(), other.clone(), opts(false)).err().unwrap());
        assert!(err.contains("added: tags"), "{err}");
        idx.close();
        drop(idx);

        // Not open, reset off: same details, nothing deleted.
        let err = format!("{:?}", TantivyIndex::open(path.clone(), other.clone(), opts(false)).err().unwrap());
        assert!(err.contains("added: tags"), "{err}");

        // Reset on: reset, and the reason says why.
        let idx = TantivyIndex::open(path.clone(), other.clone(), opts(true)).unwrap();
        assert!(idx.was_reset());
        assert_eq!(
            idx.reset_reason().as_deref(),
            Some("index was created with a different schema: added: tags")
        );
        assert_eq!(idx.count().unwrap(), 0);

        // A later open that reuses this index reports the same reset.
        let reused = TantivyIndex::open(path.clone(), other.clone(), opts(true)).unwrap();
        assert!(reused.was_reset());
        idx.close();
        drop((idx, reused));

        // A fresh open of the rebuilt index is not a reset.
        let idx = TantivyIndex::open(path.clone(), other, opts(true)).unwrap();
        assert!(!idx.was_reset());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn corruption_reset_is_reported_with_a_short_reason() {
        let path = temp_dir("corrupt_reason");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.close();
        drop(idx);
        // tantivy quotes the broken file in its error; keep the reason short.
        std::fs::write(format!("{path}/meta.json"), "x".repeat(10_000)).unwrap();
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        assert!(idx.was_reset());
        let reason = idx.reset_reason().unwrap();
        assert!(reason.contains("Meta file"), "{reason}");
        assert!(reason.chars().count() <= MAX_RESET_REASON_CHARS);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// Snapshot guard for `build_schema` → tantivy `Schema` mapping.
    /// Changing it invalidates existing on-disk schemas (forcing rebuilds);
    /// only update alongside a breaking note in CHANGELOG.md.
    #[test]
    fn schema_mapping_is_unchanged() {
        let g = |name: &str, kind, stored, indexed, tokenized, fast| FieldDef {
            name: String::from(name), kind, stored, indexed, tokenized, fast,
        };
        let def = SchemaDef {
            id_field: "id".into(),
            fields: vec![
                g("id", FieldKind::Text, true, true, false, false),
                g("body", FieldKind::Text, false, true, true, false),
                g("tag", FieldKind::Text, true, true, false, true),
                g("label", FieldKind::Text, true, false, false, true),
                g("flag", FieldKind::Bool, true, true, false, true),
                g("rank", FieldKind::I64, true, true, false, true),
                g("size", FieldKind::U64, false, false, false, true),
                g("weight", FieldKind::F64, true, false, false, false),
            ],
        };
        let text = |record: &str, tokenizer: &str| json!({"record": record, "fieldnorms": true, "tokenizer": tokenizer});
        let num = |indexed: bool, fast: bool, stored: bool| json!({"indexed": indexed, "fieldnorms": false, "fast": fast, "stored": stored});
        let expected = json!([
            {"name": "id", "type": "text", "options": {"indexing": text("basic", "raw"), "stored": true, "fast": false}},
            {"name": "body", "type": "text", "options": {"indexing": text("position", "default"), "stored": false, "fast": false}},
            {"name": "tag", "type": "text", "options": {"indexing": text("basic", "raw"), "stored": true, "fast": {"with_tokenizer": "raw"}}},
            {"name": "label", "type": "text", "options": {"stored": true, "fast": {"with_tokenizer": "raw"}}},
            {"name": "flag", "type": "bool", "options": num(true, true, true)},
            {"name": "rank", "type": "i64", "options": num(true, true, true)},
            {"name": "size", "type": "u64", "options": num(false, true, false)},
            {"name": "weight", "type": "f64", "options": num(false, false, true)},
        ]);
        let actual = serde_json::to_value(build_schema(&def).unwrap()).unwrap();
        assert_eq!(
            actual, expected,
            "build_schema changed: existing indexes will no longer match and will be \
             rebuilt (or fail to open). See this test's doc comment."
        );
    }

    #[test]
    fn only_tantivy_file_names_are_recognised() {
        let uuid = "0123456789abcdef0123456789abcdef";
        for ext in ["idx", "pos", "term", "store", "fast", "fieldnorm", "7.del", "0.del"] {
            assert!(is_tantivy_file(&format!("{uuid}.{ext}")), "{ext}");
        }
        assert!(is_tantivy_file("meta.json"));
        assert!(is_tantivy_file(".managed.json"));
        for name in [
            "settings.json",
            "notes.db",
            ".tantivy-writer.lock",
            "0123456789ABCDEF0123456789ABCDEF.idx", // tantivy writes lowercase
            "0123456789abcdef0123456789abcde.idx",  // 31 characters
            "0123456789abcdef0123456789abcdeg.idx", // not hex
            &format!("{uuid}.txt"),
            &format!("{uuid}.del"),
            &format!("{uuid}.x.del"),
            uuid,
        ] {
            assert!(!is_tantivy_file(name), "{name}");
        }
    }

    #[test]
    fn bad_document_writes_nothing() {
        let path = temp_dir("atomic");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        let res = idx.upsert(vec![doc("a", "x", 1), r#"{"body":"no key"}"#.into()], true);
        assert!(res.is_err());
        assert_eq!(idx.count().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn independent_indexes_with_different_schemas() {
        let (p1, p2) = (temp_dir("multi_a"), temp_dir("multi_b"));
        let minimal = SchemaDef {
            id_field: "uid".into(),
            fields: vec![f("uid", FieldKind::Text, true, false, false), f("text", FieldKind::Text, true, true, false)],
        };
        let a = TantivyIndex::open(p1.clone(), sample_schema(), opts(false)).unwrap();
        let b = TantivyIndex::open(p2.clone(), minimal, opts(false)).unwrap();
        a.upsert(vec![doc("a", "shared word", 1)], true).unwrap();
        b.upsert(vec![r#"{"uid":"u1","text":"shared word"}"#.into(), r#"{"uid":"u2","text":"other"}"#.into()], true).unwrap();
        assert_eq!(a.count().unwrap(), 1);
        assert_eq!(b.count().unwrap(), 2);
        assert_eq!(b.search("shared".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&p1);
        let _ = std::fs::remove_dir_all(&p2);
    }

    #[test]
    fn crud_sort_search_and_schema_change() {
        let path = temp_dir("crud");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        idx.upsert(vec![doc("a", "hello world", 1), doc("b", "rust search", 5), doc("c", "hello rust", 9)], true).unwrap();
        // upsert replaces, not duplicates
        idx.upsert(vec![doc("a", "hello again", 2)], true).unwrap();
        assert_eq!(idx.count().unwrap(), 3);

        // every field kind round-trips
        let a: Json = serde_json::from_str(&idx.get_by_id("a".into(), None).unwrap().unwrap()).unwrap();
        assert_eq!(a, serde_json::from_str::<Json>(&doc("a", "hello again", 2)).unwrap());
        assert!(idx.get_by_id("missing".into(), None).unwrap().is_none());

        // sorting works on every fast field kind
        for field in ["rank", "size", "weight", "label"] {
            assert_eq!(keys(&idx.list(Some(field.into()), true, 0, 10, None).unwrap()), ["c", "b", "a"], "{field}");
            assert_eq!(keys(&idx.list(Some(field.into()), false, 0, 10, None).unwrap()), ["a", "b", "c"], "{field}");
        }
        assert_eq!(keys(&idx.list(Some("rank".into()), true, 1, 1, None).unwrap()), ["b"]);
        assert!(idx.list(Some("body".into()), true, 0, 10, None).is_err()); // not fast

        assert_eq!(idx.search("hello".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 2);
        assert_eq!(idx.search("hello".into(), vec!["body".into()], 0, 10, None, None, None, None).unwrap().len(), 2);
        assert!(idx.search("hello".into(), vec!["nope".into()], 0, 10, None, None, None, None).is_err());

        idx.delete(vec!["b".into()], true).unwrap();
        assert_eq!(idx.count().unwrap(), 2);
        drop(idx);

        // reopening with the same schema keeps data
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        assert_eq!(idx.count().unwrap(), 2);
        idx.clear().unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        drop(idx);

        // a different schema: error without reset, fresh index with reset
        let mut other = sample_schema();
        other.fields.push(f("extra", FieldKind::Text, true, false, false));
        assert!(TantivyIndex::open(path.clone(), other.clone(), opts(false)).is_err());
        let idx = TantivyIndex::open(path.clone(), other, opts(true)).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        drop(idx);

        // invalid id fields are rejected
        for bad_id in ["body", "rank", "missing"] {
            let mut bad = sample_schema();
            bad.id_field = bad_id.into();
            assert!(TantivyIndex::open(path.clone(), bad, opts(true)).is_err(), "{bad_id}");
        }
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn committed_write_is_visible_immediately() {
        let path = temp_dir("visible");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();

        idx.upsert(vec![doc("a", "hello", 1)], true).unwrap();
        assert_eq!(idx.count().unwrap(), 1);
        assert!(idx.get_by_id("a".into(), None).unwrap().is_some());
        assert_eq!(idx.search("hello".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 1);

        idx.delete(vec!["a".into()], true).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.get_by_id("a".into(), None).unwrap().is_none());

        idx.upsert(vec![doc("b", "x", 1), doc("c", "y", 2)], true).unwrap();
        idx.clear().unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.list(None, true, 0, 10, None).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn uncommitted_write_is_invisible_until_commit() {
        let path = temp_dir("uncommitted");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello", 1)], false).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.get_by_id("a".into(), None).unwrap().is_none());
        assert!(idx.search("hello".into(), vec![], 0, 10, None, None, None, None).unwrap().is_empty());

        idx.commit().unwrap();
        assert_eq!(idx.count().unwrap(), 1);
        assert!(idx.get_by_id("a".into(), None).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reopen_handle_sees_commits_from_other_handle() {
        let path = temp_dir("shared");
        let first = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        let second = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        first.upsert(vec![doc("a", "x", 1)], true).unwrap();
        assert_eq!(second.count().unwrap(), 1);
        second.delete(vec!["a".into()], true).unwrap();
        assert_eq!(first.count().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn writer_options_are_validated() {
        let path = temp_dir("options");
        let with = |mb: u32, threads: u32| IndexOptions {
            reset_on_schema_change: true,
            writer_memory_mb: mb,
            writer_threads: threads,
        };
        for (mb, threads) in [(15, 0), (14, 1), (20, 2), (200, 9), (4001, 1)] {
            let err = TantivyIndex::open(path.clone(), sample_schema(), with(mb, threads));
            assert!(err.is_err(), "{mb} MB / {threads} threads should be rejected");
        }
        // Rejected before touching the disk.
        assert!(!std::path::Path::new(&path).exists());

        let idx = TantivyIndex::open(path.clone(), sample_schema(), with(60, 2)).unwrap();
        idx.upsert((0..100).map(|i| doc(&format!("k{i}"), "x", i)).collect(), true).unwrap();
        assert_eq!(idx.count().unwrap(), 100);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn default_options_are_safe() {
        let o = IndexOptions::default();
        assert!(!o.reset_on_schema_change);
        assert_eq!((o.writer_memory_mb, o.writer_threads), (15, 1));
        assert!(o.validate().is_ok());
    }

    #[test]
    fn apply_batch_is_one_segment_and_ordered() {
        let path = temp_dir("apply");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.apply((0..50).map(|i| doc(&format!("k{i}"), "x", i)).collect(), vec![], true).unwrap();
        assert_eq!(idx.count().unwrap(), 50);
        assert_eq!(idx.searcher().segment_readers().len(), 1);

        // deletes run first, so an id in both lists ends up upserted;
        // a repeated id in upserts keeps its last version.
        idx.apply(
            vec![doc("k1", "kept", 100), doc("k2", "first", 1), doc("k2", "second", 2)],
            vec!["k0".into(), "k1".into()],
            true,
        )
        .unwrap();
        assert_eq!(idx.count().unwrap(), 49);
        assert!(idx.get_by_id("k0".into(), None).unwrap().is_none());
        let body = |id: &str| -> Json {
            serde_json::from_str::<Json>(&idx.get_by_id(id.into(), None).unwrap().unwrap()).unwrap()["body"].clone()
        };
        assert_eq!(body("k1"), "kept");
        assert_eq!(body("k2"), "second");
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn apply_with_bad_document_changes_nothing() {
        let path = temp_dir("apply_bad");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "x", 1)], true).unwrap();
        let res = idx.apply(vec![doc("b", "y", 2), r#"{"body":"no key"}"#.into()], vec!["a".into()], true);
        assert!(res.is_err());
        assert_eq!(idx.count().unwrap(), 1);
        assert!(idx.get_by_id("a".into(), None).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn fuzzy_and_prefix_search() {
        let path = temp_dir("fuzzy");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "Meeting about the flutter release", 1), doc("b", "grocery list", 2)], true)
            .unwrap();
        let hits = |q: &str, fz: Option<FuzzyOptions>| -> Vec<String> {
            let hits = idx.search(q.into(), vec![], 0, 10, fz, None, None, None).unwrap();
            hits.iter()
                .map(|h| serde_json::from_str::<Json>(&h.doc_json).unwrap()["key"].as_str().unwrap().to_string())
                .collect()
        };
        let fz = || Some(FuzzyOptions::default());

        // Exact search does not match typos or word beginnings.
        assert_eq!(hits("meeting", None), ["a"]);
        assert!(hits("meet", None).is_empty());
        assert!(hits("meating", None).is_empty());

        // Defaults: prefix + 1 edit + transposition as one edit.
        assert_eq!(hits("meeting", fz()), ["a"]);
        assert_eq!(hits("meet", fz()), ["a"], "prefix");
        assert_eq!(hits("flutt", fz()), ["a"], "prefix");
        assert_eq!(hits("meating", fz()), ["a"], "substitution");
        assert_eq!(hits("fluttr", fz()), ["a"], "deletion");
        assert_eq!(hits("fultter", fz()), ["a"], "transposition");
        assert!(hits("xyz", fz()).is_empty());

        // prefix = false: typos only.
        let no_prefix = || Some(FuzzyOptions { prefix: false, ..FuzzyOptions::default() });
        assert!(hits("meet", no_prefix()).is_empty());
        assert_eq!(hits("meating", no_prefix()), ["a"]);

        // distance 0 + prefix: plain search-as-you-type, no typo tolerance.
        let prefix_only = || Some(FuzzyOptions { distance: 0, ..FuzzyOptions::default() });
        assert_eq!(hits("meet", prefix_only()), ["a"]);
        assert!(hits("meating", prefix_only()).is_empty());

        // distance 2 catches two edits.
        let two = || Some(FuzzyOptions { distance: 2, prefix: false, ..FuzzyOptions::default() });
        assert!(hits("maating", fz()).is_empty());
        assert_eq!(hits("maating", two()), ["a"]);

        // Out-of-range distance is rejected, even with limit 0.
        for limit in [0, 10] {
            let bad = Some(FuzzyOptions { distance: 3, ..FuzzyOptions::default() });
            assert!(idx.search("meet".into(), vec![], 0, limit, bad, None, None, None).is_err());
        }
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn fuzzy_never_touches_exact_match_fields() {
        let path = temp_dir("fuzzy_exact");
        let schema = SchemaDef {
            id_field: "id".into(),
            fields: vec![
                f("id", FieldKind::Text, true, false, false),
                f("tag", FieldKind::Text, true, false, false),
                f("body", FieldKind::Text, true, true, false),
            ],
        };
        let idx = TantivyIndex::open(path.clone(), schema, opts(true)).unwrap();
        let d = |id: &str, tag: &str, body: &str| json!({"id": id, "tag": tag, "body": body}).to_string();
        idx.upsert(vec![d("n1", "work", "grocery list"), d("n2", "home", "meeting agenda"), d("n3", "home", "flutter release")], true)
            .unwrap();
        let ids = |q: &str, fields: &[&str]| -> Vec<String> {
            let fields = fields.iter().map(|s| s.to_string()).collect();
            let hits = idx.search(q.into(), fields, 0, 10, Some(FuzzyOptions::default()), None, None, Some(QuerySyntax::Lenient)).unwrap();
            let mut ids: Vec<String> = hits
                .iter()
                .map(|h| serde_json::from_str::<Json>(&h.doc_json).unwrap()["id"].as_str().unwrap().to_string())
                .collect();
            ids.sort();
            ids
        };

        // fields = []: words search the full-text fields only
        assert!(ids("🎉", &[]).is_empty(), "emoji must not match every id");
        assert!(ids("n5", &[]).is_empty(), "n5 is one edit from every id");
        assert!(ids("wor", &[]).is_empty(), "no prefix match on the tag 'work'");
        assert!(ids("n1", &[]).is_empty(), "ids are not searched by plain words");
        // exact-match fields are still reachable with `field:`, exactly
        assert_eq!(ids("id:n1", &[]), ["n1"]);
        assert!(ids("id:n5", &[]).is_empty());
        assert_eq!(ids("tag:home", &[]), ["n2", "n3"]);
        assert!(ids("tag:hom", &[]).is_empty());
        // fuzzy still works on words
        assert_eq!(ids("meet", &[]), ["n2"]);
        assert_eq!(ids("fultter", &[]), ["n3"]);

        // an exact-match field listed in `fields` is searched, but exactly
        assert_eq!(ids("n1", &["id", "body"]), ["n1"]);
        assert!(ids("n5", &["id", "body"]).is_empty());
        assert_eq!(ids("meating", &["id", "body"]), ["n2"]);
        let _ = std::fs::remove_dir_all(&path);

        // a schema with no full-text field still searches its text fields
        let path = temp_dir("fuzzy_exact_only");
        let schema = SchemaDef {
            id_field: "id".into(),
            fields: vec![f("id", FieldKind::Text, true, false, false)],
        };
        let idx = TantivyIndex::open(path.clone(), schema, opts(true)).unwrap();
        idx.upsert(vec![json!({"id": "n1"}).to_string(), json!({"id": "n2"}).to_string()], true).unwrap();
        let hits = idx.search("n1".into(), vec![], 0, 10, Some(FuzzyOptions::default()), None, None, None).unwrap();
        assert_eq!(hits.len(), 1, "exact, not fuzzy");
        let _ = std::fs::remove_dir_all(&path);
    }

    fn one_doc_index(tag: &str, body: &str) -> (String, TantivyIndex) {
        let path = temp_dir(tag);
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", body, 1)], true).unwrap();
        (path, idx)
    }

    #[test]
    fn plain_text_is_escaped_literally() {
        assert_eq!(escape_plain(r#"it's 10:30 AND (x)"#), r#"it\'s 10\:30 \AND \(x\)"#);
        assert_eq!(escape_plain("  नमस्ते   🎉 and OR  "), r"नमस्ते 🎉 and \OR");
        assert_eq!(escape_plain(r#"a\b "q" -n +m ^2 ~ * [ { }"#), r#"a\\b \"q\" \-n \+m \^2 \~ \* \[ \{ \}"#);
        assert_eq!(escape_plain(""), "");
    }

    #[test]
    fn search_box_text_never_fails() {
        let (path, idx) = one_doc_index("syntax", "it's a c++ meeting at 10:30 (room 2) to-do");
        let run = |q: &str, fz: Option<FuzzyOptions>, syntax: Option<QuerySyntax>| {
            idx.search(q.into(), vec![], 0, 10, fz, None, None, syntax).map(|h| h.len())
        };
        let typed = [
            "it's", "10:30", "\"meet", "(room", "meeting:", "a AND", "^", "[", "{", "}", "\"", "()",
            "c++", "to-do", "meeting -room", "a OR OR b", "title:x", "\\", "*", "  ", "",
        ];
        for q in typed {
            for fz in [None, Some(FuzzyOptions::default())] {
                for syntax in [None, Some(QuerySyntax::Plain), Some(QuerySyntax::Lenient)] {
                    assert!(run(q, fz.clone(), syntax).is_ok(), "{q:?} {syntax:?} fuzzy={}", fz.is_some());
                }
            }
        }

        // Plain (the default) finds what the user typed, characters and all
        for q in ["it's", "10:30", "\"meet", "(room", "meeting:", "to-do", "meeting -room", "a AND"] {
            assert_eq!(run(q, Some(FuzzyOptions::default()), None).unwrap(), 1, "{q:?}");
        }
        assert_eq!(run("10:30", None, None).unwrap(), 1);
        // ...and syntax characters alone match nothing, without an error
        for q in ["^", "[", "\"", "()", "*"] {
            assert_eq!(run(q, None, None).unwrap(), 0, "{q:?}");
        }
        // In Plain, `-` and `field:` are text: no exclusion, no field lookup
        assert_eq!(run("meeting -room", None, None).unwrap(), 1);
        assert_eq!(run("key:a", None, None).unwrap(), 0);
        // Lenient keeps the syntax
        assert_eq!(run("meeting -room", None, Some(QuerySyntax::Lenient)).unwrap(), 0);
        assert_eq!(run("key:a", None, Some(QuerySyntax::Lenient)).unwrap(), 1);
        // Strict reports syntax errors
        assert!(run("it's", None, Some(QuerySyntax::Strict)).is_err());
        assert!(run("10:30", None, Some(QuerySyntax::Strict)).is_err());
        assert_eq!(run("key:a", None, Some(QuerySyntax::Strict)).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn short_words_allow_no_typos() {
        assert_eq!([0, 1, 2, 3, 5, 6, 12].map(|n| word_distance(&"a".repeat(n), 2)), [0, 0, 0, 1, 1, 2, 2]);
        assert_eq!(word_distance("meeting", 1), 1);
        assert_eq!(word_distance("नमस्ते", 2), 2, "counted in characters, not bytes");

        let path = temp_dir("short_words");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "notes about the x-ray", 1), doc("b", "meeting agenda", 2), doc("c", "grocery list", 3)], true)
            .unwrap();
        let hits = |q: &str, fz: FuzzyOptions| -> Vec<String> {
            let hits = idx.search(q.into(), vec![], 0, 10, Some(fz), None, None, None).unwrap();
            let mut keys: Vec<String> = hits
                .iter()
                .map(|h| serde_json::from_str::<Json>(&h.doc_json).unwrap()["key"].as_str().unwrap().to_string())
                .collect();
            keys.sort();
            keys
        };
        let fz = FuzzyOptions::default;

        // one or two letters: prefix only, not "any letter"
        assert_eq!(hits("x", fz()), ["a"]);
        assert_eq!(hits("me", fz()), ["b"]);
        assert!(hits("q", fz()).is_empty());
        assert!(hits("n5", fz()).is_empty(), "n5 must not match 'notes'");
        // longer words keep their typo tolerance
        assert_eq!(hits("meet", fz()), ["b"]);
        assert_eq!(hits("meat", fz()), ["b"]);
        assert_eq!(hits("groceyr", fz()), ["c"]);
        // distance 2 is used only from 6 characters on
        let two = FuzzyOptions { distance: 2, prefix: false, ..fz() };
        assert!(hits("maat", two.clone()).is_empty(), "4 letters: 1 edit at most");
        assert_eq!(hits("maating", two), ["b"]);

        // snippets mark the same words the search matched
        let marked_x = idx
            .search("x".into(), vec![], 0, 10, Some(fz()), None, Some(vec![SnippetField { field: "body".into(), max_bytes: 0 }]), None)
            .unwrap();
        assert_eq!(marked_x.len(), 1);
        assert_eq!(marked(&marked_x[0].snippets[0]), ["x"]);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn result_window_is_capped() {
        let (path, idx) = one_doc_index("window", "hello");
        let search = |offset: usize, limit: usize| idx.search("hello".into(), vec![], offset, limit, None, None, None, None);
        let list = |offset: usize, limit: usize| idx.list(Some("rank".into()), true, offset, limit, None);

        assert_eq!(search(0, MAX_RESULT_WINDOW).unwrap().len(), 1);
        assert!(search(MAX_RESULT_WINDOW - 10, 10).unwrap().is_empty());
        assert!(list(0, MAX_RESULT_WINDOW).is_ok());
        for (offset, limit) in [(0, MAX_RESULT_WINDOW + 1), (MAX_RESULT_WINDOW, 1), (usize::MAX, 1), (1, usize::MAX), (usize::MAX, 0)] {
            let err = format!("{:#}", search(offset, limit).unwrap_err());
            assert!(err.contains("offset + limit must be at most 100000"), "{err}");
            assert!(list(offset, limit).is_err());
        }
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_panic_while_writing_does_not_break_the_index() {
        let (path, idx) = one_doc_index("poison", "kept");
        let half = TantivyDocument::parse_json(&idx.inner.schema, &doc("half", "half written", 2)).unwrap();

        // a panic in the middle of a batch, with the writer locked
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = idx.with_writer(|writer| -> Result<()> {
                writer.add_document(half)?;
                panic!("simulated bug while writing");
            });
        }));
        assert!(crashed.is_err());

        // every operation still works, and the half-written batch was dropped
        idx.upsert(vec![doc("b", "after", 3)], true).unwrap();
        assert_eq!(keys(&idx.list(None, true, 0, 10, None).unwrap()).len(), 2);
        assert!(idx.get_by_id("half".into(), None).unwrap().is_none(), "rolled back, never committed");
        assert_eq!(idx.search("after".into(), vec![], 0, 10, None, None, None, None).unwrap().len(), 1);
        idx.commit().unwrap();
        assert!(idx.get_by_id("half".into(), None).unwrap().is_none());
        // and it can be opened again in the same process, and closed
        let again = TantivyIndex::open(path.clone(), sample_schema(), opts(false)).unwrap();
        assert_eq!(again.count().unwrap(), 2);
        idx.close();
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn select_returns_only_the_requested_fields() {
        let path = temp_dir("select");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello", 1), doc("b", "world", 2)], true).unwrap();
        let parse = |j: &String| serde_json::from_str::<Json>(j).unwrap();
        let select = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());

        // every kind keeps its value, and nothing else is returned
        let wanted = select(&["key", "flag", "rank", "size", "weight"]);
        let a = json!({"key": "a", "flag": false, "rank": 1, "size": 10, "weight": 0.5});
        let b = json!({"key": "b", "flag": true, "rank": 2, "size": 20, "weight": 1.0});
        let listed = idx.list(Some("rank".into()), true, 0, 10, wanted.clone()).unwrap();
        assert_eq!(listed.iter().map(parse).collect::<Vec<_>>(), [b, a.clone()]);
        assert_eq!(parse(&idx.get_by_id("a".into(), wanted.clone()).unwrap().unwrap()), a);
        assert!(idx.get_by_id("missing".into(), wanted).unwrap().is_none());

        // sorting by a field that is not returned still works
        let listed = idx.list(Some("rank".into()), false, 0, 10, select(&["key"])).unwrap();
        assert_eq!(keys(&listed), ["a", "b"]);

        // search: same fields, while the search itself still runs on `body`,
        // which is not returned; scores and order are unchanged
        let fz = || Some(FuzzyOptions::default());
        let full = idx.search("hello".into(), vec![], 0, 10, fz(), None, None, None).unwrap();
        let slim = idx.search("hello".into(), vec![], 0, 10, fz(), select(&["key", "rank"]), None, None).unwrap();
        assert_eq!(slim.len(), 1);
        assert_eq!(parse(&slim[0].doc_json), json!({"key": "a", "rank": 1}));
        assert_eq!(slim[0].score, full[0].score);
        let all: Vec<f32> = idx.search("hello OR world".into(), vec![], 0, 10, None, None, None, Some(QuerySyntax::Lenient)).unwrap().iter().map(|h| h.score).collect();
        let sel: Vec<f32> = idx.search("hello OR world".into(), vec![], 0, 10, None, select(&["key"]), None, Some(QuerySyntax::Lenient)).unwrap().iter().map(|h| h.score).collect();
        assert_eq!(all, sel);

        // unknown fields are an error, not silently missing
        assert!(idx.list(None, true, 0, 10, select(&["nope"])).is_err());
        assert!(idx.get_by_id("a".into(), select(&["nope"])).is_err());
        assert!(idx.search("hello".into(), vec![], 0, 10, None, select(&["nope"]), None, None).is_err());
        // ...even when no hits are asked for, like an invalid fuzzy distance
        assert!(idx.search("hello".into(), vec![], 0, 0, None, select(&["nope"]), None, None).is_err());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn zero_limit_returns_empty() {
        let path = temp_dir("zero_limit");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello", 1)], true).unwrap();
        assert!(idx.search("hello".into(), vec![], 0, 0, None, None, None, None).unwrap().is_empty());
        assert!(idx.search("hello".into(), vec![], 0, 0, Some(FuzzyOptions::default()), None, None, None).unwrap().is_empty());
        assert!(idx.list(None, true, 0, 0, None).unwrap().is_empty());
        assert!(idx.list(Some("rank".into()), true, 0, 0, None).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&path);
    }

    fn snippet_schema() -> SchemaDef {
        SchemaDef {
            id_field: "key".into(),
            fields: vec![
                f("key", FieldKind::Text, true, false, false),
                f("title", FieldKind::Text, true, true, false),
                f("body", FieldKind::Text, true, true, false),
                f("tag", FieldKind::Text, true, false, false),
                FieldDef { stored: false, ..f("hidden", FieldKind::Text, true, true, false) },
                f("rank", FieldKind::I64, true, false, true),
            ],
        }
    }

    fn snip(field: &str, max_bytes: u32) -> SnippetField {
        SnippetField { field: field.into(), max_bytes }
    }

    /// The marked words of a snippet, read through its UTF-16 offsets the way
    /// Dart reads them.
    fn marked(s: &FieldSnippet) -> Vec<String> {
        let units: Vec<u16> = s.text.encode_utf16().collect();
        s.highlights
            .iter()
            .map(|h| String::from_utf16(&units[h.start as usize..h.end as usize]).unwrap())
            .collect()
    }

    /// Opens a snippet fixture index holding `docs` as (key, title, body).
    fn snippet_index(tag: &str, docs: &[(&str, &str, &str)]) -> (String, TantivyIndex) {
        let path = temp_dir(tag);
        let idx = TantivyIndex::open(path.clone(), snippet_schema(), opts(true)).unwrap();
        let docs = docs
            .iter()
            .map(|(k, t, b)| json!({"key": k, "title": t, "body": b, "tag": "x", "hidden": b, "rank": 1}).to_string())
            .collect();
        idx.upsert(docs, true).unwrap();
        (path, idx)
    }

    #[test]
    fn snippets_mark_the_matched_words() {
        let filler = |w: &str| vec![w; 60].join(" ");
        let body = format!("{} we discussed the meeting agenda {}", filler("lorem"), filler("ipsum"));
        let (path, idx) = snippet_index("snip_basic", &[("a", "Weekly meeting", &body), ("b", "groceries", "milk")]);
        let search = |q: &str, sn: Vec<SnippetField>| {
            idx.search(q.into(), vec![], 0, 10, None, None, Some(sn), None).unwrap()
        };

        let hits = search("meeting", vec![snip("title", 150), snip("body", 60)]);
        assert_eq!(hits.len(), 1);
        let [title, excerpt] = &hits[0].snippets[..] else { panic!("{:?}", hits[0].snippets) };
        assert_eq!((title.field.as_str(), title.text.as_str()), ("title", "Weekly meeting"));
        assert_eq!(marked(title), ["meeting"]);
        assert!(!title.truncated_start && !title.truncated_end);
        assert_eq!(excerpt.field, "body");
        assert!(excerpt.text.len() <= 60 && excerpt.text.contains("meeting agenda"), "{excerpt:?}");
        assert_eq!(marked(excerpt), ["meeting"]);
        assert!(excerpt.truncated_start && excerpt.truncated_end);

        // max_bytes 0: the whole value
        let hits = search("meeting OR lorem", vec![snip("body", 0)]);
        let whole = &hits[0].snippets[0];
        assert_eq!(whole.text, body);
        assert_eq!(marked(whole).len(), 61);
        assert!(!whole.truncated_start && !whole.truncated_end);

        // the excerpt goes where the most matched words are
        let hits = search("discussed agenda", vec![snip("body", 40)]);
        assert_eq!(marked(&hits[0].snippets[0]), ["discussed", "agenda"]);

        // no snippets asked: none returned; snippets never change hits or scores
        let plain = idx.search("meeting".into(), vec![], 0, 10, None, None, None, None).unwrap();
        assert!(plain[0].snippets.is_empty() && search("meeting", vec![])[0].snippets.is_empty());
        let with = search("meeting", vec![snip("body", 0)]);
        assert_eq!((plain[0].score, &plain[0].doc_json), (with[0].score, &with[0].doc_json));
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn snippets_follow_the_query_structure() {
        let (path, idx) = snippet_index(
            "snip_query",
            &[("a", "Weekly meeting", "flutter release meeting"), ("b", "release notes", "nothing here")],
        );
        let search = |q: &str, fields: &[&str], sn: Vec<SnippetField>| {
            let fields = fields.iter().map(|s| s.to_string()).collect();
            idx.search(q.into(), fields, 0, 10, None, None, Some(sn), Some(QuerySyntax::Lenient)).unwrap()
        };
        let both = || vec![snip("title", 0), snip("body", 0)];

        // phrase: every word of it
        let hits = search("\"flutter release\"", &[], both());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippets.len(), 1);
        assert_eq!(marked(&hits[0].snippets[0]), ["flutter", "release"]);

        // a NOT word is never marked, even in a field it is not excluded from
        let hits = search("meeting -flutter", &["title"], both());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippets.len(), 1, "{:?}", hits[0].snippets);
        assert_eq!(hits[0].snippets[0].field, "title");

        // `field:word` marks only that field; original case is kept
        let hits = search("title:weekly", &["body"], both());
        assert_eq!(hits[0].snippets.len(), 1);
        assert_eq!(marked(&hits[0].snippets[0]), ["Weekly"]);

        // a field the query did not search gets no snippet
        let hits = search("meeting", &["title"], both());
        assert_eq!(hits[0].snippets.iter().map(|s| s.field.as_str()).collect::<Vec<_>>(), ["title"]);

        // a hit without the word in a snippet field gets no snippet for it
        let hits = search("release", &[], vec![snip("body", 0)]);
        assert_eq!(hits.len(), 2);
        for h in &hits {
            let key = serde_json::from_str::<Json>(&h.doc_json).unwrap()["key"].clone();
            assert_eq!(h.snippets.len(), usize::from(key == "a"), "{key}");
        }

        // snippets come in request order
        let hits = search("meeting", &[], vec![snip("body", 0), snip("title", 0)]);
        assert_eq!(hits[0].snippets.iter().map(|s| s.field.as_str()).collect::<Vec<_>>(), ["body", "title"]);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn fuzzy_and_prefix_matches_are_marked() {
        let (path, idx) = snippet_index(
            "snip_fuzzy",
            &[("a", "Meeting about the flutter release", "meetings meet meeting meat")],
        );
        let search = |q: &str, fields: &[&str], fz: FuzzyOptions, sn: &str| -> Vec<String> {
            let fields = fields.iter().map(|s| s.to_string()).collect();
            let hits = idx.search(q.into(), fields, 0, 10, Some(fz), None, Some(vec![snip(sn, 0)]), Some(QuerySyntax::Lenient)).unwrap();
            hits.first().map(|h| h.snippets.iter().flat_map(marked).collect()).unwrap_or_default()
        };
        let fz = FuzzyOptions::default;

        assert_eq!(search("meet", &[], fz(), "title"), ["Meeting"], "prefix");
        assert_eq!(search("meating", &[], fz(), "title"), ["Meeting"], "substitution");
        assert_eq!(search("fultter", &[], fz(), "title"), ["flutter"], "transposition");
        // the same rules as the search: prefix + 1 edit
        assert_eq!(search("meet", &[], fz(), "body"), ["meetings", "meet", "meeting", "meat"]);
        let no_prefix = FuzzyOptions { prefix: false, ..fz() };
        assert_eq!(search("meet", &[], no_prefix, "body"), ["meet", "meat"]);
        let exact_prefix = FuzzyOptions { distance: 0, ..fz() };
        assert_eq!(search("meet", &[], exact_prefix, "body"), ["meetings", "meet", "meeting"]);
        // a field outside the default fields stays exact, as in the search
        assert_eq!(search("body:meat", &["title"], fz(), "body"), ["meat"]);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn snippet_offsets_are_utf16() {
        let body = "🎉 Café — नमस्ते दुनिया, café 👍🏽 done";
        let (path, idx) = snippet_index("snip_utf16", &[("a", "t", body)]);
        let hits = idx
            .search("café दुनिया done".into(), vec![], 0, 10, None, None, Some(vec![snip("body", 0)]), None)
            .unwrap();
        let s = &hits[0].snippets[0];
        assert_eq!(marked(s), ["Café", "दुनिया", "café", "done"]);
        // the excerpt is cut on word boundaries even in multi-byte text
        let hits = idx
            .search("done".into(), vec![], 0, 10, None, None, Some(vec![snip("body", 12)]), None)
            .unwrap();
        let s = &hits[0].snippets[0];
        assert!(body.contains(&s.text) && s.truncated_start && !s.truncated_end, "{s:?}");
        assert_eq!(marked(s), ["done"]);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn snippet_fields_are_checked() {
        let (path, idx) = snippet_index("snip_errors", &[("a", "hello", "hello world")]);
        let search = |limit: usize, sn: Vec<SnippetField>| {
            idx.search("hello".into(), vec![], 0, limit, None, None, Some(sn), None)
        };
        for limit in [0, 10] {
            let err = |sn: Vec<SnippetField>| format!("{:#}", search(limit, sn).unwrap_err());
            assert!(err(vec![snip("nope", 150)]).contains("'nope' not in schema"));
            for bad in ["hidden", "tag", "rank", "key"] {
                assert!(err(vec![snip(bad, 150)]).contains("cannot make snippets"), "{bad}");
            }
            assert!(err(vec![snip("body", 150), snip("body", 0)]).contains("twice"));
        }

        // a snippet field need not be selected: only its excerpt is sent
        let hits = idx
            .search("world".into(), vec![], 0, 10, None, Some(vec!["key".into()]), Some(vec![snip("body", 0)]), None)
            .unwrap();
        assert_eq!(serde_json::from_str::<Json>(&hits[0].doc_json).unwrap(), json!({"key": "a"}));
        assert_eq!(marked(&hits[0].snippets[0]), ["world"]);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)] // one-token ranges, not Vec::from(range)
    fn fragment_is_located_where_it_was_taken() {
        // "b a c" occurs at 0 and 6: the matched token decides which one
        let text = "b a c b a c x";
        assert_eq!(fragment_start(text, "b a c", &[4..5], &[10..11]), 6);
        assert_eq!(fragment_start(text, "b a c", &[2..3], &[2..3]), 0);
        assert_eq!(fragment_start(text, "c x", &[2..3], &[12..13]), 10);
        assert_eq!(utf16_ranges("é👍x", &[0..2, 6..7]), [HighlightRange { start: 0, end: 1 }, HighlightRange { start: 3, end: 4 }]);
    }

    /// Latency/throughput baseline. Run with:
    /// `cargo test --release --manifest-path rust/Cargo.toml bench_index -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_index() {
        use std::time::{Duration, Instant};

        fn pct(mut v: Vec<Duration>) -> String {
            v.sort();
            let at = |p: f64| v[((v.len() - 1) as f64 * p) as usize].as_secs_f64() * 1e6;
            format!("p50 {:>8.1}µs  p95 {:>8.1}µs  p99 {:>8.1}µs", at(0.5), at(0.95), at(0.99))
        }
        fn timed(n: usize, mut f: impl FnMut(usize)) -> Vec<Duration> {
            (0..n).map(|i| { let t = Instant::now(); f(i); t.elapsed() }).collect()
        }

        const WORDS: [&str; 16] = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
            "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
        ];
        let schema = SchemaDef {
            id_field: "id".into(),
            fields: vec![
                f("id", FieldKind::Text, true, false, false),
                f("title", FieldKind::Text, true, true, false),
                FieldDef { stored: false, ..f("content", FieldKind::Text, true, true, false) },
                f("updated_at", FieldKind::I64, false, false, true),
            ],
        };
        let mk = |i: usize| {
            let w = |k: usize| WORDS[(i * 7 + k * 13) % WORDS.len()];
            json!({
                "id": format!("d{i}"),
                "title": format!("{} {} {}", w(0), w(1), w(2)),
                "content": (0..40).map(w).collect::<Vec<_>>().join(" "),
                "updated_at": i as i64,
            })
            .to_string()
        };

        let path = temp_dir("bench");
        let idx = TantivyIndex::open(path.clone(), schema.clone(), opts(true)).unwrap();

        let t = Instant::now();
        idx.upsert((0..10_000).map(mk).collect(), true).unwrap();
        println!("bulk 10k docs, 1 commit      : {:>8.1} ms", t.elapsed().as_secs_f64() * 1e3);

        let t = Instant::now();
        for i in 10_000..10_200 {
            idx.upsert(vec![mk(i)], true).unwrap();
        }
        println!("200 docs, 1 commit each      : {:>8.1} ms", t.elapsed().as_secs_f64() * 1e3);

        let q = |i: usize| WORDS[i % WORDS.len()].to_string();
        println!("search (limit 20)  x1000     : {}", pct(timed(1000, |i| { idx.search(q(i), vec![], 0, 20, None, None, None, None).unwrap(); })));
        let fz = || Some(FuzzyOptions::default());
        let sn = || Some(vec![SnippetField { field: "title".into(), max_bytes: 150 }]);
        let sel = || Some(vec!["id".to_string()]);
        println!("fuzzy search       x1000     : {}", pct(timed(1000, |i| { idx.search(q(i), vec![], 0, 20, fz(), sel(), None, None).unwrap(); })));
        println!("  + title snippets x1000     : {}", pct(timed(1000, |i| { idx.search(q(i), vec![], 0, 20, fz(), sel(), sn(), None).unwrap(); })));
        println!("get_by_id          x1000     : {}", pct(timed(1000, |i| { idx.get_by_id(format!("d{}", i * 7 % 10_000), None).unwrap(); })));
        println!("count              x1000     : {}", pct(timed(1000, |_| { idx.count().unwrap(); })));
        println!("list(limit 1000)   x50       : {}", pct(timed(50, |_| { idx.list(Some("updated_at".into()), true, 0, 1000, None).unwrap(); })));

        drop(idx);
        let _ = std::fs::remove_dir_all(&path);
    }
}
