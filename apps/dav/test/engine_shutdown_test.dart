import 'dart:io';
import 'package:flutter_test/flutter_test.dart';
import 'package:twodrive_dav/client.dart';

Future<StorageClient> startEngine(String mode, {Directory? state}) async {
  final directory =
      state ?? await Directory.systemTemp.createTemp('twodrive-quit-');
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
    if quit and mode == 'alive':
        os.close(1)
        # Closing stdin alone is not confirmation that the process exited.
        sys.stdin.read()
        root = sys.argv[sys.argv.index('--state') + 1]
        open(os.path.join(root, 'stdin-closed'), 'w').close()
        deadline = time.monotonic() + 12
        while os.path.isdir(root) and time.monotonic() < deadline:
            if os.path.exists(os.path.join(root, 'release')):
                os._exit(0)
            time.sleep(0.02)
        os._exit(1)
    if quit and mode == 'inherited-stdout':
        # A descendant holds stdout open, well beyond the reply deadline.
        if os.fork():
            os._exit(0)
        root = sys.argv[sys.argv.index('--state') + 1]
        deadline = time.monotonic() + 12
        while os.path.isdir(root) and time.monotonic() < deadline:
            time.sleep(0.02)
        os._exit(0)
    if quit and mode == 'exit':
        os._exit(0)
    if quit and mode == 'invalid-reply':
        print(json.dumps({'id': command['id'], 'ok': True}), flush=True)
        os._exit(0)
    if quit and mode == 'slow-reply':
        # Normal mount cleanup can take longer than the post-exit drain.
        time.sleep(1.25)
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
  for (final mode in ['eof', 'exit', 'invalid-reply', 'inherited-stdout']) {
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
    'retry after EOF waits for the live engine and permits another attempt',
    () async {
      final state = await Directory.systemTemp.createTemp('twodrive-live-');
      final client = await startEngine('alive', state: state);
      expect(
        await client.shutdown().timeout(const Duration(seconds: 3)),
        isFalse,
      );
      final retry = client.shutdown();
      expect(client.shutdown(), same(retry));
      expect(await retry.timeout(const Duration(seconds: 6)), isFalse);
      expect(await File('${state.path}/stdin-closed').exists(), isTrue);
      expect(client.available, isFalse);
      expect(client.quitting, isFalse);
      expect(client.activity, isEmpty);
      expect(client.error, contains('引擎仍在运行'));
      await File('${state.path}/release').create();
      expect(
        await client.shutdown().timeout(const Duration(seconds: 3)),
        isTrue,
      );
    },
    skip: !Platform.isLinux,
  );
  test(
    'a live engine has no post-exit deadline on ordinary mount cleanup',
    () async {
      final client = await startEngine('slow-reply');
      expect(
        await client.shutdown().timeout(const Duration(seconds: 5)),
        isTrue,
      );
      expect(client.error, isNull);
    },
    skip: !Platform.isLinux,
  );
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
