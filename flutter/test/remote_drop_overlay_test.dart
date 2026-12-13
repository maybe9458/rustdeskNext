import 'package:flutter_hbb/desktop/widgets/remote_drop_overlay.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('buildDesktopDropTargetPath formats single file and folder names', () {
    expect(
      buildDesktopDropTargetPath('/Users/alice/Downloads/report.pdf'),
      ':desktop:report.pdf',
    );
    expect(
      buildDesktopDropTargetPath('/Users/alice/Projects/demo/'),
      ':desktop:demo',
    );
    expect(
      buildDesktopDropTargetPath('/tmp/anything', suggestedName: 'notes.txt'),
      ':desktop:notes.txt',
    );
  });

  test('buildDesktopDropTargetPath rejects unsafe or empty names', () {
    expect(buildDesktopDropTargetPath(''), isNull);
    expect(buildDesktopDropTargetPath('   '), isNull);
    expect(buildDesktopDropTargetPath('/'), isNull);
    expect(
      buildDesktopDropTargetPath('/tmp/ok.txt', suggestedName: '../evil.txt'),
      ':desktop:ok.txt',
    );
    expect(buildDesktopDropTargetPath('..'), isNull);
  });
}
