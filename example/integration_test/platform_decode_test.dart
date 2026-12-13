import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:photopress/photopress.dart';

/// Platform decode route (add-native-image-input 4.1, 4.2). Synthetic fixtures made from
/// `assets/fixture.jpg` (2000x1500). Expectations follow `supportedFormats`: a format the device
/// lists must compress, one it does not list must fail with `unsupportedFormat`.
void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  late Directory dir;
  late PhotoPressEngine engine;
  late List<InputFormat> formats;

  setUpAll(() async {
    dir = Directory.systemTemp.createTempSync('photopress_pd');
    engine = await PhotoPressEngine.create();
    formats = await PhotoPressEngine.supportedFormats();
  });

  tearDownAll(() {
    engine.dispose();
    dir.deleteSync(recursive: true);
  });

  Future<String> stage(String asset) async {
    final ByteData data = await rootBundle.load('assets/$asset');
    final File f = File('${dir.path}/${asset.split('/').last}');
    f.writeAsBytesSync(
      data.buffer.asUint8List(data.offsetInBytes, data.lengthInBytes),
    );
    return f.path;
  }

  testWidgets('supportedFormats always has the Rust formats', (_) async {
    expect(
      formats,
      containsAll(<InputFormat>[
        InputFormat.jpeg,
        InputFormat.png,
        InputFormat.gif,
        InputFormat.bmp,
        InputFormat.tiff,
      ]),
    );
    // ignore: avoid_print
    print('supportedFormats: ${formats.map((InputFormat f) => f.name)}');
  });

  Future<void> check(
    String asset,
    InputFormat format,
    int width,
    int height,
  ) async {
    final String path = await stage(asset);
    if (!formats.contains(format)) {
      await expectLater(
        engine.compressPhoto(path),
        throwsA(
          isA<EngineFailure>().having(
            (EngineFailure e) => e.code,
            'code',
            PhotoPressErrorCode.unsupportedFormat,
          ),
        ),
      );
      return;
    }
    final Stopwatch sw = Stopwatch()..start();
    final CompressedPhoto p = await engine.compressPhoto(path);
    // ignore: avoid_print
    print('$asset: ${sw.elapsedMilliseconds} ms, ${p.width}x${p.height}');
    expect(p.totalBytes, lessThanOrEqualTo(80000));
    expect((p.width, p.height), (width, height));
    expect(String.fromCharCodes(p.image.sublist(0, 4)), 'RIFF');
    expect(String.fromCharCodes(p.image.sublist(8, 12)), 'WEBP');
  }

  testWidgets('HEIC compresses where listed, else unsupportedFormat', (
    _,
  ) async {
    await check('fixture.heic', InputFormat.heic, 1440, 1080);
  });

  testWidgets('AVIF compresses where listed, else unsupportedFormat', (
    _,
  ) async {
    await check('fixture.avif', InputFormat.avif, 1440, 1080);
  });

  testWidgets('portrait AVIF is fitted portrait-aware (1080x1440)', (_) async {
    await check('fixture_portrait.avif', InputFormat.avif, 1080, 1440);
  });

  testWidgets(
    'DNG (RAW route) compresses where listed, else unsupportedFormat',
    (_) async {
      await check('formats/sample.dng', InputFormat.raw, 256, 192);
    },
  );

  testWidgets('HEIC with an irot box comes out upright (192x256)', (_) async {
    await check('formats/rotated.heic', InputFormat.heic, 192, 256);
  });

  testWidgets('a non-image is unsupportedFormat, never corruptImage', (
    _,
  ) async {
    final File f = File('${dir.path}/junk.bin')
      ..writeAsBytesSync(List<int>.filled(4096, 0xAB));
    await expectLater(
      engine.compressPhoto(f.path),
      throwsA(
        isA<EngineFailure>().having(
          (EngineFailure e) => e.code,
          'code',
          PhotoPressErrorCode.unsupportedFormat,
        ),
      ),
    );
  });

  testWidgets('SVG gives unsupportedFormat', (_) async {
    const String svgContent =
        '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">'
        '<rect width="8" height="8" fill="red"/></svg>';
    final File f = File('${dir.path}/tiny.svg')
      ..writeAsStringSync(svgContent);
    await expectLater(
      engine.compressPhoto(f.path),
      throwsA(
        isA<EngineFailure>().having(
          (EngineFailure e) => e.code,
          'code',
          PhotoPressErrorCode.unsupportedFormat,
        ),
      ),
    );
  });

  testWidgets('truncated HEIC gives corruptImage where HEIC is listed', (
    _,
  ) async {
    final String srcPath = await stage('fixture.heic');
    final List<int> bytes = File(srcPath).readAsBytesSync();
    final File f = File('${dir.path}/truncated.heic')
      ..writeAsBytesSync(bytes.sublist(0, bytes.length ~/ 2));
    await expectLater(
      engine.compressPhoto(f.path),
      throwsA(
        isA<EngineFailure>().having(
          (EngineFailure e) => e.code,
          'code',
          formats.contains(InputFormat.heic)
              ? PhotoPressErrorCode.corruptImage
              : PhotoPressErrorCode.unsupportedFormat,
        ),
      ),
    );
  });
}
