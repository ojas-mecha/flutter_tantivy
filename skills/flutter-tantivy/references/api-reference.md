# `flutter_tantivy` Complete API Reference

Import the public entrypoint:
```dart
import 'package:flutter_tantivy/flutter_tantivy.dart';
```

## Lifecycle & Diagnostics

```dart
// Initialize FFI runtime once before calling any plugin functions
await RustLib.init();

// Initialize or open an index at dirPath
void initTantivy({required String dirPath, String? tokenizerType});

// Release index reader/writer locks and close Tantivy state
void closeTantivy();

// Total number of indexed documents
BigInt getNumDocs();

// Detailed storage space breakdown across segments
IndexSpaceUsage getIndexSpaceUsage();

// Candidate relative file paths for all active segments in IndexMeta
List<String> listIndexSegmentFiles();
```

## CRUD & Transaction Operations

```dart
// Single document operations (auto-commit)
Future<void> addDocument({required Document doc});
Future<void> updateDocument({required Document doc});
Future<void> deleteDocument({required String id});
Document? getDocumentById({required String id});

// Bulk operations (single commit)
Future<void> addDocumentsBatch({required List<Document> docs});
Future<void> deleteDocumentsBatch({required List<String> ids});
Future<void> deleteAllDocuments();

// Manual commit operations
Future<void> addDocumentNoCommit({required Document doc});
Future<void> deleteDocumentNoCommit({required String id});
void commit();
```

## Search & Autocomplete Operations

```dart
// 1. Standard Query Parser Search
Future<SearchResponse> searchDocuments({
  required String query,
  required BigInt topK,
  BigInt? offset,
  bool? enableSnippet,
});

// 2. Lenient Query Parser Search (safe for raw user input)
Future<LenientSearchResponse> searchDocumentsLenient({
  required String query,
  required BigInt topK,
  BigInt? offset,
  bool? enableSnippet,
  bool? conjunctionByDefault,
  double? titleBoost,
});

// 3. Typo-Tolerant Fuzzy Search (Levenshtein distance 0..=2)
Future<SearchResponse> searchDocumentsFuzzy({
  required String term,
  int? distance,
  bool? transpositionCostOne,
  bool? prefix,
  required BigInt topK,
  BigInt? offset,
  bool? enableSnippet,
});

// 4. Regex Search
Future<SearchResponse> searchDocumentsRegex({
  required String pattern,
  required BigInt topK,
  BigInt? offset,
  bool? enableSnippet,
});

// 5. Regex Phrase Search (ordered regex terms with proximity slop)
Future<SearchResponse> searchDocumentsRegexPhrase({
  required List<String> patterns,
  int? slop,
  int? maxExpansions,
  required BigInt topK,
  BigInt? offset,
  bool? enableSnippet,
});

// 6. More-Like-This Similar Document Search
Future<SearchResponse> searchSimilarDocuments({
  required String id,
  required BigInt topK,
  BigInt? minDocFrequency,
  BigInt? maxDocFrequency,
  BigInt? minTermFrequency,
  BigInt? minWordLength,
  BigInt? maxWordLength,
  double? boostFactor,
});

// 7. Field Existence Search ('id', 'title', or 'text')
Future<SearchResponse> searchDocumentsExists({
  required String fieldName,
  required BigInt topK,
  BigInt? offset,
});

// 8. Term Dictionary Prefix Autocomplete
Future<List<TermSuggestion>> suggestTerms({
  required String prefix,
  BigInt? limit,
  bool? includeTitle,
});
```

## Data Models

