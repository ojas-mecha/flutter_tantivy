import 'dart:convert';

import 'rust/api/tantivy_index.dart';

/// Collects upserts and deletes for [TantivyIndexMaps.batch].
///
/// Kept in this file because the extension reads its private lists.
class IndexBatch {
  final List<String> _upserts = [];
  final List<String> _deletes = [];

  /// Inserts or replaces (by id field) [doc].
  void upsert(Map<String, dynamic> doc) => _upserts.add(jsonEncode(doc));

  /// Deletes the document with this id.
  void delete(String id) => _deletes.add(id);

  bool get isEmpty => _upserts.isEmpty && _deletes.isEmpty;
}

/// Map-based helpers over [TantivyIndex], which exchanges documents as JSON.
extension TantivyIndexMaps on TantivyIndex {
  /// Inserts or replaces (by id field) the given documents in one call.
  ///
  /// For many documents, pass them all here (or use [batch]) instead of
  /// calling this in a loop: each commit writes to disk and creates a new
  /// segment, so one call per document is 10–100× slower.
  Future<void> upsertMaps(List<Map<String, dynamic>> docs, {bool commit = true}) =>
      upsert(docsJson: docs.map(jsonEncode).toList(), commit: commit);

  /// Applies every upsert and delete added in [build] in one call, with one
  /// commit. Deletes run before upserts, and if any document is invalid
  /// nothing is written.
  ///
  /// ```dart
  /// await index.batch((b) {
  ///   for (final note in changed) b.upsert(note.toMap());
  ///   for (final id in removed) b.delete(id);
  /// });
  /// ```
  Future<void> batch(void Function(IndexBatch b) build, {bool commit = true}) async {
    final b = IndexBatch();
    build(b);
    if (b.isEmpty && !commit) return;
    await apply(upserts: b._upserts, deletes: b._deletes, commit: commit);
  }

  Future<Map<String, dynamic>?> getMap(String id) async {
    final json = await getById(id: id);
    return json == null ? null : jsonDecode(json) as Map<String, dynamic>;
  }

  Future<List<Map<String, dynamic>>> listMaps({
    String? orderBy,
    bool descending = true,
    int offset = 0,
    int limit = 50,
  }) async {
    final docs = await list(
      orderBy: orderBy,
      descending: descending,
      offset: BigInt.from(offset),
      limit: BigInt.from(limit),
    );
    return docs.map((j) => jsonDecode(j) as Map<String, dynamic>).toList();
  }

  /// Full-text search, best match first.
  ///
  /// Pass `fuzzy: const FuzzyOptions()` for search-as-you-type input: words
  /// then also match word beginnings (`meet` → "meeting") and one typo
  /// (`meating` → "meeting").
  Future<List<(double, Map<String, dynamic>)>> searchMaps(
    String query, {
    List<String> fields = const [],
    int offset = 0,
    int limit = 20,
    FuzzyOptions? fuzzy,
  }) async {
    final hits = await search(
      query: query,
      fields: fields,
      offset: BigInt.from(offset),
      limit: BigInt.from(limit),
      fuzzy: fuzzy,
    );
    return hits
        .map((h) => (h.score, jsonDecode(h.docJson) as Map<String, dynamic>))
        .toList();
  }
}
