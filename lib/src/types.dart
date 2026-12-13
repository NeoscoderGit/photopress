import 'dart:typed_data';

/// Device class the engine picked once at creation from total RAM (unknown is `low`).
enum DeviceTier { low, mid, high }

/// Still-image input formats. Which of them this device reads:
/// `PhotoPressEngine.supportedFormats`.
enum InputFormat { jpeg, png, webp, gif, bmp, tiff, heic, avif, raw }

/// Output image format of [CompressedPhoto.image]. WebP is the default; pass
/// `format: PhotoFormat.avif` to opt in to AVIF.
enum PhotoFormat { avif, webp }

/// One compressed photo. EXIF, XMP and GPS are stripped from every output.
final class CompressedPhoto {
  const CompressedPhoto({
    required this.image,
    required this.format,
    required this.thumbnail,
    required this.preview,
    required this.width,
    required this.height,
    required this.speedUsed,
    required this.elapsed,
    required this.overSizeCap,
  });

  /// The main image (AVIF or WebP, see [format]), fitted inside 1920x1080 (aspect kept).
  final Uint8List image;

  /// Format of [image] and of [thumbnail].
  final PhotoFormat format;

  /// 192 px base layer, counted inside the 80,000-byte total; null when the settings give none.
  final Uint8List? thumbnail;

  /// JPEG preview.
  final Uint8List preview;
  final int width;
  final int height;

  /// Encoder speed actually used.
  final int speedUsed;

  /// Engine time for this photo (open plus round 1), not the full round trip.
  final Duration elapsed;

  /// Warning only: the output is over the size cap. Never an error.
  final bool overSizeCap;

  /// Bytes to send: image plus thumbnail. Counts against the 80,000-byte budget.
  int get totalBytes => image.length + (thumbnail?.length ?? 0);
}

/// Stable error codes, names match `crate/bindings/napi/index.d.ts`.
enum PhotoPressErrorCode {
  corruptImage,
  tooLarge,
  encodeFailed,
  overSizeCap,
  badSignature,
  chainBroken,
  chunkChecksum,
  tornRecord,
  storageFull,
  invalidSettings,
  unsupportedVersion,
  malformed,
  ioError,
  invalidArgument,

  /// Engine code 13: the file is not a format this device can read (see
  /// `PhotoPressEngine.supportedFormats`).
  unsupportedFormat,
}

/// A failed engine call.
sealed class PhotoPressException implements Exception {
  const PhotoPressException({
    required this.code,
    required this.number,
    required this.step,
    required this.message,
  });

  final PhotoPressErrorCode code;

  /// Engine code number (1..13), 0 for the binding-level codes.
  final int number;

  /// Pipeline step name only.
  final String step;

  /// Never photo bytes, keys, GPS or the full path.
  final String message;

  @override
  String toString() =>
      'PhotoPressException(${code.name}, step: $step): $message';
}

/// The engine refused or failed the call.
final class EngineFailure extends PhotoPressException {
  const EngineFailure({
    required super.code,
    required super.number,
    required super.step,
    required super.message,
  });
}
