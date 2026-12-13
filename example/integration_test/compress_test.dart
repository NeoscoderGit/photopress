import 'dart:io';
import 'dart:isolate';

import 'package:flutter/scheduler.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:photopress/photopress.dart';

/// Result of one compression, as plain data (crosses isolates).
typedef Summary = ({
  String format,
  int totalBytes,
  int width,
  int height,
  bool overSizeCap,
  List<int> head,
  int endUs,
  int elapsedUs,
});

/// Top-level chunk FourCCs of a RIFF/WEBP file.
List<String> webpChunks(Uint8List b) {
  final List<String> out = <String>[];
  int i = 12;
  while (i + 8 <= b.length) {
    out.add(String.fromCharCodes(b.sublist(i, i + 4)));
    final int size = b[i + 4] | b[i + 5] << 8 | b[i + 6] << 16 | b[i + 7] << 24;
    i += 8 + size + (size & 1);
  }
  return out;
}

/// Runs in a spawned isolate: its own bridge and its own engine.
Future<Summary> compressInIsolate(String path) async {
  final PhotoPressEngine engine = await PhotoPressEngine.create();
  try {
    final CompressedPhoto p = await engine.compressPhoto(path);
    return (
      format: p.format.name,
      totalBytes: p.totalBytes,
      width: p.width,
      height: p.height,
      overSizeCap: p.overSizeCap,
      head: p.image.sublist(0, 12),
      endUs: DateTime.now().microsecondsSinceEpoch,
      elapsedUs: p.elapsed.inMicroseconds,
    );
  } finally {
    engine.dispose();
  }
}

/// Top level so the isolate closure captures only [path] (a test body's context is not sendable).
Future<Summary> runInBackground(String path) =>
    Isolate.run(() => compressInIsolate(path));

