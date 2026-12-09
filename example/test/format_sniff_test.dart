import 'dart:typed_data';

import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:photopress/photopress.dart';
import 'package:photopress_example/format_sniff.dart';

Uint8List _bytes(List<int> b) => Uint8List.fromList(b);

Uint8List _prefix(List<int> sig, int length) {
  final List<int> out = List<int>.filled(length, 0x00);
  for (int i = 0; i < length && i < sig.length; i++) {
    out[i] = sig[i];
  }
  return Uint8List.fromList(out);
}

void main() {
  // ── fixture-based tests ───────────────────────────────────────────────────

  const Map<String, InputFormat> expected = <String, InputFormat>{
    'sample.jpg': InputFormat.jpeg,
    'sample.png': InputFormat.png,
    'sample.webp': InputFormat.webp,
    'sample.gif': InputFormat.gif,
    'sample.bmp': InputFormat.bmp,
    'sample.tiff': InputFormat.tiff,
    'sample.heic': InputFormat.heic,
    'rotated.heic': InputFormat.heic,
    'sample.avif': InputFormat.avif,
    'sample.dng': InputFormat.raw,
  };

  expected.forEach((String name, InputFormat format) {
    test('$name is ${format.name}', () async {
      expect(await sniffFile(File('assets/formats/$name')), format);
    });
  });

  test('junk is null', () {
    expect(sniffBytes(Uint8List.fromList(List<int>.filled(64, 0xAB))), isNull);
  });

  // ── sniffBytes edge cases ─────────────────────────────────────────────────

  test('empty bytes → null, no throw', () {
    expect(sniffBytes(Uint8List(0)), isNull);
  });

  group('no throw on truncated signature prefixes', () {
    // Each entry: description, full signature (enough to trigger detection).
    // Test every length 0..12.
    final Map<String, List<int>> sigs = <String, List<int>>{
      'jpeg': <int>[0xFF, 0xD8, 0xFF],
      'png': <int>[0x89, 0x50, 0x4E, 0x47],
      'gif': 'GIF8'.codeUnits,
      'bmp': 'BM'.codeUnits,
      'riff': 'RIFF'.codeUnits,
      'tiff-le': <int>[0x49, 0x49, 0x2A, 0x00],
      'tiff-be': <int>[0x4D, 0x4D, 0x00, 0x2A],
    };

    sigs.forEach((String name, List<int> sig) {
      for (int len = 0; len <= 12; len++) {
        test('$name length=$len', () {
          InputFormat? result;
          expect(
            () {
              result = sniffBytes(_prefix(sig, len));
            },
            returnsNormally,
          );
          // Coarse sanity: if the full sig fits we expect detection.
          if (len >= sig.length) {
            if (name == 'jpeg') expect(result, InputFormat.jpeg);
            if (name == 'png') expect(result, InputFormat.png);
            if (name == 'gif') expect(result, InputFormat.gif);
            if (name == 'bmp') expect(result, InputFormat.bmp);
            // riff without WEBP at +8 → null (not webp, not tiff)
            if (name == 'riff') expect(result, isNull);
            if (name == 'tiff-le' || name == 'tiff-be') {
              expect(
                result,
                anyOf(InputFormat.tiff, InputFormat.raw),
              );
            }
          }
        });
      }
    });
  });

  group('TIFF edge cases', () {
    test('4-byte LE header (no IFD offset) → tiff, no throw', () {
      expect(
        sniffBytes(_bytes(<int>[0x49, 0x49, 0x2A, 0x00])),
        InputFormat.tiff,
      );
    });

    test('7-byte LE header (partial IFD offset) → tiff, no throw', () {
      expect(
        sniffBytes(_bytes(<int>[0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00])),
        InputFormat.tiff,
      );
    });

    test('4-byte BE header (MM) → tiff, no throw', () {
      expect(
        sniffBytes(_bytes(<int>[0x4D, 0x4D, 0x00, 0x2A])),
        InputFormat.tiff,
      );
    });

    test('BE TIFF with IFD offset past buffer → tiff, no throw', () {
      // Header claims IFD at offset 0x0000_1000 but buffer is only 8 bytes.
      expect(
        sniffBytes(
          _bytes(<int>[0x4D, 0x4D, 0x00, 0x2A, 0x00, 0x00, 0x10, 0x00]),
        ),
        InputFormat.tiff,
      );
    });

    test('BE TIFF without DNGVersion tag → tiff', () {
      // IFD at offset 8, 1 entry, tag 0x0100 (ImageWidth), not DNGVersion.
      final List<int> data = <int>[
        0x4D, 0x4D, 0x00, 0x2A, // MM magic
        0x00, 0x00, 0x00, 0x08, // IFD offset = 8
        0x00, 0x01, // 1 entry
        0x01, 0x00, // tag 256 (ImageWidth)
        0x00, 0x03, // type SHORT
        0x00, 0x00, 0x00, 0x01, // count = 1
        0x01, 0x00, 0x00, 0x00, // value = 256
        0x00, 0x00, 0x00, 0x00, // next IFD offset = 0
      ];
      expect(sniffBytes(_bytes(data)), InputFormat.tiff);
    });
  });

  group('RIFF edge cases', () {
    test('RIFF....WAVE (not WebP) → null', () {
      final List<int> data = <int>[
        // RIFF
        0x52, 0x49, 0x46, 0x46,
        // size (little-endian, ignored by sniffer)
        0x24, 0x00, 0x00, 0x00,
        // WAVE (not WEBP)
        0x57, 0x41, 0x56, 0x45,
      ];
      expect(sniffBytes(_bytes(data)), isNull);
    });

    test('RIFF 11 bytes (truncated, no WEBP) → null, no throw', () {
      final List<int> data = <int>[
        0x52, 0x49, 0x46, 0x46,
        0x00, 0x00, 0x00, 0x00,
        0x57, 0x45, 0x42, // partial WEBP
      ];
      expect(() => sniffBytes(_bytes(data)), returnsNormally);
    });
  });

  group('ftyp box', () {
    Uint8List makeFtyp(String major, {List<String> compat = const <String>[]}) {
      final List<int> bytes = <int>[];
      // box size (big-endian): 8 (header) + 4 (major) + 4 (minor) + compat*4
      final int size = 16 + compat.length * 4;
      bytes.addAll(<int>[
        (size >> 24) & 0xFF,
        (size >> 16) & 0xFF,
        (size >> 8) & 0xFF,
        size & 0xFF,
      ]);
      bytes.addAll('ftyp'.codeUnits);
      bytes.addAll(major.padRight(4).codeUnits.take(4));
      bytes.addAll(<int>[0x00, 0x00, 0x00, 0x00]); // minor version
      for (final String c in compat) {
        bytes.addAll(c.padRight(4).codeUnits.take(4));
      }
      return Uint8List.fromList(bytes);
    }

    test('major brand avif → avif', () {
      expect(sniffBytes(makeFtyp('avif')), InputFormat.avif);
    });

    test('major brand avis → avif', () {
      expect(sniffBytes(makeFtyp('avis')), InputFormat.avif);
    });

    test('major brand heic → heic', () {
      expect(sniffBytes(makeFtyp('heic')), InputFormat.heic);
    });

    test('major brand mif1 → heic', () {
      expect(sniffBytes(makeFtyp('mif1')), InputFormat.heic);
    });

    test('major brand mif1 + compat avif → avif', () {
      expect(sniffBytes(makeFtyp('mif1', compat: <String>['avif'])), InputFormat.avif);
    });

    test('major brand mif1 + compat avis → avif', () {
      expect(sniffBytes(makeFtyp('mif1', compat: <String>['avis'])), InputFormat.avif);
    });

    test('major brand msf1 + compat avif → avif', () {
      expect(sniffBytes(makeFtyp('msf1', compat: <String>['avif'])), InputFormat.avif);
    });

    test('ftyp unknown brand → null', () {
      expect(sniffBytes(makeFtyp('mp42')), isNull);
    });

    test('ftyp truncated to 8 bytes (no brand) → null, no throw', () {
      // _at(b, 4, 'ftyp') needs b.length >= 8, b.length >= 12 is also checked
      final Uint8List b = Uint8List.fromList(<int>[
        0x00, 0x00, 0x00, 0x14,
        0x66, 0x74, 0x79, 0x70, // 'ftyp'
      ]);
      expect(() => sniffBytes(b), returnsNormally);
      expect(sniffBytes(b), isNull);
    });
  });

  test('bare BM (2 bytes) → bmp, no throw', () {
    expect(sniffBytes(_bytes('BM'.codeUnits)), InputFormat.bmp);
  });

  test('single byte 0x42 (B but not BM) → null', () {
    expect(sniffBytes(_bytes(<int>[0x42])), isNull);
  });
}
