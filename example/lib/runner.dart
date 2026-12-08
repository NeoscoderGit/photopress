import 'dart:io';

import 'package:path_provider/path_provider.dart';
import 'package:photopress/photopress.dart';

import 'stats.dart';

/// One measured photo.
final class RunResult {
  const RunResult({
    required this.index,
    required this.file,
    required this.roundTripMs,
    required this.photo,
  });

  final int index;
  final String file;
  final int roundTripMs;
  final CompressedPhoto photo;
}

/// Machine-readable logcat lines: file names only, no paths, no GPS.
abstract final class RunLog {
  static String run(RunResult r) =>
      'PHOTOPRESS_RUN i=${r.index} file=${r.file} rt_ms=${r.roundTripMs} '
      'engine_ms=${r.photo.elapsed.inMilliseconds} speed=${r.photo.speedUsed} '
      'total_bytes=${r.photo.totalBytes} format=${r.photo.format.name} '
      'size=${r.photo.width}x${r.photo.height} '
      'over_cap=${r.photo.overSizeCap ? 1 : 0}';

  static String summary(Stats s, DeviceTier tier, PhotoFormat format) =>
      'PHOTOPRESS_SUMMARY n=${s.count} p50=${s.p50} p90=${s.p90} max=${s.max} '
      'mean=${s.mean.round()} tier=${tier.name} format=${format.name}';

  static void emit(String line) {
    // ignore: avoid_print
    print(line); // Reaches logcat (tag flutter) in release builds too.
  }
}

/// The JPEGs in the app's external files dir `photos/` (adb push target), sorted by name.
Future<List<File>> batchPhotos() async {
  final Directory? base = await getExternalStorageDirectory();
  if (base == null) {
    return <File>[];
  }
  final Directory dir = Directory('${base.path}/photos');
  if (!dir.existsSync()) {
    dir.createSync(recursive: true);
  }
  final List<File> files = dir.listSync().whereType<File>().where((File f) {
    final String name = f.path.toLowerCase();
    return name.endsWith('.jpg') || name.endsWith('.jpeg');
  }).toList()..sort((File a, File b) => a.path.compareTo(b.path));
  return files;
}

String fileName(File f) => f.uri.pathSegments.last;
