import 'package:flutter_test/flutter_test.dart';
import 'package:photopress_example/stats.dart';

void main() {
  test('nearest-rank percentiles, max and mean', () {
    final Stats s = Stats.of(<int>[for (int i = 1; i <= 20; i++) i * 100]);
    expect(s.count, 20);
    expect(s.p50, 1000);
    expect(s.p90, 1800);
    expect(s.max, 2000);
    expect(s.mean, 1050);
  });

  test('single sample', () {
    final Stats s = Stats.of(<int>[42]);
    expect((s.p50, s.p90, s.max, s.mean), (42, 42, 42, 42.0));
  });
}
