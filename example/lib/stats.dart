/// Round-trip summary over a list of milliseconds.
final class Stats {
  const Stats({
    required this.count,
    required this.p50,
    required this.p90,
    required this.max,
    required this.mean,
  });

  /// Nearest-rank percentiles; [samples] must not be empty.
  factory Stats.of(List<int> samples) {
    if (samples.isEmpty) {
      throw ArgumentError.value(samples, 'samples', 'must not be empty');
    }
    final List<int> sorted = List<int>.of(samples)..sort();
    int rank(double p) {
      final int index = (p * sorted.length).ceil() - 1;
      return sorted[index < 0 ? 0 : index];
    }

    final int total = sorted.fold(0, (int sum, int v) => sum + v);
    return Stats(
      count: sorted.length,
      p50: rank(0.5),
      p90: rank(0.9),
      max: sorted.last,
      mean: total / sorted.length,
    );
  }

  final int count;
  final int p50;
  final int p90;
  final int max;
  final double mean;
}