```dart
class Document {
  final String id;
  final String? title;
  final String text;
  const Document({required this.id, this.title, required this.text});
}

class TextRange {
  final BigInt start;
  final BigInt end;
  const TextRange({required this.start, required this.end});
}

class SearchResult {
  final double score;
  final Document doc;
  final String? snippet;
  final String? titleSnippet;
  final TextRange? fragmentRange;
  final List<TextRange>? highlightedRanges;
}

class SearchResponse {
  final BigInt totalHits;
  final List<SearchResult> results;
}

class LenientSearchResponse {
  final BigInt totalHits;
  final List<SearchResult> results;
  final List<String> errors;
}

class TermSuggestion {
  final String term;
  final int docFreq;
}

class IndexSpaceUsage {
  final BigInt totalBytes;
  final BigInt numDocs;
  final BigInt numSegments;
  final BigInt storeBytes;
  final BigInt postingsBytes;
  final BigInt positionsBytes;
  final BigInt fastFieldsBytes;
  final BigInt termdictBytes;
  final BigInt fieldnormsBytes;
  final BigInt deletesBytes;
}
```

## Custom Schema Index (`TantivyIndex`)

An independent index with a schema the app defines. Each index lives in its own folder; documents are JSON objects (Dart maps through the helpers below). The global functions above are unrelated to it.

### Schema & Options

```dart
enum FieldKind { text, i64, u64, f64, bool }

class FieldDef {
  final String name;
  final FieldKind kind;
  final bool stored;    // returned when documents are read back
  final bool indexed;   // searchable / filterable
  final bool tokenized; // text only: true = full-text, false = exact match (ids, tags)
  final bool fast;      // columnar; required to sort by this field
  const FieldDef({required this.name, required this.kind, required this.stored,
      required this.indexed, required this.tokenized, required this.fast});
}

class SchemaDef {
  final List<FieldDef> fields;
  final String idField; // Text field with indexed: true, tokenized: false
  const SchemaDef({required this.fields, required this.idField});
}

class IndexOptions {
  final bool resetOnSchemaChange; // default false; see "Schema Changes & Resets"
  final int writerMemoryMb;       // default 15 (total, 15–4000 per thread)
  final int writerThreads;        // default 1 (1–8)
  const IndexOptions({this.resetOnSchemaChange = false, this.writerMemoryMb = 15, this.writerThreads = 1});
}

class FuzzyOptions {
  final int distance;               // default 1; max edits per word (0–2), lowered by
                                    // word length: 1–2 letters 0, 3–5 letters ≤ 1
  final bool prefix;                // default true: `meet` matches "meeting"
  final bool transpositionCostOne;  // default true: `fultter` matches "flutter"
  const FuzzyOptions({this.distance = 1, this.prefix = true, this.transpositionCostOne = true});
}

enum QuerySyntax {
  plain,   // default: every character literal; any search-box text works
  lenient, // field:word, "phrase", -word, AND/OR, (...); broken parts dropped, never an error
  strict,  // same syntax; syntax errors and unknown fields are returned as errors
}

class SnippetField {
  final String field;  // stored, indexed, tokenized Text field
  final int maxBytes;  // default 150 (UTF-8 bytes); 0 = whole value
  const SnippetField({required this.field, this.maxBytes = 150});
}
```

Tokenized text fields use Tantivy's `default` tokenizer: emoji are not indexed, Hindi words containing a virama (्) are split, CJK runs stay whole, words over 40 bytes are dropped.

### Lifecycle

```dart
static Future<TantivyIndex> open({required String dirPath, required SchemaDef schema, required IndexOptions options});
bool wasReset();        // open deleted and recreated the index
String? resetReason();  // why (≤ 500 chars), for logs; null when not reset
BigInt count();         // committed documents (sync)
Future<void> commit();
Future<void> clear();   // delete every document and commit
Future<void> close();   // release the writer lock
```

Opening a folder already open in this process returns the same index (safe across hot restart).

### Map Helpers (`TantivyIndexMaps` extension — prefer these)

