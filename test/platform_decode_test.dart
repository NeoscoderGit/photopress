import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:photopress/src/mapping.dart';
import 'package:photopress/src/platform_decode.dart';
import 'package:photopress/src/rust/api.dart' as gen;
import 'package:photopress/src/types.dart';

CompressedPhoto photo() => CompressedPhoto(
  image: Uint8List(1),
  format: PhotoFormat.avif,
  thumbnail: null,
  preview: Uint8List(1),
  width: 1,
  height: 1,
  speedUsed: 1,
  elapsed: Duration.zero,
  overSizeCap: false,
);

EngineFailure failure(PhotoPressErrorCode code) =>
    EngineFailure(code: code, number: 13, step: 'sniff', message: 'x');

final DecodedPixels pixels = DecodedPixels(
  rgba: Uint8List(0),
  width: 2,
  height: 1,
  stride: 8,
);

void mockChannel(Future<Object?>? Function(MethodCall) handler) {
  TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .setMockMethodCallHandler(platformDecodeChannel, handler);
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  tearDown(() {
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(platformDecodeChannel, null);
  });

  group('platformFormats (capability by API level)', () {
    Future<Set<InputFormat>> withSdk(List<String> names) async {
      mockChannel((MethodCall c) async => names);
      return platformFormats();
    }

    test('API 26: no platform formats', () async {
      expect(await withSdk(<String>[]), isEmpty);
    });

    test('API 34: heic and raw, avif', () async {
      expect(await withSdk(<String>['heic', 'raw', 'avif']), <InputFormat>{
        InputFormat.heic,
        InputFormat.raw,
        InputFormat.avif,
      });
    });

    test('no plugin (iOS, other): empty, no throw', () async {
      expect(await platformFormats(), isEmpty);
    });

    test('Android 8 lists PNG (Rust) but not HEIC', () async {
      final List<InputFormat> all = mergeFormats(<InputFormat>[
        InputFormat.jpeg,
        InputFormat.png,
      ], await withSdk(<String>[]));
      expect(all, contains(InputFormat.png));
      expect(all, isNot(contains(InputFormat.heic)));
    });

    test('API 34 merge keeps enum order, no duplicates', () async {
      final List<InputFormat> all = mergeFormats(<InputFormat>[
        InputFormat.png,
        InputFormat.jpeg,
        InputFormat.png,
      ], await withSdk(<String>['avif', 'heic', 'raw']));
      expect(all, <InputFormat>[
        InputFormat.jpeg,
        InputFormat.png,
        InputFormat.heic,
        InputFormat.avif,
        InputFormat.raw,
      ]);
    });
  });

  test('every Rust input format maps', () {
    expect(
      gen.InputFormatDto.values.map(mapInputFormat).map((f) => f.name),
      gen.InputFormatDto.values.map((f) => f.name),
    );
  });

  group('platformDecode', () {
    test('returns the pixels the plugin sent', () async {
      mockChannel(
        (MethodCall c) async => <String, Object?>{
          'rgba': Uint8List(16),
          'width': 2,
          'height': 2,
          'stride': 8,
        },
      );
      final DecodedPixels? p = await platformDecode('/x.heic');
      expect((p?.width, p?.height, p?.stride, p?.rgba.length), (2, 2, 8, 16));
    });

    test('no plugin is null', () async {
      expect(await platformDecode('/x.heic'), isNull);
    });

    for (final (String code, PhotoPressErrorCode want)
        in <(String, PhotoPressErrorCode)>[
          ('unsupported', PhotoPressErrorCode.unsupportedFormat),
          ('corrupt', PhotoPressErrorCode.corruptImage),
          ('io', PhotoPressErrorCode.ioError),
        ]) {
      test('plugin error $code maps to ${want.name}', () async {
        mockChannel(
          (MethodCall c) async => throw PlatformException(code: code),
        );
        await expectLater(
          platformDecode('/x.heic'),
          throwsA(
            isA<EngineFailure>()
                .having((EngineFailure e) => e.code, 'code', want)
                .having(
                  (EngineFailure e) => e.message,
                  'message',
                  isNot(contains('/')),
                ),
          ),
        );
      });
    }
  });

  group('compressWithPlatformFallback', () {
    Future<DecodedPixels?> ok(String _) async => pixels;
    Future<CompressedPhoto> viaPixels(DecodedPixels _) async => photo();

    test('Rust success never asks the platform', () async {
      bool asked = false;
      await compressWithPlatformFallback(
        path: '/a.jpg',
        viaRust: () async => photo(),
        viaPixels: viaPixels,
        decode: (String p) async {
          asked = true;
          return null;
        },
      );
      expect(asked, isFalse);
    });

    test('unsupportedFormat falls through to the platform pixels', () async {
      DecodedPixels? seen;
      await compressWithPlatformFallback(
        path: '/a.heic',
        viaRust: () async =>
            throw failure(PhotoPressErrorCode.unsupportedFormat),
        viaPixels: (DecodedPixels p) async {
          seen = p;
          return photo();
        },
        decode: ok,
      );
      expect(seen, same(pixels));
    });

    test('other Rust failures are not retried on the platform', () async {
      bool asked = false;
      await expectLater(
        compressWithPlatformFallback(
          path: '/a.png',
          viaRust: () async => throw failure(PhotoPressErrorCode.corruptImage),
          viaPixels: viaPixels,
          decode: (String p) async {
            asked = true;
            return pixels;
          },
        ),
        throwsA(
          isA<EngineFailure>().having(
            (EngineFailure e) => e.code,
            'code',
            PhotoPressErrorCode.corruptImage,
          ),
        ),
      );
      expect(asked, isFalse);
    });

    test('no platform route keeps the original unsupportedFormat', () async {
      final EngineFailure original = failure(
        PhotoPressErrorCode.unsupportedFormat,
      );
      await expectLater(
        compressWithPlatformFallback(
          path: '/a.heic',
          viaRust: () async => throw original,
          viaPixels: viaPixels,
          decode: (String p) async => null,
        ),
        throwsA(same(original)),
      );
    });

    test(
      'platform unsupported and corrupt surface as their own codes',
      () async {
        for (final PhotoPressErrorCode code in <PhotoPressErrorCode>[
          PhotoPressErrorCode.unsupportedFormat,
          PhotoPressErrorCode.corruptImage,
        ]) {
          await expectLater(
            compressWithPlatformFallback(
              path: '/a.heic',
              viaRust: () async =>
                  throw failure(PhotoPressErrorCode.unsupportedFormat),
              viaPixels: viaPixels,
              decode: (String p) async => throw failure(code),
            ),
            throwsA(
              isA<EngineFailure>().having(
                (EngineFailure e) => e.code,
                'code',
                code,
              ),
            ),
          );
        }
      },
    );

    test('compress failure on the pixels propagates', () async {
      await expectLater(
        compressWithPlatformFallback(
          path: '/a.heic',
          viaRust: () async =>
              throw failure(PhotoPressErrorCode.unsupportedFormat),
          viaPixels: (DecodedPixels p) async =>
              throw failure(PhotoPressErrorCode.invalidArgument),
          decode: ok,
        ),
        throwsA(isA<EngineFailure>()),
      );
    });
  });
}
