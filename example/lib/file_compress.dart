import 'dart:io';

import 'package:photopress/photopress.dart';

import 'format_sniff.dart';

/// What the example shows for one picked file: format, outcome and round trip.
final class FileOutcome {
  const FileOutcome({
    required this.detected,
    required this.sourceBytes,
    required this.roundTripMs,
    this.photo,
    this.error,
    this.ioError,
  });

  /// Format sniffed from the bytes; null when unrecognised.
  final InputFormat? detected;
  final int sourceBytes;
  final int roundTripMs;
  final CompressedPhoto? photo;
  final PhotoPressException? error;

  /// Non-null when a [FileSystemException] or other I/O failure prevented the
  /// operation; human-readable message. Mutually exclusive with [error].
  final String? ioError;
}

/// The one code path for a picked file (the picker and `formats_test` both use it). The clock
/// stops after [onPhoto] returns, so the UI can include showing the preview in the round trip.
/// Never throws: I/O and compression failures are returned in [FileOutcome.ioError] /
/// [FileOutcome.error] respectively.
Future<FileOutcome> compressFile(
  PhotoPressEngine engine,
  File file,
  PhotoFormat format, {
  Future<void> Function(CompressedPhoto photo)? onPhoto,
}) async {
  final Stopwatch sw = Stopwatch()..start();
  int sourceBytes = 0;
  InputFormat? detected;
  try {
    sourceBytes = await file.length();
    detected = await sniffFile(file);
    final CompressedPhoto photo = await engine.compressPhoto(
      file.path,
      format: format,
    );
    if (onPhoto != null) {
      await onPhoto(photo);
    }
    return FileOutcome(
      detected: detected,
      sourceBytes: sourceBytes,
      roundTripMs: (sw..stop()).elapsedMilliseconds,
      photo: photo,
    );
  } on PhotoPressException catch (e) {
    return FileOutcome(
      detected: detected,
      sourceBytes: sourceBytes,
      roundTripMs: (sw..stop()).elapsedMilliseconds,
      error: e,
    );
  } on Exception catch (e) {
    return FileOutcome(
      detected: detected,
      sourceBytes: sourceBytes,
      roundTripMs: (sw..stop()).elapsedMilliseconds,
      ioError: e.toString(),
    );
  }
}