void main() {
  final IntegrationTestWidgetsFlutterBinding binding =
      IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  late Directory dir;
  late PhotoPressEngine engine;

  setUpAll(() async {
    dir = Directory.systemTemp.createTempSync('photopress_it');
    engine = await PhotoPressEngine.create();
  });

  tearDownAll(() {
    engine.dispose();
    dir.deleteSync(recursive: true);
  });

  Future<File> fixture() async {
    final ByteData data = await rootBundle.load('assets/fixture.jpg');
    final File file = File('${dir.path}/fixture.jpg');
    file.writeAsBytesSync(
      data.buffer.asUint8List(data.offsetInBytes, data.lengthInBytes),
    );
    return file;
  }

  testWidgets('compresses the synthetic fixture inside the budget', (_) async {
    final File file = await fixture();
    final CompressedPhoto photo = await engine.compressPhoto(file.path);
    expect(photo.totalBytes, lessThanOrEqualTo(80000));
    expect(photo.preview.length, greaterThan(2));
    expect(photo.preview[0], 0xFF); // JPEG start of image
    expect(photo.preview[1], 0xD8);
    expect(photo.width, lessThanOrEqualTo(1920));
    expect(photo.height, lessThanOrEqualTo(1080));
    expect(photo.format, PhotoFormat.webp);
    expect(photo.image, isNotEmpty);
    // WebP: RIFF container at byte 0, 'WEBP' at byte 8.
    expect(String.fromCharCodes(photo.image.sublist(0, 4)), 'RIFF');
    expect(String.fromCharCodes(photo.image.sublist(8, 12)), 'WEBP');
  });

  testWidgets('WebP: RIFF/WEBP, inside the budget and the frame, no metadata', (
    _,
  ) async {
    final File file = await fixture();
    final CompressedPhoto photo = await engine.compressPhoto(
      file.path,
      format: PhotoFormat.webp,
    );
    expect(photo.format, PhotoFormat.webp);
    expect(String.fromCharCodes(photo.image.sublist(0, 4)), 'RIFF');
    expect(String.fromCharCodes(photo.image.sublist(8, 12)), 'WEBP');
    expect(photo.overSizeCap, isFalse);
    expect(photo.totalBytes, lessThanOrEqualTo(80000));
    // The fixture is 2000x1500 (4:3): the frame fit is 1440x1080.
    expect(photo.width, 1440);
    expect(photo.height, 1080);
    expect(photo.preview[0], 0xFF);
    expect(photo.preview[1], 0xD8);
    final List<String> chunks = webpChunks(photo.image);
    expect(chunks, isNotEmpty);
    expect(chunks, isNot(contains('EXIF')));
    expect(chunks, isNot(contains('XMP ')));
    final Uint8List? thumb = photo.thumbnail;
    if (thumb != null) {
      expect(String.fromCharCodes(thumb.sublist(8, 12)), 'WEBP');
      expect(webpChunks(thumb), isNot(contains('EXIF')));
      expect(webpChunks(thumb), isNot(contains('XMP ')));
    }
  });

  testWidgets('an engine in a background isolate works while the main one does,'
      ' and frames keep rendering', (tester) async {
    binding.framePolicy = LiveTestWidgetsFlutterBindingFramePolicy.fullyLive;
    final File file = await fixture();
    final String path = file.path;
    int frames = 0;
    void onTimings(List<FrameTiming> timings) => frames += timings.length;
    SchedulerBinding.instance.addTimingsCallback(onTimings);
    final AnimationController spinner = AnimationController(
      vsync: tester,
      duration: const Duration(seconds: 1),
    )..repeat();
    await tester.pumpWidget(
      Directionality(
        textDirection: TextDirection.ltr,
        child: RotationTransition(
          turns: spinner,
          child: const SizedBox(width: 50, height: 50),
        ),
      ),
    );
    late final Summary background;
    late final CompressedPhoto main;
    int mainEndUs = 0;
    final Stopwatch wall = Stopwatch()..start();
    try {
      final Future<Summary> bg = runInBackground(path);
      final Future<CompressedPhoto> fg = engine.compressPhoto(path).then((
        CompressedPhoto p,
      ) {
        mainEndUs = DateTime.now().microsecondsSinceEpoch;
        return p;
      });
      background = await bg;
      main = await fg;
      await Future<void>.delayed(const Duration(milliseconds: 100));
    } finally {
      spinner.dispose();
      SchedulerBinding.instance.removeTimingsCallback(onTimings);
    }
    // The spinner needs a frame every vsync: demand a lenient 2 frames per second (3 at least),
    // far below a healthy rate, so a blocked UI isolate fails and a slow emulator passes.
    final int minFrames = (wall.elapsedMilliseconds * 2 ~/ 1000).clamp(3, 1000);
    expect(frames, greaterThanOrEqualTo(minFrames));
    expect(background.format, 'webp');
    expect(String.fromCharCodes(background.head.sublist(0, 4)), 'RIFF');
    expect(background.totalBytes, lessThanOrEqualTo(80000));
    expect(background.width, lessThanOrEqualTo(1920));
    expect(background.height, lessThanOrEqualTo(1080));
    // Same frame as the main isolate. Bytes are not compared: each engine's speed governor is
    // independent state, so only the limits above are asserted.
    expect(background.width, main.width);
    expect(background.height, main.height);
    expect(main.format, PhotoFormat.webp);
    expect(main.totalBytes, lessThanOrEqualTo(80000));
    // One photo per process: the active spans [end - elapsed, end] must not overlap. `elapsed`
    // starts after the process lock, so a waiting call does not count its wait. 150 ms slack
    // covers the bridge latency between the compression end and the timestamp.
    const int slackUs = 150000;
    final int bgStart = background.endUs - background.elapsedUs;
    final int mainStart = mainEndUs - main.elapsed.inMicroseconds;
    final bool bgFirst = background.endUs <= mainEndUs;
    if (bgFirst) {
      expect(background.endUs, lessThanOrEqualTo(mainStart + slackUs));
    } else {
      expect(mainEndUs, lessThanOrEqualTo(bgStart + slackUs));
    }
  });

  testWidgets('a corrupt file gives corruptImage', (_) async {
    final File bad = File('${dir.path}/corrupt.jpg')
      ..writeAsBytesSync(Uint8List.fromList(<int>[0xFF, 0xD8, 0xFF, 1, 2, 3]));
    await expectLater(
      engine.compressPhoto(bad.path),
      throwsA(
        isA<PhotoPressException>().having(
          (PhotoPressException e) => e.code,
          'code',
          PhotoPressErrorCode.corruptImage,
        ),
      ),
    );
  });

  testWidgets('a missing file gives ioError without the file name', (_) async {
    const String name = 'no_such_photo_xyz.jpg';
    await expectLater(
      engine.compressPhoto('${dir.path}/$name'),
      throwsA(
        isA<PhotoPressException>()
            .having(
              (PhotoPressException e) => e.code,
              'code',
              PhotoPressErrorCode.ioError,
            )
            .having(
              (PhotoPressException e) => e.message,
              'message',
              isNot(contains(name)),
            ),
      ),
    );
  });

  testWidgets('a second call waits for the first and both succeed', (_) async {
    final File file = await fixture();
    final List<int> done = <int>[];
    final Future<CompressedPhoto> first = engine.compressPhoto(file.path).then((
      CompressedPhoto p,
    ) {
      done.add(1);
      return p;
    });
    final Future<CompressedPhoto> second = engine.compressPhoto(file.path).then(
      (CompressedPhoto p) {
        done.add(2);
        return p;
      },
    );
    final List<CompressedPhoto> photos = await Future.wait(
      <Future<CompressedPhoto>>[first, second],
    );
    // The engine runs one photo at a time (Rust process lock); it does not promise FIFO order.
    expect(done, unorderedEquals(<int>[1, 2]));
    for (final CompressedPhoto p in photos) {
      expect(p.totalBytes, lessThanOrEqualTo(80000));
    }
  });

  testWidgets('frames render while compressPhoto runs', (tester) async {
    binding.framePolicy = LiveTestWidgetsFlutterBindingFramePolicy.fullyLive;
    final File file = await fixture();
    int frames = 0;
    void onTimings(List<FrameTiming> timings) => frames += timings.length;
    SchedulerBinding.instance.addTimingsCallback(onTimings);
    final AnimationController spinner = AnimationController(
      vsync: tester,
      duration: const Duration(seconds: 1),
    )..repeat();
    await tester.pumpWidget(
      Directionality(
        textDirection: TextDirection.ltr,
        child: RotationTransition(
          turns: spinner,
          child: const SizedBox(width: 50, height: 50),
        ),
      ),
    );
    try {
      await engine.compressPhoto(file.path);
      await Future<void>.delayed(const Duration(milliseconds: 100));
    } finally {
      spinner.dispose();
      SchedulerBinding.instance.removeTimingsCallback(onTimings);
    }
    expect(frames, greaterThanOrEqualTo(1));
  });

  testWidgets('a disposed engine throws invalidArgument', (_) async {
    final PhotoPressEngine other = await PhotoPressEngine.create();
    other.dispose();
    await expectLater(
      other.compressPhoto('x'),
      throwsA(
        isA<PhotoPressException>()
            .having(
              (PhotoPressException e) => e.code,
              'code',
              PhotoPressErrorCode.invalidArgument,
            )
            .having((PhotoPressException e) => e.step, 'step', 'disposed'),
      ),
    );
  });
}
