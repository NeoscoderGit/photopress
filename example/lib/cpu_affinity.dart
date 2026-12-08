import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';

typedef _SetAffinityNative =
    Int32 Function(Int32 tid, Size cpuSetSize, Pointer<Uint8> mask);
typedef _SetAffinity =
    int Function(int tid, int cpuSetSize, Pointer<Uint8> mask);

/// Pins every thread of this process to the CPUs in a hex mask (libc `sched_setaffinity`, found in the process).
/// Stands in for a low-end phone on the Pixel 6 little cores. Android and Linux only.
abstract final class CpuAffinity {
  static const int _cpuSetBytes = 128; // cpu_set_t: 1024 bits

  /// Pins all threads now; returns how many succeeded. Call again later to cover new threads.
  static int pinAll(String hexMask) {
    final List<int> bits = _maskBytes(hexMask);
    final _SetAffinity setAffinity = DynamicLibrary.process()
        .lookupFunction<_SetAffinityNative, _SetAffinity>('sched_setaffinity');
    final Pointer<Uint8> mask = calloc<Uint8>(_cpuSetBytes);
    try {
      for (int i = 0; i < bits.length; i++) {
        mask[i] = bits[i];
      }
      int pinned = 0;
      for (final FileSystemEntity entry in Directory(
        '/proc/self/task',
      ).listSync()) {
        final int? tid = int.tryParse(
          entry.uri.pathSegments.lastWhere((String s) => s.isNotEmpty),
        );
        if (tid != null && setAffinity(tid, _cpuSetBytes, mask) == 0) {
          pinned++;
        }
      }
      return pinned;
    } finally {
      calloc.free(mask);
    }
  }

  /// Little-endian bytes of a hex mask: `0f` is CPUs 0..3, `f0` is CPUs 4..7.
  static List<int> _maskBytes(String hexMask) {
    final String hex = hexMask.length.isOdd ? '0$hexMask' : hexMask;
    final List<int> bytes = <int>[];
    for (int i = hex.length; i > 0; i -= 2) {
      bytes.add(int.parse(hex.substring(i - 2, i), radix: 16));
    }
    if (bytes.length > _cpuSetBytes) {
      throw ArgumentError.value(hexMask, 'hexMask', 'mask too long');
    }
    return bytes;
  }
}
