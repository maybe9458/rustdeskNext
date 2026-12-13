import 'package:flutter_hbb/desktop/widgets/screen_wall.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('parses, deduplicates, normalizes, and caps screen wall peers at 6', () {
    const raw =
        '[" 378 328 878 ", "378328878", "2", "3", "4", "5", "6", "7", ""]';
    expect(
      parseScreenWallPeerIds(raw),
      ['378328878', '2', '3', '4', '5', '6'],
    );
    expect(parseScreenWallPeerIds('not-json'), isEmpty);
  });

  test('addScreenWallPeerId enforces uniqueness and max 6 cap', () {
    var ids = <String>[];
    for (final id in ['1', '2', '3', '4', '5', '6', '7']) {
      ids = addScreenWallPeerId(ids, id);
    }
    expect(ids, ['1', '2', '3', '4', '5', '6']);
    expect(addScreenWallPeerId(['1'], ' 1 '), ['1']);
  });

  test('screenWallGridColumns picks balanced grid columns', () {
    expect(screenWallGridColumns(1, 900), 1);
    expect(screenWallGridColumns(2, 900), 2);
    expect(screenWallGridColumns(4, 900), 2);
    expect(screenWallGridColumns(6, 900), 3);
    expect(screenWallGridColumns(6, 600), 2);
  });
}
