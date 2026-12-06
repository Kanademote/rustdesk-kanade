import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/desktop/pages/streaming_program_path_dialog.dart';

void main() {
  testWidgets('Prefills a detected path and returns only a confirmed edit', (tester) async {
    String? selected;
    await tester.pumpWidget(MaterialApp(home: Builder(builder: (context) {
      return Material(child: TextButton(onPressed: () async {
        selected = await showDialog<String>(context: context, builder: (_) =>
          const StreamingProgramPathDialog(name: 'Sunshine', initial: 'C:/tools/sunshine.exe', browse: 'Browse', cancel: 'Cancel', confirm: 'OK'));
      }, child: const Text('Edit')));
    })));
    for (final confirm in [false, true]) {
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      expect(tester.widget<TextField>(find.byType(TextField)).controller!.text, 'C:/tools/sunshine.exe');
      await tester.enterText(find.byType(TextField), 'D:/Portable Sunshine/sunshine.exe');
      await tester.tap(find.text(confirm ? 'OK' : 'Cancel'));
      await tester.pumpAndSettle();
      expect(selected, confirm ? 'D:/Portable Sunshine/sunshine.exe' : isNull);
    }
  });
}
