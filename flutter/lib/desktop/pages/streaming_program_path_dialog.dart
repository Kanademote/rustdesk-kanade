import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';

class StreamingProgramPathDialog extends StatefulWidget {
  final String name, initial, browse, cancel, confirm;
  const StreamingProgramPathDialog({required this.name, required this.initial, required this.browse, required this.cancel, required this.confirm});
  @override
  State<StreamingProgramPathDialog> createState() => _ProgramPathDialogState();
}

class _ProgramPathDialogState extends State<StreamingProgramPathDialog> {
  late final field = TextEditingController(text: widget.initial);
  @override
  void dispose() { field.dispose(); super.dispose(); }
  @override
  Widget build(BuildContext context) => AlertDialog(
    title: Text(widget.name), content: SizedBox(width: 440, child: TextField(
      controller: field, autofocus: true, maxLines: 1,
      decoration: InputDecoration(hintText: 'C:/Programs/' + widget.name + '.exe'),
    )), actions: [
      TextButton(onPressed: () async {
        final file = await FilePicker.platform.pickFiles(type: FileType.custom, allowedExtensions: ['exe'], allowMultiple: false);
        if (mounted && file?.files.single.path != null) field.text = file!.files.single.path!;
      }, child: Text(widget.browse)),
      TextButton(onPressed: () => Navigator.pop(context), child: Text(widget.cancel)),
      TextButton(onPressed: () => Navigator.pop(context, field.text), child: Text(widget.confirm)),
    ],
  );
}
