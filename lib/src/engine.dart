import 'package:meta/meta.dart';

import 'mapping.dart';
import 'rust/api.dart' as gen;
import 'rust/frb_generated.dart';
import 'types.dart';

/// One engine per app run: tier detected once, speed governor kept, one photo at a time.
final class PhotoPressEngine {
  PhotoPressEngine._(this._inner, this.tier);

  final gen.PhotoPressEngine _inner;

  /// Tier the engine runs at.
  final DeviceTier tier;

  static Future<void>? _bridgeReady;

  static Future<void> _initBridge() async {
    final Future<void> ready = _bridgeReady ??= RustLib.init();
    try {
      await ready;
    } on Object {
      // Do not cache a failed load: a later call may retry.
      _bridgeReady = null;
      throw const EngineFailure(
        code: PhotoPressErrorCode.ioError,
        number: 0,
        step: 'load',
        message: 'Could not load the native library',
      );
    }
  }

  bool _disposed = false;

  void _checkAlive() {
    if (_disposed) {
      throw const EngineFailure(
        code: PhotoPressErrorCode.invalidArgument,
        number: 0,
        step: 'disposed',
        message: 'The engine was disposed',
      );
    }
  }

  /// Detects the tier from total RAM (unknown is low). Loads the native library on first use.
  static Future<PhotoPressEngine> create() async {
    await _initBridge();
    try {
      final gen.PhotoPressEngine inner = await gen.PhotoPressEngine.create();
      return PhotoPressEngine._(inner, mapTier(await inner.tier()));
    } on gen.EngineFailure catch (e) {
      throw mapFailure(e);
    }
  }

  /// Testing only: forces the tier (the speed governor stays on). Apps use [create].
  @visibleForTesting
  static Future<PhotoPressEngine> createForTier(DeviceTier tier) async {
    await _initBridge();
    try {
      final gen.PhotoPressEngine inner =
          await gen.PhotoPressEngine.createForTier(tier: tierToDto(tier));
      return PhotoPressEngine._(inner, mapTier(await inner.tier()));
    } on gen.EngineFailure catch (e) {
      throw mapFailure(e);
    }
  }

  /// Compresses the JPEG at [path] to [format] off the UI isolate.
  ///
  /// At most one photo is compressed per app process: a second call anywhere in the process
  /// (same engine, another engine, another isolate) waits for the first, then completes.
  /// Throws [PhotoPressException] on failure.
  Future<CompressedPhoto> compressPhoto(
    String path, {
    PhotoFormat format = PhotoFormat.avif,
  }) async {
    _checkAlive();
    try {
      return mapPhoto(
        await _inner.compressPhoto(path: path, format: formatToDto(format)),
      );
    } on gen.EngineFailure catch (e) {
      throw mapFailure(e);
    }
  }

  /// Frees the native engine. Calls afterwards throw [EngineFailure] (step `disposed`).
  void dispose() {
    if (_disposed) {
      return;
    }
    _disposed = true;
    _inner.dispose();
  }
}
