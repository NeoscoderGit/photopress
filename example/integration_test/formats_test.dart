import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:photopress/photopress.dart';
import 'package:photopress_example/file_compress.dart';

/// One synthetic fixture per input format (`assets/formats/`, 256x192 made from `fixture.jpg`;
/// the DNG from `tool/gen_dng.py`), through `compressFile`, the code path the example's file
/// picker uses (add-native-image-input 5.2). A format `supportedFormats` lists must compress
/// and be detected as itself; one it does not list must fail with `unsupportedFormat`.
void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  late Directory dir;
  late PhotoPressEngine engine;
  late List<InputFormat> formats;

  setUpAll(() async {
    dir = Directory.systemTemp.createTempSync('photopress_fmt');
    engine = await PhotoPressEngine.create();
    formats = await PhotoPressEngine.supportedFormats();
    // ignore: avoid_print
    print('supportedFormats: ${formats.map((InputFormat f) => f.name)}');
  });

  tearDownAll(() {
    engine.dispose();
    dir.deleteSync(recursive: true);
  });

  Future<File> stage(String name) async {
    final ByteData data = await rootBundle.load('assets/formats/$name');
    final File f = File('${dir.path}/$name');
    f.writeAsBytesSync(
      data.buffer.asUint8List(data.offsetInBytes, data.lengthInBytes),
    );
    return f;
  }

  void check(
    String name,
    InputFormat format, {
    int width = 256,
    int height = 192,
  }) {
    testWidgets('$name: ${format.name}', (_) async {
      final FileOutcome out = await compressFile(
        engine,
        await stage(name),
        PhotoFormat.avif,
      );
      expect(out.detected, format);
      final CompressedPhoto? p = out.photo;
      if (!formats.contains(format)) {
        expect(p, isNull);
        expect(out.error?.code, PhotoPressErrorCode.unsupportedFormat);
        // ignore: avoid_print
        print('$name: unsupportedFormat, ${out.roundTripMs} ms');
        return;
      }
      expect(out.error, isNull);
      expect(p, isNotNull);
      if (p == null) {
        return;
      }
      // ignore: avoid_print
      print('$name: ${out.roundTripMs} ms, ${p.width}x${p.height}');
      expect((p.width, p.height), (width, height));
      expect(p.totalBytes, lessThanOrEqualTo(80000));
      expect(String.fromCharCodes(p.image.sublist(4, 8)), 'ftyp');
    });
  }

  check('sample.jpg', InputFormat.jpeg);
  check('sample.png', InputFormat.png);
  check('sample.webp', InputFormat.webp);
  check('sample.gif', InputFormat.gif);
  check('sample.bmp', InputFormat.bmp);
  check('sample.tiff', InputFormat.tiff);
  check('sample.heic', InputFormat.heic);
  check('sample.avif', InputFormat.avif);
  check('sample.dng', InputFormat.raw);
  // Stored 256x192 with an irot box: displayed (and compressed) portrait.
  check('rotated.heic', InputFormat.heic, width: 192, height: 256);

  testWidgets('a non-image is not detected and is unsupportedFormat', (
    _,
  ) async {
    final File f = File('${dir.path}/junk.bin')
      ..writeAsBytesSync(List<int>.filled(4096, 0xAB));
    final FileOutcome out = await compressFile(engine, f, PhotoFormat.avif);
    expect(out.detected, isNull);
    expect(out.error?.code, PhotoPressErrorCode.unsupportedFormat);
  });
}
