# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## [Unreleased]

### Added
- **Generic schema-driven index (`TantivyIndex`)**: Define custom schemas from Dart (`SchemaDef`, `FieldDef` with `Text`, `I64`, `U64`, `F64`, and `Bool` fields) and open independent indexes per folder using JSON documents and Dart map helpers (`upsertMaps`, `getMap`, `listMaps`, `searchMaps`).
- **Atomic batch writes (`apply` / `batch`)**: Run deletes and upserts in one FFI call with a single commit (rolls back/writes nothing on invalid input).
- **Index configuration (`IndexOptions`)**: Configure `resetOnSchemaChange`, `writerMemoryMb`, and `writerThreads` at `open()`.
- **Fuzzy & prefix search (`FuzzyOptions`)**: Optional typo-tolerant and search-as-you-type matching on `search` and `searchMaps`.
- **Field selection (`select`)**: `getById`, `list`, `search`, `getMap`, `listMaps` and `searchMaps` can return only the named fields, so large stored text is not sent to Dart when it is not needed.
- **Search snippets (`snippets`, `searchHits`)**: `search` can return a highlighted excerpt of chosen text fields (`SnippetField`, default 150 bytes, `maxBytes: 0` for the whole value). Fuzzy and prefix matches are highlighted too (`meet` marks "meeting"). Each `FieldSnippet` gives the text, UTF-16 highlight ranges ready for Dart strings, and whether text was cut before or after. `searchHits` returns hits with snippets by field name, and `FieldSnippet.toTextSpan()` / `pieces` render them. A long field can be left out of `select` and only its excerpt sent to Dart.
- **Query syntax modes (`QuerySyntax`)**: `search`, `searchMaps` and `searchHits` take `syntax`: `plain` (default; every character is literal, so search-box text never fails), `lenient` (query syntax, never an error) or `strict` (syntax errors are returned).
- **Reset reporting (`wasReset`, `resetReason`)**: After `open`, tell whether the index was deleted and recreated (`resetOnSchemaChange`) and why, so the app can rebuild it from its own data.

### Changed
- **Search text is plain by default**: `search` no longer reads its query as query syntax unless `syntax` says so. Before, typing `it's`, `10:30`, an unclosed `"` or `(`, `meeting:` or `a AND` made `search` throw. Pass `syntax: QuerySyntax.lenient` to keep `field:word`, phrases and `-word`.
- **Typo tolerance follows word length**: with `fuzzy`, words of 1–2 characters allow no typos (prefix only), 3–5 characters at most 1, longer words up to `distance`. Before, a one-letter query such as `x` matched every document. Snippets highlight the same words.
- **Schema comparison ignores field order**: Reordering `SchemaDef.fields` no longer counts as a different schema, so it no longer resets or refuses to open the index. Adding, removing or renaming a field, or changing any of its options, still does: tantivy cannot change an existing index's schema, so the index must be rebuilt.
- **Schema mismatch errors list the changes**: e.g. `index was created with a different schema: added: tags; changed: is_pinned (Bool stored → Bool stored fast)`, in the error and in `resetReason`.

### Fixed
- **`resetOnSchemaChange` no longer deletes the index on temporary errors**: Only a different schema, a damaged index (corrupted, missing or cut-short files, e.g. after a power cut) or an incompatible index format trigger a reset. Permission denied, disk full, other I/O failures and running out of memory are returned as errors and nothing is deleted.
- **A reset deletes only tantivy's files**: Other files and folders in the index directory are kept. A reset is refused, and nothing is deleted, while another process holds the index's writer lock.
- **Fuzzy search no longer matches ids and tags**: With `fields` empty, `search` now uses only full-text (`tokenized: true`) fields, and fuzzy/prefix matching never applies to exact-match fields. Before, a query like `n5` or `🎉` matched every document through the id field, and `id:n1` also returned `n2`. Exact-match fields are still searchable with `field:value`, exactly. If a schema has no full-text field, its text fields are searched exactly.
- **Huge `limit` / `offset` no longer crash the app**: `offset + limit` above 100,000 is now an error. tantivy reserves memory for the whole window before searching, and a failed allocation aborted the process.
- **A panic while writing no longer breaks the index until restart**: the writer's lock recovers from poisoning, and the half-written batch is rolled back so it can never be committed.
- **"In use" errors**: Only a lock held by another writer is reported as "is in use"; a lock file that cannot be opened (e.g. permission denied) is reported as a normal open error.

