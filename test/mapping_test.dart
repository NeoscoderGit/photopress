import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:photopress/photopress.dart';
import 'package:photopress/src/mapping.dart';
import 'package:photopress/src/rust/api.dart' as gen;

gen.CompressedPhotoDto dto({
  Uint8List? thumbnail,
  int elapsedMs = 1234,
  gen.PhotoFormatDto format = gen.PhotoFormatDto.avif,
}) => gen.CompressedPhotoDto(
  image: Uint8List(70),
  format: format,
  thumbnail: thumbnail,
  preview: Uint8List(5),
  width: 1920,
  height: 1080,
  speedUsed: 6,
  elapsedMs: BigInt.from(elapsedMs),
  overSizeCap: true,
);

String describe(PhotoPressException e) => switch (e) {
  EngineFailure() => 'engine:${e.code.name}',
};

void main() {
  test('all 14 codes map one to one by name', () {
    expect(gen.ErrorCodeDto.values, hasLength(14));
    expect(PhotoPressErrorCode.values, hasLength(14));
    for (final gen.ErrorCodeDto c in gen.ErrorCodeDto.values) {
      expect(mapErrorCode(c).name, c.name);
    }
    expect(
      gen.ErrorCodeDto.values.map((c) => mapErrorCode(c)).toSet(),
      hasLength(14),
    );
  });

  test('failure keeps every field', () {
    final PhotoPressException e = mapFailure(
      const gen.EngineFailure(
        code: gen.ErrorCodeDto.corruptImage,
        number: 1,
        step: 'decode',
        message: 'bad header',
      ),
    );
    expect(e, isA<EngineFailure>());
    expect(e.code, PhotoPressErrorCode.corruptImage);
    expect(e.number, 1);
    expect(e.step, 'decode');
    expect(e.message, 'bad header');
    expect(e.toString(), contains('corruptImage'));
  });

  test('sealed switch is exhaustive and reachable', () {
    final PhotoPressException e = mapFailure(
      const gen.EngineFailure(
        code: gen.ErrorCodeDto.ioError,
        number: 0,
        step: 'open',
        message: 'missing',
      ),
    );
    expect(describe(e), 'engine:ioError');
  });

  test('tiers map both ways', () {
    for (final gen.DeviceTierDto t in gen.DeviceTierDto.values) {
      expect(mapTier(t).name, t.name);
      expect(tierToDto(mapTier(t)), t);
    }
    expect(DeviceTier.values, hasLength(3));
  });

  test('elapsed ms becomes a Duration', () {
    final CompressedPhoto p = mapPhoto(dto(elapsedMs: 2750));
    expect(p.elapsed, const Duration(milliseconds: 2750));
    expect(p.width, 1920);
    expect(p.height, 1080);
    expect(p.speedUsed, 6);
    expect(p.overSizeCap, isTrue);
  });

  test('null thumbnail stays null and totalBytes is the image alone', () {
    final CompressedPhoto p = mapPhoto(dto());
    expect(p.thumbnail, isNull);
    expect(p.totalBytes, 70);
  });

  test('formats map both ways', () {
    expect(gen.PhotoFormatDto.values, hasLength(2));
    expect(PhotoFormat.values, hasLength(2));
    for (final gen.PhotoFormatDto f in gen.PhotoFormatDto.values) {
      expect(mapFormat(f).name, f.name);
      expect(formatToDto(mapFormat(f)), f);
    }
  });

  test('the photo carries its format', () {
    expect(mapPhoto(dto()).format, PhotoFormat.avif);
    expect(
      mapPhoto(dto(format: gen.PhotoFormatDto.webp)).format,
      PhotoFormat.webp,
    );
  });

  test('totalBytes adds the thumbnail', () {
    final CompressedPhoto p = mapPhoto(dto(thumbnail: Uint8List(30)));
    expect(p.thumbnail, hasLength(30));
    expect(p.totalBytes, 100);
  });
}
