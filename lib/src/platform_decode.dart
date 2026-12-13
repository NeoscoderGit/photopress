import 'package:flutter/services.dart';

import 'types.dart';

/// Channel of the native plugin class `PhotoPressPlugin`: Java `ImageDecoder` on Android, Swift
/// ImageIO (`CGImageSourceCreateThumbnailAtIndex`) on iOS. Both answer the same methods and codes.
const MethodChannel platformDecodeChannel = MethodChannel(
  'dev.photopress/platform_decode',
);

/// Pixels a platform decoder produced: upright, already fitted inside the output frame,
/// R,G,B,A rows [stride] bytes apart.
final class DecodedPixels {
  const DecodedPixels({
    required this.rgba,
    required this.width,
    required this.height,
    required this.stride,
  });

  final Uint8List rgba;
  final int width;
  final int height;
  final int stride;
}

/// Formats the platform route adds on this device (Android 9+ `ImageDecoder`, iOS ImageIO: HEIC,
/// RAW, and AVIF where the OS reads it). Empty where there is no route (other platforms,
/// Android below 9).
Future<Set<InputFormat>> platformFormats() async {
  try {
    final List<String>? names = await platformDecodeChannel
        .invokeListMethod<String>('supportedFormats');
    return <InputFormat>{
      for (final String n in names ?? const <String>[])
        ...InputFormat.values.where((InputFormat f) => f.name == n),
    };
  } on MissingPluginException {
    return <InputFormat>{};
  } on PlatformException {
    return <InputFormat>{};
  }
}

EngineFailure _failure(PhotoPressErrorCode code, int number, String message) =>
    EngineFailure(
      code: code,
      number: number,
      step: 'platform_decode',
      message: message,
    );

/// Decodes [path] on the platform. Returns null when there is no platform route (the caller
/// keeps the original failure). Throws [EngineFailure]: `unsupportedFormat` when the OS has no
/// decoder for the file, `corruptImage` when a recognised image fails, `ioError` when unreadable.
Future<DecodedPixels?> platformDecode(String path) async {
  final Map<String, Object?>? map;
  try {
    map = await platformDecodeChannel.invokeMapMethod<String, Object?>(
      'decode',
      <String, Object?>{'path': path},
    );
  } on MissingPluginException {
    return null;
  } on PlatformException catch (e) {
    throw switch (e.code) {
      'unsupported' => _failure(
        PhotoPressErrorCode.unsupportedFormat,
        13,
        'No decoder for this file on this device',
      ),
      'corrupt' => _failure(
        PhotoPressErrorCode.corruptImage,
        1,
        'The image could not be decoded',
      ),
      _ => _failure(PhotoPressErrorCode.ioError, 0, 'Could not read the file'),
    };
  }
  final Object? rgba = map?['rgba'];
  final Object? width = map?['width'];
  final Object? height = map?['height'];
  final Object? stride = map?['stride'];
  if (rgba is! Uint8List || width is! int || height is! int || stride is! int) {
    throw _failure(
      PhotoPressErrorCode.corruptImage,
      1,
      'The platform decoder returned no pixels',
    );
  }
  return DecodedPixels(
    rgba: rgba,
    width: width,
    height: height,
    stride: stride,
  );
}

/// Rust first; when it reports `unsupportedFormat` and the platform route exists, [viaPixels]
/// compresses what the platform decoded. With no route, or when the platform decoder cannot
/// read the file either, the caller sees `unsupportedFormat`.
Future<CompressedPhoto> compressWithPlatformFallback({
  required String path,
  required Future<CompressedPhoto> Function() viaRust,
  required Future<CompressedPhoto> Function(DecodedPixels) viaPixels,
  Future<DecodedPixels?> Function(String) decode = platformDecode,
}) async {
  try {
    return await viaRust();
  } on EngineFailure catch (rust) {
    if (rust.code != PhotoPressErrorCode.unsupportedFormat) {
      rethrow;
    }
    final DecodedPixels? pixels = await decode(path);
    if (pixels == null) {
      rethrow;
    }
    return viaPixels(pixels);
  }
}