### Documentation
- **`TantivyIndex` guide**: README section, skill workflow (SKILL.md section 5) and API reference for custom schemas, including what a schema change means, when to enable `resetOnSchemaChange`, handling `wasReset`, and migrating to a new folder when the index cannot be rebuilt.

## [2026.10.17] - 2026-10-17

### Added
- **Fuzzy Search (`searchDocumentsFuzzy`)**: Added typo-tolerant search powered by Tantivy's `FuzzyTermQuery` and Levenshtein automaton (`#3136`), supporting configurable edit distance (`0..=2`), transposition cost, and prefix mode across `title` and `text` fields.
- **Regex Phrase Search (`searchDocumentsRegexPhrase`)**: Ported Tantivy's `RegexPhraseQuery` enhancements (`#3135`, `#3137`, `#3138`) to search sequences of regex patterns in order with configurable proximity `slop` and `maxExpansions`.
- **More-Like-This Similar Document Search (`searchSimilarDocuments`)**: Added `MoreLikeThisQuery` support to find documents similar to a reference document ID with customizable document frequency, term frequency, word length bounds, and boost factor.
- **Exists Query & `field:*` Syntax (`searchDocumentsExists`)**: Ported Tantivy's `ExistsQuery` and query parser `field:*` syntax (`#2974`, `#3068`) with fast-field columnar storage enabled by default on `id`, `title`, and `text`.
- **Lenient Query Parsing (`searchDocumentsLenient`)**: Added `QueryParser::parse_query_lenient` support (`#2905`, `#2960`, `#3100`) returning both matching results and non-fatal syntax warnings (`LenientSearchResponse`), with optional `conjunctionByDefault` (AND mode) and `titleBoost`.
- **Term Dictionary Prefix Suggestions (`suggestTerms`)**: Ported FST/SSTable term dictionary range streaming (`#3155`) to provide prefix autocomplete suggestions and document frequency counts (`TermSuggestion`).
- **Snippet Fragment Byte Range & Highlight Ranges (`fragmentRange`, `highlightedRanges`, `titleSnippet`)**: Ported Tantivy `#3134` (`Snippet::fragment_range`) and `Snippet::highlighted` to `SearchResult`, plus optional highlighted `titleSnippet`.
- **Index Space Usage & Segment File Listing (`getIndexSpaceUsage`, `listIndexSegmentFiles`)**: Ported `Searcher::space_usage()` (`IndexSpaceUsage`) and `IndexMeta::list_segment_files()` (`#3080`) for inspecting storage breakdown and active segment files.
- **Multi-Language Stemmer & Extended Tokenizers**: Added support for `"whitespace"`, `"raw"`, and 18-language stemming (`"en_stem"` / `"stemmer"` / `"stem:<language>"` for English, French, German, Spanish, Italian, Portuguese, Russian, Arabic, Danish, Dutch, Finnish, Greek, Hungarian, Norwegian, Romanian, Swedish, Tamil, Turkish) alongside `"default"` and `"cjk"` / `"ngram"`.
- **AI Agent Skills (`skills/flutter-tantivy`)**: Added AI agent skill definitions (`SKILL.md`, `references/api-reference.md`, `examples/search_repository.dart`), auto-discovery links for **Claude Code** (`.claude/skills/flutter-tantivy`, `CLAUDE.md`), **OpenAI Codex** (`.agents/skills/flutter-tantivy`, `.codex/skills/flutter-tantivy`, `AGENTS.md`), and **Gemini CLI / Google Antigravity** (`.agents/skills/flutter-tantivy`, `GEMINI.md`), plus a usage guide in `README.md`.

