import 'dart:io';
import 'package:flutter_test/flutter_test.dart';
import 'package:twodrive_dav/client.dart';

Future<StorageClient> startEngine(String mode) async {
  final directory = await Directory.systemTemp.createTemp('twodrive-quit-');
  final client = StorageClient();
  addTearDown(() async {
    client.dispose();
    await directory.delete(recursive: true);
  });
  final engine = File('${directory.path}/test-engine');
  await engine.writeAsString(r'''#!/usr/bin/env python3
import json, os, sys, time
mode = sys.argv[sys.argv.index('--launcher') + 1]
for line in sys.stdin:
    command = json.loads(line)
    quit = command['op'] == 'quit'
    if quit and mode == 'eof':
        os.close(1)
        time.sleep(0.1)
        os._exit(0)
    if quit and mode == 'exit':
        os._exit(0)
    if quit and mode == 'invalid-reply':
        print(json.dumps({'id': command['id'], 'ok': True}), flush=True)
        os._exit(0)
    if quit and mode == 'delayed-reply':
        # A short-lived pipe writer delivers the final reply after process exit.
        if os.fork():
            os._exit(0)
        time.sleep(0.1)
    print(json.dumps({'id': command['id'], 'ok': True, 'result': {}}), flush=True)
    if quit:
        os._exit(0)
''');
  expect((await Process.run('chmod', ['700', engine.path])).exitCode, 0);
  await client.start(engine.path, directory.path, '', mode, server: true);
  expect(client.available, isTrue, reason: client.error);
  return client;
}

void main() {
  for (final mode in ['eof', 'exit', 'invalid-reply']) {
    test(
      'unacknowledged quit fails after engine $mode and can be retried',
      () async {
        final client = await startEngine(mode);
        final first = client.shutdown();
        expect(client.shutdown(), same(first));
        expect(await first.timeout(const Duration(seconds: 3)), isFalse);
        expect(client.quitting, isFalse);
        expect(client.available, isFalse);
        expect(client.error, isNotEmpty);
        expect(
          await client.shutdown().timeout(const Duration(seconds: 3)),
          isTrue,
        );
      },
      skip: !Platform.isLinux,
    );
  }
  test(
    'process exit does not discard a pending successful quit reply',
    () async {
      final client = await startEngine('delayed-reply');
      expect(
        await client.shutdown().timeout(const Duration(seconds: 3)),
        isTrue,
      );
      expect(client.quitting, isTrue);
      expect(client.error, isNull);
    },
    skip: !Platform.isLinux,
  );
}
