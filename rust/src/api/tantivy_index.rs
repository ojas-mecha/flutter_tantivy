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
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use tantivy::collector::TopDocs;
use tantivy::query::{AllQuery, QueryParser, TermQuery};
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
    /// What to do when the index on disk has a different schema or cannot be
    /// read (corrupted):
    /// - `true` deletes it and creates a fresh, empty one. Use only when the
    ///   index can be rebuilt from a source of truth.
    /// - `false` (default) returns an error and leaves the files untouched.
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

/// A search hit. `doc_json` is the stored fields as a JSON object.
#[derive(Debug, Clone)]
pub struct IndexHit {
    pub score: f32,
    pub doc_json: String,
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
}

/// Indexes open in this process, by canonical directory.
///
/// tantivy allows one writer per directory, so a second `open` of the same
/// directory must reuse the first one. This matters on Flutter hot restart:
/// the Dart side forgets its handles but the Rust objects (and their locks)
/// stay alive, so a plain re-open would fail with `LockBusy`.
static OPEN: Lazy<Mutex<HashMap<PathBuf, Weak<Inner>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Opens or creates the index on disk. Errors are returned as-is so the
/// caller can decide whether a reset is appropriate.
fn open_on_disk(
    dir: &Path,
    wanted: &Schema,
    id_field: &str,
    options: &IndexOptions,
) -> Result<Inner> {
    let index = if Index::exists(&tantivy::directory::MmapDirectory::open(dir)?)? {
        let existing = Index::open_in_dir(dir)?;
        if existing.schema() != *wanted {
            bail!(SchemaMismatch);
        }
        existing
    } else {
        Index::create_in_dir(dir, wanted.clone())?
    };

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

    Ok(Inner {
        id_field: wanted.get_field(id_field)?,
        schema: wanted.clone(),
        index,
        writer: Mutex::new(Some(writer)),
        reader,
    })
}

#[derive(Debug)]
struct SchemaMismatch;
impl std::fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "index was created with a different schema")
    }
}
impl std::error::Error for SchemaMismatch {}

