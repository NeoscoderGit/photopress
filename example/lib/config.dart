import 'package:photopress/photopress.dart';

/// Build-time switches (`--dart-define`), used by the Pixel 6 measurement run.
abstract final class Config {
  /// Batch size started on launch; 0 means off.
  static const int autorun = int.fromEnvironment('PHOTOPRESS_AUTORUN');

  /// `auto`, `low`, `mid` or `high`; anything but `auto` forces the tier (testing only).
  static const String tier = String.fromEnvironment(
    'PHOTOPRESS_TIER',
    defaultValue: 'auto',
  );

  /// Hex CPU mask such as `0f`; empty means no pinning.
  static const String cpuMask = String.fromEnvironment('PHOTOPRESS_CPU_MASK');

  /// Output format of the measurement run and the UI default: `webp` (default) or `avif`.
  static const String format = String.fromEnvironment(
    'PHOTOPRESS_FORMAT',
    defaultValue: 'webp',
  );

  /// [format] as the package enum; anything but `avif` is WebP.
  static PhotoFormat get photoFormat =>
      format == 'avif' ? PhotoFormat.avif : PhotoFormat.webp;

  /// Run count of the manual batch button.
  static const int defaultBatch = 20;
}
