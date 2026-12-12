import 'package:flutter/services.dart';
import 'package:flutter_hbb/desktop/pages/remote_page.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('maps reserved standard cursor IDs to native SystemMouseCursors', () {
    expect(standardSystemCursorForId('9007199254740737'),
        SystemMouseCursors.basic);
    expect(standardSystemCursorForId('9007199254740738'),
        SystemMouseCursors.text);
    expect(standardSystemCursorForId('9007199254740739'),
        SystemMouseCursors.click);
    expect(standardSystemCursorForId('9007199254740756'),
        SystemMouseCursors.resizeDown);
    expect(standardSystemCursorForId('9007199254740736'), isNull);
    expect(standardSystemCursorForId('123456'), isNull);
    expect(standardSystemCursorForId(''), isNull);
  });
}
