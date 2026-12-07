import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'streaming_program_path_dialog.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import '../../common.dart';
import '../../models/platform_model.dart';

class StreamingSettings extends StatefulWidget {
  final VoidCallback? onSecurity;
  const StreamingSettings({super.key, this.onSecurity});
  @override
  State<StreamingSettings> createState() => _StreamingSettingsState();
}

class _StreamingSettingsState extends State<StreamingSettings> {
  Map<String, dynamic> paths = {};
  String message = '';
  bool busy = false;
  Process? pairing;
  final pin = TextEditingController();
  bool waitingPin = false;
  static const manualKey = 'streaming-manual-start';

  @override
  void initState() {
    super.initState();
    refreshPaths();
  }
  @override
  void dispose() {
    pairing?.stdin.close();
    pairing?.kill();
    pin.dispose();
    super.dispose();
  }
  Future<Map<String, dynamic>> run(String verb) async {
    final result = await Process.run(Platform.resolvedExecutable, ['--streaming-control', verb], stdoutEncoding: utf8);
    final reply = jsonDecode((result.stdout as String).trim()) as Map<String, dynamic>;
    if (result.exitCode != 0 || reply['ok'] != true) throw StateError(reply['error']?.toString() ?? translate('Streaming command failed'));
    return reply;
  }
  Future<void> refreshPaths() async {
    try {
      final result = await run('paths');
      if (mounted) setState(() => paths = result);
    } catch (e) { if (mounted) setState(() => message = e.toString()); }
  }
  Future<void> action(Future<void> Function() work) async {
    if (busy) return;
    setState(() { busy = true; message = ''; });
    try { await work(); } catch (e) {
      if (mounted) setState(() => message = e.toString());
    } finally { if (mounted) setState(() => busy = false); }
  }
  String keyFor(String name) => 'streaming-' + name + '-path';
  Future<void> savePath(String name, {bool clear = false}) async {
    var value = '';
    if (!clear) {
      final info = paths[name];
      final path = await showDialog<String>(context: context, builder: (_) => StreamingProgramPathDialog(
        name: name == 'sunshine' ? 'Sunshine' : 'Moonlight',
        browse: translate('Browse'), cancel: translate('Cancel'), confirm: translate('OK'),
        initial: bind.mainGetLocalOption(key: keyFor(name)).isNotEmpty
            ? bind.mainGetLocalOption(key: keyFor(name)) : (info is Map ? info['path'] as String? : null) ?? '',
      ));
      if (path == null) return;
      value = path.trim();
    }
    await bind.mainSetLocalOption(key: keyFor(name), value: value);
    await refreshPaths();
  }
  Future<void> pair() async {
    final child = await Process.start(Platform.resolvedExecutable, ['--streaming-control', 'pair']);
    if (!mounted) { child.kill(); return; }
    pairing = child;
    unawaited(child.stderr.drain<void>());
    try {
      bool ok = false;
      await for (final line in child.stdout.transform(utf8.decoder).transform(const LineSplitter())) {
        final reply = jsonDecode(line) as Map<String, dynamic>;
        if (reply['ok'] != true) throw StateError(reply['error']?.toString() ?? translate('Streaming command failed'));
        if (reply['event'] == 'pin') {
          if (mounted) setState(() => waitingPin = true);
        } else { ok = true; }
      }
      if (await child.exitCode != 0 || !ok) throw StateError(translate('Pairing was not completed'));
      if (mounted) setState(() => message = translate('Pairing complete'));
    } finally {
      await child.stdin.close().catchError((Object _) {});
      child.kill();
      pairing = null;
      if (mounted) { pin.clear(); setState(() => waitingPin = false); }
    }
  }
  Widget program(String name, String label) {
    final info = paths[name];
    final selected = bind.mainGetLocalOption(key: keyFor(name));
    final path = info is Map ? info['path'] as String? : null;
    return ListTile(
      title: Text(label),
      subtitle: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
        SelectableText(path ?? (selected.isEmpty ? translate('Not found on PATH') : selected)),
        if (path != null) Text(translate(info['compatible'] == true ? (selected.isNotEmpty ? 'Selected manually' : info['source'] == 'installed' ? 'Installation Path' : 'Detected on PATH') : 'Incompatible streaming build')),
        Wrap(children: [TextButton(onPressed: busy ? null : () => action(() => savePath(name)), child: Text(translate('Edit'))),
          TextButton(onPressed: busy || selected.isEmpty ? null : () => action(() => savePath(name, clear: true)), child: Text(translate('Use PATH')))])
      ]),
    );
  }
  @override
  Widget build(BuildContext context) {
    final manual = bind.mainGetLocalOption(key: manualKey) == 'Y';
    return ListView(padding: const EdgeInsets.all(20), children: [
      Text(translate('Streaming settings'), style: Theme.of(context).textTheme.titleLarge),
      program('sunshine', 'Sunshine'),
      if (!bind.isIncomingOnly()) program('moonlight', 'Moonlight'),
      SwitchListTile(title: Text(translate('Allow manual Sunshine startup')), subtitle: Text(translate('Connecting never starts another Sunshine host')), value: manual,
        onChanged: busy ? null : (v) => action(() async { await bind.mainSetLocalOption(key: manualKey, value: v ? 'Y' : ''); })),
      Wrap(spacing: 8, children: [
        OutlinedButton(onPressed: busy ? null : () => action(() async { await refreshPaths(); await run('status'); if (mounted) setState(() => message = translate('Compatible Sunshine is running')); }), child: Text(translate('Check status'))),
        if (manual) OutlinedButton(onPressed: busy ? null : () => action(() async { await run('start'); if (mounted) setState(() => message = translate('Compatible Sunshine is running')); }), child: Text(translate('Start Sunshine'))),
        if (!bind.isIncomingOnly()) OutlinedButton(onPressed: busy ? null : () => action(pair), child: Text(translate('Pair Moonlight'))),
        if (widget.onSecurity != null) TextButton(onPressed: busy ? null : widget.onSecurity, child: Text(translate('Capture permissions'))),
      ]),
      if (waitingPin) ...[
        TextField(controller: pin, autofocus: true, obscureText: true, keyboardType: TextInputType.number, maxLength: 4, inputFormatters: [FilteringTextInputFormatter.digitsOnly], decoration: InputDecoration(labelText: translate('Enter the PIN displayed by Moonlight'))),
        Wrap(children: [TextButton(onPressed: () async { if (pin.text.length != 4) return; final child = pairing; if (child == null) return; try { child.stdin.write(pin.text + String.fromCharCode(10)); await child.stdin.flush(); } catch (_) { if (mounted) setState(() => message = translate('Pairing was not completed')); } finally { if (mounted) { pin.clear(); setState(() => waitingPin = false); } } }, child: Text(translate('OK'))),
        TextButton(onPressed: () { pairing?.stdin.close(); }, child: Text(translate('Cancel')))]),
      ],
      if (busy) const LinearProgressIndicator(),
      if (message.isNotEmpty) Semantics(liveRegion: true, child: SelectableText(message)),
    ]);
  }
}
