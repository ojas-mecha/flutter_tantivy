import 'dart:convert';

import 'package:flutter/painting.dart' show TextSpan, TextStyle;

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

  /// The document with this id, if any. [select] limits which fields are
  /// returned; null returns all of them.
  ///
  /// Do not pass a map read with [select] to [upsertMaps]: an upsert replaces
  /// the whole document, so the fields left out would be lost.
  Future<Map<String, dynamic>?> getMap(String id, {List<String>? select}) async {
    final json = await getById(id: id, select: select);
    return json == null ? null : jsonDecode(json) as Map<String, dynamic>;
  }

  /// Lists documents, ordered by the fast field [orderBy] when given.
  /// `offset + limit` must be at most 100,000.
  ///
  /// [select] limits which fields are returned, as in [getMap]. Leave large
  /// fields out when showing a list: their text is then never sent to Dart.
  Future<List<Map<String, dynamic>>> listMaps({
    String? orderBy,
    bool descending = true,
    int offset = 0,
    int limit = 50,
    List<String>? select,
  }) async {
    final docs = await list(
      orderBy: orderBy,
      descending: descending,
      offset: BigInt.from(offset),
      limit: BigInt.from(limit),
      select: select,
    );
    return docs.map((j) => jsonDecode(j) as Map<String, dynamic>).toList();
  }

  /// Full-text search, best match first.
  ///
  /// [query] is plain text by default, so any search-box input works,
  /// including `it's`, `10:30` or an unclosed `"`. Pass
  /// `syntax: QuerySyntax.lenient` to allow `field:word`, `"phrases"`,
  /// `-word` and `AND` / `OR` (never an error), or `QuerySyntax.strict` to
  /// get syntax errors back.
  ///
  /// Pass `fuzzy: const FuzzyOptions()` for search-as-you-type input: words
  /// then also match word beginnings (`meet` → "meeting") and typos
  /// (`meating` → "meeting"). Words of 1–2 letters match beginnings only.
  ///
  /// `offset + limit` must be at most 100,000.
  ///
  /// [fields] are the fields searched; empty searches every full-text field
  /// (`tokenized: true`). Exact-match fields such as ids and tags always match
  /// exactly, even with [fuzzy]: search them with `id:n1` or `tag:work` and
  /// `syntax: QuerySyntax.lenient`.
  ///
  /// [select] limits which fields each hit returns, as in [getMap] (null
  /// returns all of them). Leave large fields out of result lists: their text
  /// is then never sent to Dart.
  Future<List<(double, Map<String, dynamic>)>> searchMaps(
    String query, {
    List<String> fields = const [],
    int offset = 0,
    int limit = 20,
    FuzzyOptions? fuzzy,
    List<String>? select,
    QuerySyntax syntax = QuerySyntax.plain,
  }) async {
    final hits = await search(
      query: query,
      fields: fields,
      offset: BigInt.from(offset),
      limit: BigInt.from(limit),
      fuzzy: fuzzy,
      select: select,
      syntax: syntax,
    );
    return hits
        .map((h) => (h.score, jsonDecode(h.docJson) as Map<String, dynamic>))
        .toList();
  }

  /// Like [searchMaps] (same [query] syntax, [fuzzy] and [select]), and also
  /// returns highlighted excerpts of the
  /// [snippets] fields, keyed by field name in [SearchHit.snippets].
  ///
  /// Matched words are marked, including fuzzy and prefix matches, so with
  /// `fuzzy` the word `meet` marks "meeting". A snippet field does not have
  /// to be in [select]: leave a long field out of [select] and ask for its
  /// snippet, and only the excerpt is sent to Dart.
  ///
  /// ```dart
  /// final hits = await index.searchHits(
  ///   input,
  ///   fuzzy: const FuzzyOptions(),
  ///   select: ['id', 'title'],
  ///   snippets: [const SnippetField(field: 'content')],
  /// );
  /// for (final hit in hits) {
  ///   final excerpt = hit.snippets['content'];
  ///   // Text.rich(excerpt?.toTextSpan(highlightStyle: bold) ?? ...)
  /// }
  /// ```
  Future<List<SearchHit>> searchHits(
    String query, {
    List<String> fields = const [],
    int offset = 0,
    int limit = 20,
    FuzzyOptions? fuzzy,
    List<String>? select,
    List<SnippetField> snippets = const [],
    QuerySyntax syntax = QuerySyntax.plain,
  }) async {
    final hits = await search(
      query: query,
      fields: fields,
      offset: BigInt.from(offset),
      limit: BigInt.from(limit),
      fuzzy: fuzzy,
      select: select,
      snippets: snippets,
      syntax: syntax,
    );
    return hits
        .map((h) => SearchHit(
              score: h.score,
              doc: jsonDecode(h.docJson) as Map<String, dynamic>,
              snippets: {for (final s in h.snippets) s.field: s},
            ))
        .toList();
  }
}

/// A search hit from [TantivyIndexMaps.searchHits].
class SearchHit {
  final double score;

  /// The stored fields (only the selected ones when `select` was given).
  final Map<String, dynamic> doc;

  /// Excerpts by field name. A requested field is missing when the hit has
  /// no matched word in it.
  final Map<String, FieldSnippet> snippets;

  const SearchHit({required this.score, required this.doc, required this.snippets});
}

/// Rendering helpers for [FieldSnippet].
extension FieldSnippetText on FieldSnippet {
  /// [text] split into pieces, in order, each flagged when it is a match.
  /// Joined, the pieces give [text] back.
  List<(String, bool)> get pieces {
    final out = <(String, bool)>[];
    var at = 0;
    for (final h in highlights) {
      if (h.start > at) out.add((text.substring(at, h.start), false));
      out.add((text.substring(h.start, h.end), true));
      at = h.end;
    }
    if (at < text.length) out.add((text.substring(at), false));
    return out;
  }

  /// A [TextSpan] for `Text.rich`, with matches in [highlightStyle] and
  /// [ellipsis] where the excerpt cuts the value short.
  TextSpan toTextSpan({
    TextStyle? style,
    TextStyle? highlightStyle,
    String ellipsis = '…',
  }) =>
      TextSpan(style: style, children: [
        if (truncatedStart) TextSpan(text: ellipsis),
        for (final (piece, matched) in pieces)
          TextSpan(text: piece, style: matched ? highlightStyle : null),
        if (truncatedEnd) TextSpan(text: ellipsis),
      ]);
}
