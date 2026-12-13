// Keep in sync with docs/integration/flutter.md. Not imported by main.dart;
// it exists so `flutter analyze` proves the documented examples compile.
import 'dart:typed_data';

import 'package:flutter/widgets.dart';
import 'package:photopress/photopress.dart';

Future<PhotoPressEngine> initialise() async {
  final PhotoPressEngine engine = await PhotoPressEngine.create();
  return engine;
}

Future<Widget?> compressAndPreview(PhotoPressEngine engine, String path) async {
  try {
    final CompressedPhoto photo = await engine.compressPhoto(path);
    // photo.totalBytes (image + thumbnail): normally at most 80,000 bytes, fitted inside 1920x1080.
    final Uint8List preview = photo.preview;
    return Image.memory(preview);
  } on PhotoPressException catch (e) {
    return handle(e);
  }
}

Widget? handle(PhotoPressException e) {
  switch (e.code) {
    case PhotoPressErrorCode.corruptImage:
    case PhotoPressErrorCode.ioError:
      // Ask for another photo.
      return null;
    default:
      // Log e.code and e.step only.
      return null;
  }
}

/// Format choice: WebP is the default; pass `format: PhotoFormat.avif` to opt in to AVIF.
Future<CompressedPhoto> compressForUpload(
  PhotoPressEngine engine,
  String path, {
  required bool backendTakesAvif,
}) async {
  final PhotoFormat format = backendTakesAvif
      ? PhotoFormat.avif
      : PhotoFormat.webp;
  final CompressedPhoto photo = await engine.compressPhoto(
    path,
    format: format,
  );
  // photo.image is `format` (see photo.format); photo.thumbnail is the same codec.
  // WebP can shrink the frame to fit 80 KB and can set photo.overSizeCap.
  if (photo.overSizeCap) {
    // Warning only: decide in the app.
  }
  return photo;
}

/// One engine per app: created on first use, freed when the owner (a provider) is disposed.
/// With Riverpod, call `ref.onDispose(holder.dispose)` where the holder is created.
class PhotoPressEngineHolder {
  Future<PhotoPressEngine>? _engine;

  Future<PhotoPressEngine> get engine => _engine ??= PhotoPressEngine.create();

  Future<void> dispose() async {
    final Future<PhotoPressEngine>? pending = _engine;
    _engine = null;
    if (pending != null) {
      (await pending).dispose();
    }
  }
}

/// A background task (for example Workmanager): its own isolate, its own engine.
/// The process-wide lock makes this call wait while another isolate compresses.
Future<bool> backgroundTask(String path) async {
  final PhotoPressEngine engine =
      await PhotoPressEngine.create(); // lazily, inside the task
  try {
    await engine.compressPhoto(path, format: PhotoFormat.webp);
    return true;
  } on PhotoPressException {
    return false;
  } finally {
    engine.dispose(); // at the end of the task
  }
}
