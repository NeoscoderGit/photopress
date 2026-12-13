import 'dart:io' show Platform;

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibrary;
import 'package:meta/meta.dart';

import 'mapping.dart';
import 'platform_decode.dart';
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

  /// Returns the [ExternalLibrary] handle for iOS/macOS, where the CocoaPods
  /// framework name ('photopress') differs from frb's default stem. Returns
  /// null on other platforms so frb uses its own loader.
  static ExternalLibrary? _externalLibrary() {
    if (Platform.isIOS || Platform.isMacOS) {
      try {
        // CocoaPods: the Rust build is wrapped in photopress.framework.
        return ExternalLibrary.open('photopress.framework/photopress');
      } on Object {
        // fall through to the SwiftPM framework
      }
      try {
        // Swift Package Manager: prebuilt dynamic PhotoPressRust.xcframework.
        return ExternalLibrary.open('PhotoPressRust.framework/PhotoPressRust');
      } on Object {
        // Static pod linkage (-force_load): symbols are in the app binary.
        return ExternalLibrary.process(iKnowHowToUseIt: true);
      }
    }
    return null;
  }

  static Future<void> _initBridge() async {
    final Future<void> ready =
        _bridgeReady ??= RustLib.init(externalLibrary: _externalLibrary());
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

  /// Input formats this device can read: the Rust decoders (JPEG, PNG, WebP, GIF, BMP, TIFF)
  /// plus, on Android, the platform decoder's (HEIC and RAW on API 28+, AVIF on API 31+; none
  /// of them below 28) and, on iOS, ImageIO's (HEIC and RAW, AVIF on iOS 16+). Static: it
  /// needs no engine. Loads the native library on first use.
  static Future<List<InputFormat>> supportedFormats() async {
    await _initBridge();
    final List<gen.InputFormatDto> rust = await gen.supportedFormats();
    return mergeFormats(rust.map(mapInputFormat), await platformFormats());
  }

  /// Compresses the photo at [path] to [format] off the UI isolate. Any format in
  /// [supportedFormats] works (not only JPEG); a format this device cannot read fails with
  /// [PhotoPressErrorCode.unsupportedFormat]. Rust decodes first; on Android a file it cannot
  /// read (HEIC, AVIF, RAW) goes to the platform decoder, which shrinks it to the output frame.
  ///
  /// The default output is WebP. Pass `format: PhotoFormat.avif` to opt in to AVIF.
  ///
  /// At most one photo is compressed per app process: a second call anywhere in the process
  /// (same engine, another engine, another isolate) waits for the first, then completes.
  /// Throws [PhotoPressException] on failure.
  Future<CompressedPhoto> compressPhoto(
    String path, {
    PhotoFormat format = PhotoFormat.webp,
  }) async {
    _checkAlive();
    return compressWithPlatformFallback(
      path: path,
      viaRust: () =>
          _guard(_inner.compressPhoto(path: path, format: formatToDto(format))),
      viaPixels: (DecodedPixels p) => _guard(
        _inner.compressPixels(
          rgba: p.rgba,
          width: p.width,
          height: p.height,
          stride: p.stride,
          format: formatToDto(format),
        ),
      ),
    );
  }

  Future<CompressedPhoto> _guard(Future<gen.CompressedPhotoDto> call) async {
    try {
      return mapPhoto(await call);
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