/// True when the directory is in use by another writer. Never reset in that
/// case: the index is fine, it just belongs to someone else.
fn is_lock_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<TantivyError>(),
        Some(TantivyError::LockFailure(..))
    )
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
    /// index on disk has a different schema or cannot be read.
    pub fn open(dir_path: String, schema: SchemaDef, options: IndexOptions) -> Result<Self> {
        options.validate()?;
        let reset_on_schema_change = options.reset_on_schema_change;
        let wanted = build_schema(&schema)?;
        std::fs::create_dir_all(&dir_path)?;
        let dir = std::fs::canonicalize(&dir_path)?;

        let mut open = OPEN.lock().unwrap();
        open.retain(|_, weak| weak.strong_count() > 0);

        if let Some(inner) = open.get(&dir).and_then(Weak::upgrade) {
            let usable = inner.writer.lock().unwrap().is_some();
            if usable && inner.schema == wanted {
                return Ok(Self { inner });
            }
            if usable && !reset_on_schema_change {
                bail!("index at '{dir_path}' is open with a different schema");
            }
            // Release the old writer's lock so the directory can be reset.
            // Handles still pointing at it will report "closed".
            inner.writer.lock().unwrap().take();
            open.remove(&dir);
        }

        let inner = match open_on_disk(&dir, &wanted, &schema.id_field, &options) {
            Ok(inner) => inner,
            Err(e) if is_lock_error(&e) => {
                return Err(e.context(format!("index at '{dir_path}' is in use")))
            }
            Err(e) if reset_on_schema_change => {
                eprintln!("flutter_tantivy: resetting index at '{dir_path}': {e}");
                std::fs::remove_dir_all(&dir)?;
                std::fs::create_dir_all(&dir)?;
                open_on_disk(&dir, &wanted, &schema.id_field, &options)?
            }
            Err(e) => return Err(e.context(format!("cannot open index at '{dir_path}'"))),
        };

        let inner = Arc::new(inner);
        open.insert(dir, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    /// Releases the writer and the directory lock. Later writes on any handle
    /// to this index fail; the next `open` of the directory starts fresh.
    ///
    /// Async because dropping the writer waits for its indexing threads.
    pub fn close(&self) {
        self.inner.writer.lock().unwrap().take();
    }

    fn with_writer<T>(&self, f: impl FnOnce(&mut IndexWriter) -> Result<T>) -> Result<T> {
        let mut guard = self.inner.writer.lock().unwrap();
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

    fn load(&self, searcher: &Searcher, addr: DocAddress) -> Result<String> {
        doc_to_json(&searcher.doc::<TantivyDocument>(addr)?, &self.inner.schema)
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

    /// Returns the document with this id as JSON, if any.
    pub fn get_by_id(&self, id: String) -> Result<Option<String>> {
        let searcher = self.searcher();
        let query = TermQuery::new(self.id_term(&id), IndexRecordOption::Basic);
        let hits = searcher.search(&query, &TopDocs::with_limit(1).order_by_score())?;
        hits.first()
            .map(|(_, addr)| self.load(&searcher, *addr))
            .transpose()
    }

    /// Number of committed documents. Reads in-memory segment metadata only,
    /// so it stays sync.
    #[frb(sync)]
    pub fn count(&self) -> Result<usize> {
        Ok(self.searcher().num_docs() as usize)
    }

    /// Full-text search, best match first. `fields` are the default fields for
    /// terms without a `field:` prefix; empty = all indexed text fields.
    ///
    /// With `fuzzy`, words searched in those default fields also match typos
    /// and (with `prefix`) word beginnings. Words with an explicit `field:`
    /// prefix for a field outside the default fields stay exact. `limit = 0`
    /// returns no hits.
    pub fn search(
        &self,
        query: String,
        fields: Vec<String>,
        offset: usize,
        limit: usize,
        fuzzy: Option<FuzzyOptions>,
    ) -> Result<Vec<IndexHit>> {
        if let Some(fz) = &fuzzy {
            if fz.distance > MAX_FUZZY_DISTANCE {
                bail!(
                    "fuzzy distance must be between 0 and {MAX_FUZZY_DISTANCE}, got {}",
                    fz.distance
                );
            }
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.searcher();
        let default_fields = if fields.is_empty() {
            self.inner.schema
                .fields()
                .filter(|(_, e)| matches!(e.field_type(), FieldType::Str(_)) && e.is_indexed())
                .map(|(f, _)| f)
                .collect()
        } else {
            fields
                .iter()
                .map(|n| self.field(n))
                .collect::<Result<Vec<_>>>()?
        };
        let mut parser = QueryParser::for_index(&self.inner.index, default_fields.clone());
        if let Some(fz) = &fuzzy {
            for field in default_fields {
                parser.set_field_fuzzy(field, fz.prefix, fz.distance, fz.transposition_cost_one);
            }
        }
        let parsed = parser.parse_query(&query)?;
        let collector = TopDocs::with_limit(limit).and_offset(offset).order_by_score();
        searcher
            .search(&parsed, &collector)?
            .into_iter()
            .map(|(score, addr)| {
                Ok(IndexHit {
                    score,
                    doc_json: self.load(&searcher, addr)?,
                })
            })
            .collect()
    }

    /// Lists all documents ordered by a fast field (or index order when
    /// `order_by` is None). `limit = 0` returns no documents.
    pub fn list(
        &self,
        order_by: Option<String>,
        descending: bool,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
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
            .map(|addr| self.load(&searcher, addr))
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
        assert_eq!(b.search("shared".into(), vec![], 0, 10, None).unwrap().len(), 1);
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
        let a: Json = serde_json::from_str(&idx.get_by_id("a".into()).unwrap().unwrap()).unwrap();
        assert_eq!(a, serde_json::from_str::<Json>(&doc("a", "hello again", 2)).unwrap());
        assert!(idx.get_by_id("missing".into()).unwrap().is_none());

        // sorting works on every fast field kind
        for field in ["rank", "size", "weight", "label"] {
            assert_eq!(keys(&idx.list(Some(field.into()), true, 0, 10).unwrap()), ["c", "b", "a"], "{field}");
            assert_eq!(keys(&idx.list(Some(field.into()), false, 0, 10).unwrap()), ["a", "b", "c"], "{field}");
        }
        assert_eq!(keys(&idx.list(Some("rank".into()), true, 1, 1).unwrap()), ["b"]);
        assert!(idx.list(Some("body".into()), true, 0, 10).is_err()); // not fast

        assert_eq!(idx.search("hello".into(), vec![], 0, 10, None).unwrap().len(), 2);
        assert_eq!(idx.search("hello".into(), vec!["body".into()], 0, 10, None).unwrap().len(), 2);
        assert!(idx.search("hello".into(), vec!["nope".into()], 0, 10, None).is_err());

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
        assert!(idx.get_by_id("a".into()).unwrap().is_some());
        assert_eq!(idx.search("hello".into(), vec![], 0, 10, None).unwrap().len(), 1);

        idx.delete(vec!["a".into()], true).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.get_by_id("a".into()).unwrap().is_none());

        idx.upsert(vec![doc("b", "x", 1), doc("c", "y", 2)], true).unwrap();
        idx.clear().unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.list(None, true, 0, 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn uncommitted_write_is_invisible_until_commit() {
        let path = temp_dir("uncommitted");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello", 1)], false).unwrap();
        assert_eq!(idx.count().unwrap(), 0);
        assert!(idx.get_by_id("a".into()).unwrap().is_none());
        assert!(idx.search("hello".into(), vec![], 0, 10, None).unwrap().is_empty());

        idx.commit().unwrap();
        assert_eq!(idx.count().unwrap(), 1);
        assert!(idx.get_by_id("a".into()).unwrap().is_some());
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
        assert!(idx.get_by_id("k0".into()).unwrap().is_none());
        let body = |id: &str| -> Json {
            serde_json::from_str::<Json>(&idx.get_by_id(id.into()).unwrap().unwrap()).unwrap()["body"].clone()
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
        assert!(idx.get_by_id("a".into()).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn fuzzy_and_prefix_search() {
        let path = temp_dir("fuzzy");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "Meeting about the flutter release", 1), doc("b", "grocery list", 2)], true)
            .unwrap();
        let hits = |q: &str, fz: Option<FuzzyOptions>| -> Vec<String> {
            let hits = idx.search(q.into(), vec![], 0, 10, fz).unwrap();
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
            assert!(idx.search("meet".into(), vec![], 0, limit, bad).is_err());
        }
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn zero_limit_returns_empty() {
        let path = temp_dir("zero_limit");
        let idx = TantivyIndex::open(path.clone(), sample_schema(), opts(true)).unwrap();
        idx.upsert(vec![doc("a", "hello", 1)], true).unwrap();
        assert!(idx.search("hello".into(), vec![], 0, 0, None).unwrap().is_empty());
        assert!(idx.search("hello".into(), vec![], 0, 0, Some(FuzzyOptions::default())).unwrap().is_empty());
        assert!(idx.list(None, true, 0, 0).unwrap().is_empty());
        assert!(idx.list(Some("rank".into()), true, 0, 0).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&path);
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
        println!("search (limit 20)  x1000     : {}", pct(timed(1000, |i| { idx.search(q(i), vec![], 0, 20, None).unwrap(); })));
        println!("get_by_id          x1000     : {}", pct(timed(1000, |i| { idx.get_by_id(format!("d{}", i * 7 % 10_000)).unwrap(); })));
        println!("count              x1000     : {}", pct(timed(1000, |_| { idx.count().unwrap(); })));
        println!("list(limit 1000)   x50       : {}", pct(timed(50, |_| { idx.list(Some("updated_at".into()), true, 0, 1000).unwrap(); })));

        drop(idx);
        let _ = std::fs::remove_dir_all(&path);
    }
}
