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

  /// Output format of the measurement run and the UI default: `avif` (default) or `webp`.
  static const String format = String.fromEnvironment(
    'PHOTOPRESS_FORMAT',
    defaultValue: 'avif',
  );

  /// [format] as the package enum; anything but `webp` is AVIF.
  static PhotoFormat get photoFormat =>
      format == 'webp' ? PhotoFormat.webp : PhotoFormat.avif;

  /// Run count of the manual batch button.
  static const int defaultBatch = 20;
}
