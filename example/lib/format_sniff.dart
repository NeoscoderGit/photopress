import 'dart:io';
import 'dart:typed_data';

import 'package:photopress/photopress.dart';

/// Detects the input format from the file's leading bytes (never the extension), or null when
/// it is none of the formats the package knows. The engine does not expose its own detection.
Future<InputFormat?> sniffFile(File file) async {
  final RandomAccessFile raf = await file.open();
  try {
    return sniffBytes(await raf.read(65536));
  } finally {
    await raf.close();
  }
}

/// [sniffFile] on bytes already in memory. Never throws regardless of input.
InputFormat? sniffBytes(Uint8List b) {
  try {
    return _sniffBytesUnsafe(b);
  } on Object {
    return null;
  }
}

InputFormat? _sniffBytesUnsafe(Uint8List b) {
  if (_starts(b, <int>[0xFF, 0xD8, 0xFF])) {
    return InputFormat.jpeg;
  }
  if (_starts(b, <int>[0x89, 0x50, 0x4E, 0x47])) {
    return InputFormat.png;
  }
  if (_starts(b, 'GIF8'.codeUnits)) {
    return InputFormat.gif;
  }
  if (_starts(b, 'BM'.codeUnits)) {
    return InputFormat.bmp;
  }
  if (_starts(b, 'RIFF'.codeUnits) && _at(b, 8, 'WEBP'.codeUnits)) {
    return InputFormat.webp;
  }
  if (_at(b, 4, 'ftyp'.codeUnits) && b.length >= 12) {
    final String brand = String.fromCharCodes(b.sublist(8, 12));
    if (brand == 'avif' || brand == 'avis') {
      return InputFormat.avif;
    }
    if (const <String>{
      'heic',
      'heix',
      'hevc',
      'hevx',
      'heim',
      'heis',
      'mif1',
      'msf1',
    }.contains(brand)) {
      // For mif1/msf1 (generic HEIF container), scan compatible brands: if
      // avif/avis is listed the file is actually AVIF.
      if ((brand == 'mif1' || brand == 'msf1') && b.length >= 20) {
        final int boxSize =
            ByteData.sublistView(b).getUint32(0, Endian.big);
        // boxSize == 0 means "extends to EOF"; treat the buffer as the box.
        final int boxEnd =
            (boxSize >= 16 && boxSize <= b.length) ? boxSize : b.length;
        for (int off = 16; off + 4 <= boxEnd; off += 4) {
          final String compat = String.fromCharCodes(b.sublist(off, off + 4));
          if (compat == 'avif' || compat == 'avis') {
            return InputFormat.avif;
          }
        }
      }
      return InputFormat.heic;
    }
    return null;
  }
  return _tiffKind(b);
}

bool _starts(Uint8List b, List<int> magic) => _at(b, 0, magic);

bool _at(Uint8List b, int offset, List<int> magic) {
  if (b.length < offset + magic.length) {
    return false;
  }
  for (int i = 0; i < magic.length; i++) {
    if (b[offset + i] != magic[i]) {
      return false;
    }
  }
  return true;
}

/// TIFF, or RAW when IFD 0 carries DNGVersion (tag 50706). Other vendor RAW is not sniffed.
InputFormat? _tiffKind(Uint8List b) {
  final bool little = _starts(b, <int>[0x49, 0x49, 0x2A, 0x00]);
  final bool big = _starts(b, <int>[0x4D, 0x4D, 0x00, 0x2A]);
  if (!little && !big) {
    return null;
  }
  // Need at least 8 bytes to read the IFD offset stored at bytes 4-7.
  if (b.length < 8) {
    return InputFormat.tiff;
  }
  final ByteData d = ByteData.sublistView(b);
  final Endian e = little ? Endian.little : Endian.big;
  final int ifd = d.getUint32(4, e);
  if (ifd + 2 <= b.length) {
    final int n = d.getUint16(ifd, e);
    for (int i = 0; i < n && ifd + 2 + (i + 1) * 12 <= b.length; i++) {
      if (d.getUint16(ifd + 2 + i * 12, e) == 50706) {
        return InputFormat.raw;
      }
    }
  }
  return InputFormat.tiff;
}