### Changed
- **Tantivy Upgrade**: Upgraded Tantivy engine from `0.26.1` to **`0.26.2`** (includes aggregation count overflow fixes, nested aggregation buffer flush fixes `#2992`, and buffered union `seek_danger` safety fixes `#3086`).
- **Flutter SDK & Package Dependencies Upgrade**: Upgraded minimum SDK constraints (`sdk: ^3.13.5`, `flutter: '>=3.47.0'`), `flutter_rust_bridge` to **`2.13.0`**, `ffi` to `^2.2.0`, `ffigen` to `^23.0.0`, `cupertino_icons` to `^2.0.0`, and `path_provider` to `^2.1.6`.
- **Tokenizer Registration & Re-initialization**: Automatically registers all built-in and custom tokenizers when opening existing indexes and supports re-initializing `initTantivy` when `dirPath` or `tokenizerType` changes.

---

## [2026.7.26] - 2026-07-26

### Added
- **Regex Search Support (`searchDocumentsRegex`)**: Added support for searching documents using regular expression patterns (`RegexQuery`). (Addresses Issue #1)
- **CJK / Multi-language Tokenizer (`tokenizerType: 'cjk'`)**: Added N-gram tokenizer option during `initTantivy` for Chinese, Japanese, and Korean (CJK) text tokenization and substring search. (Addresses Issues #2, #3, #4)
- **Search Snippets & Highlighting (`snippet`)**: Added search term highlighting using Tantivy's `SnippetGenerator`. Returns HTML-formatted snippets (e.g. `<b>Flutter</b> is a UI...`).
- **Pagination Support (`offset`)**: Added `offset` parameter to `searchDocuments` for paginated search results.
- **Total Hits Count (`totalHits`)**: `searchDocuments` now returns a `SearchResponse` containing total matching documents count (`totalHits`) and page results.
- **Document Title Support (`title`)**: Added optional `title` field to `Document`. Searching matches across both `title` and `text` fields.
- **Get Total Document Count (`getNumDocs()`)**: Added synchronous function to retrieve total number of indexed documents.
- **Delete All Documents (`deleteAllDocuments()`)**: Added function to clear all documents from the search index.
- **Close Tantivy (`closeTantivy()`)**: Added function to safely close and reset Tantivy resources.

### Changed
- **Date-Based Versioning (CalVer)**: Switched package versioning strategy to date-based versioning (`2026.7.26`).
- **Tantivy Upgrade**: Upgraded Tantivy engine from `0.25.0` to **`0.26.1`**.
- **flutter_rust_bridge Upgrade**: Upgraded `flutter_rust_bridge` from `2.11.1` to **`2.12.0`**.

---

## [0.1.0] - 2025-11-03

### Added
- Initial release of flutter_tantivy plugin
- Full-text search powered by Tantivy search engine
- Complete CRUD operations for document management
  - `addDocument()` - Add single document with auto-commit
  - `getDocumentById()` - Retrieve document by ID (synchronous)
  - `updateDocument()` - Update existing document
  - `deleteDocument()` - Delete document by ID
- Batch operations for improved performance
  - `addDocumentsBatch()` - Add multiple documents efficiently
  - `deleteDocumentsBatch()` - Delete multiple documents efficiently
- Advanced transaction control
  - `addDocumentNoCommit()` - Add document without committing
  - `deleteDocumentNoCommit()` - Delete document without committing
  - `commit()` - Manually commit pending changes
- Search functionality with relevance scoring
  - `searchDocuments()` - Full-text search with query parsing
  - Support for boolean operators (AND, OR, NOT)
  - Phrase search and wildcard support
- Index management
  - `initTantivy()` - Initialize or open persistent search index
  - Automatic index reload on commits
  - Thread-safe concurrent access
- Cross-platform support
  - Android (API 21+)
  - iOS (11.0+)
  - macOS (10.11+)
  - Linux
  - Windows
