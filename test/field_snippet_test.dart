import 'package:flutter/painting.dart';
import 'package:flutter_tantivy/flutter_tantivy.dart';
import 'package:flutter_test/flutter_test.dart';

// Pure Dart: these helpers never call into Rust, so no native library is
// needed. Offsets are UTF-16, as `search` returns them.
void main() {
  FieldSnippet snippet(String text, List<(int, int)> ranges,
          {bool start = false, bool end = false}) =>
      FieldSnippet(
        field: 'body',
        text: text,
        highlights: [for (final (s, e) in ranges) HighlightRange(start: s, end: e)],
        truncatedStart: start,
        truncatedEnd: end,
      );

  test('pieces split the text at the highlights', () {
    final s = snippet('the meeting agenda', [(4, 11)]);
    expect(s.pieces, [('the ', false), ('meeting', true), (' agenda', false)]);
    expect(s.pieces.map((p) => p.$1).join(), s.text);
  });

  test('pieces handle matches at both ends and none', () {
    expect(snippet('meet up meet', [(0, 4), (8, 12)]).pieces,
        [('meet', true), (' up ', false), ('meet', true)]);
    expect(snippet('plain', []).pieces, [('plain', false)]);
  });

  test('UTF-16 offsets select whole characters past emoji', () {
    const text = '🎉 Café दुनिया';
    final s = snippet(text, [(3, 7), (8, 14)]);
    expect(s.pieces.where((p) => p.$2).map((p) => p.$1), ['Café', 'दुनिया']);
  });

  test('toTextSpan styles matches and marks truncation', () {
    const bold = TextStyle(fontWeight: FontWeight.bold);
    final span = snippet('a meeting', [(2, 9)], start: true, end: true)
        .toTextSpan(highlightStyle: bold);
    expect(span.toPlainText(), '…a meeting…');
    final styled = span.children!.cast<TextSpan>().where((c) => c.style == bold);
    expect(styled.map((c) => c.text), ['meeting']);
  });
}