```dart
Future<void> upsertMaps(List<Map<String, dynamic>> docs, {bool commit = true});
Future<void> batch(void Function(IndexBatch b) build, {bool commit = true}); // b.upsert(map), b.delete(id)
Future<Map<String, dynamic>?> getMap(String id, {List<String>? select});
Future<List<Map<String, dynamic>>> listMaps({String? orderBy, bool descending = true,
    int offset = 0, int limit = 50, List<String>? select});
Future<List<(double, Map<String, dynamic>)>> searchMaps(String query, {List<String> fields = const [],
    int offset = 0, int limit = 20, FuzzyOptions? fuzzy, List<String>? select,
    QuerySyntax syntax = QuerySyntax.plain});
Future<List<SearchHit>> searchHits(String query, {List<String> fields = const [],
    int offset = 0, int limit = 20, FuzzyOptions? fuzzy, List<String>? select,
    List<SnippetField> snippets = const [], QuerySyntax syntax = QuerySyntax.plain});
```

- `syntax`: `plain` (default) for search-box text — `it's`, `10:30`, `"`, `(` are searched as text and never throw. Use `lenient` for `field:word` / `"phrase"` / `-word`, `strict` only for queries the app builds.
- `fields`: fields searched by words without a `field:` prefix; empty = all full-text (`tokenized: true`) fields. Exact-match fields (ids, tags) are reached with `field:value` (`lenient` / `strict` syntax) and always match exactly, even with `fuzzy`.
- `fuzzy`: typos allowed per word depend on its length (1–2 letters: prefix only), so a first keystroke does not match everything.
- `offset + limit` must be ≤ 100,000 for `search`, `searchMaps`, `searchHits`, `list` and `listMaps` (larger values throw instead of exhausting memory).
- `select`: stored fields returned; null = all. **Never upsert a map read with `select`** — the omitted fields would be lost.
- Batch writes: pass all documents in one call; every commit creates a segment.
- Low-level equivalents on `TantivyIndex`: `upsert`, `delete`, `apply`, `getById`, `list`, `search` (JSON strings, `BigInt` offsets).

### Search Results & Snippets

```dart
class SearchHit {
  final double score;
  final Map<String, dynamic> doc;              // selected stored fields
  final Map<String, FieldSnippet> snippets;    // missing key = no match in that field
}

class FieldSnippet {
  final String field;
  final String text;                       // excerpt, or whole value when maxBytes = 0
  final List<HighlightRange> highlights;   // UTF-16 offsets into text, sorted
  final bool truncatedStart;               // show "…" before
  final bool truncatedEnd;                 // show "…" after
}

class HighlightRange { final int start; final int end; }

// extension FieldSnippetText on FieldSnippet
List<(String, bool)> get pieces;  // text split into (piece, isMatch)
TextSpan toTextSpan({TextStyle? style, TextStyle? highlightStyle, String ellipsis = '…'});
```

Snippets mark fuzzy and prefix matches, follow the query (phrases, `field:word`; `NOT` words never marked), and work for fields left out of `select`.

### Schema Changes & Resets

Tantivy cannot change an existing index's schema. Adding, removing or renaming a field, or changing any of its options, requires rebuilding the index from the app's data. Reordering `fields` is not a change.

| Situation | `resetOnSchemaChange: false` | `resetOnSchemaChange: true` |
| :--- | :--- | :--- |
| Same fields (any order) | opens | opens |
| Schema changed | error listing the changes | deletes and recreates (empty) |
| Corrupted / incompatible format | error | deletes and recreates (empty) |
| Permission denied, disk full, I/O error | error, nothing deleted | error, nothing deleted |
| Held by another process | error "is in use" | error "is in use" |

- Error example: `index was created with a different schema: added: tags; changed: is_pinned (Bool stored → Bool stored fast)`.
- A reset deletes only Tantivy's files in the folder.
- Enable `resetOnSchemaChange` **only if everything in the index can be rebuilt** from a source of truth. Then, after `open`: `if (index.wasReset()) { log(index.resetReason()); reindexEverything(); }`.
- If the index holds data stored nowhere else, keep it `false` and migrate: open the new schema in a new folder (`.../v2`), copy stored documents from the old one (`listMaps(limit: old.count().toInt())`), then delete the old folder.
