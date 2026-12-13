import CoreGraphics
import Flutter
import Foundation
import ImageIO
import UniformTypeIdentifiers
#if canImport(MobileCoreServices)
import MobileCoreServices
#endif

/// Platform decode route (add-ios-support 4.1): formats the Rust decoders do not read (HEIC, AVIF,
/// vendor RAW) go through ImageIO, already shrunk to the output frame, and come back as RGBA rows
/// for the Rust pixel-buffer entry point. Same channel, methods, result keys and error codes as the
/// Android class `PhotoPressPlugin`.
public final class PhotoPressPlugin: NSObject, FlutterPlugin {
  static let channelName: String = "dev.photopress/platform_decode"
  /// Output frame (long x short edge); the engine never upscales.
  static let frameLong: Int = 1920
  static let frameShort: Int = 1080

  /// Serial background queue: decodes run off the main thread, one at a time.
  private let queue: DispatchQueue = DispatchQueue(
    label: "dev.photopress.platform_decode", qos: .userInitiated)

  public static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(
      name: channelName, binaryMessenger: registrar.messenger())
    let instance = PhotoPressPlugin()
    registrar.addMethodCallDelegate(instance, channel: channel)
  }

  public func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    switch call.method {
    case "supportedFormats":
      queue.async {
        let names: [String] = PhotoPressPlugin.supportedFormats()
        DispatchQueue.main.async { result(names) }
      }
    case "decode":
      let args: [String: Any]? = call.arguments as? [String: Any]
      let path: String = (args?["path"] as? String) ?? ""
      queue.async {
        let outcome: Result<[String: Any], DecodeFailure> = PhotoPressPlugin.decode(path: path)
        DispatchQueue.main.async {
          switch outcome {
          case .success(let map):
            result(map)
          case .failure(let failure):
            result(FlutterError(code: failure.code, message: failure.message, details: nil))
          }
        }
      }
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  // MARK: formats

  /// Formats the platform route adds, from the type identifiers ImageIO reads on this OS (AVIF
  /// appears on iOS 16+, HEIC and RAW before).
  static func supportedFormats() -> [String] {
    let ids: [String] = (CGImageSourceCopyTypeIdentifiers() as? [String]) ?? []
    var out: [String] = []
    if ids.contains(where: { $0 == "public.heic" || $0 == "public.heif" }) {
      out.append("heic")
    }
    if ids.contains("public.avif") {
      out.append("avif")
    }
    if ids.contains(where: isRawType) {
      out.append("raw")
    }
    return out
  }

  private static func isRawType(_ identifier: String) -> Bool {
    if #available(iOS 14.0, *) {
      if let type = UTType(identifier) {
        return type.conforms(to: .rawImage)
      }
      return false
    }
    #if canImport(MobileCoreServices)
    return UTTypeConformsTo(identifier as CFString, "public.camera-raw-image" as CFString)
    #else
    return identifier == "public.camera-raw-image"
    #endif
  }

  // MARK: decode

  struct DecodeFailure: Error {
    let code: String
    let message: String
  }

  /// Structural completeness check for ISO-BMFF files (HEIC/HEIF/AVIF): ImageIO's status and
  /// thumbnail APIs can both report a truncated file as complete (the HEVC decoder only logs a
  /// warning), so a partial photo must be caught before it reaches ImageIO. Walks only the
  /// top-level box headers (8 or 16 bytes each) via a FileHandle; never loads the file into
  /// memory. Returns nil when the file is not ISO-BMFF (bytes 4..<8 != "ftyp") or is structurally
  /// sound; returns the failure to report otherwise.
  /// Big-endian unsigned integer from `bytes` (no alignment assumptions).
  private static func bigEndian(_ bytes: Data) -> UInt64 {
    return bytes.reduce(UInt64(0)) { ($0 << 8) | UInt64($1) }
  }

  /// Reads up to `count` bytes at `offset`; nil on an I/O error. Uses the throwing API where
  /// available (the legacy one raises Objective-C exceptions Swift cannot catch).
  private static func readBytes(_ handle: FileHandle, at offset: UInt64, count: Int) -> Data? {
    if #available(iOS 13.4, *) {
      do {
        try handle.seek(toOffset: offset)
        return try handle.read(upToCount: count) ?? Data()
      } catch {
        return nil
      }
    }
    handle.seek(toFileOffset: offset)
    return handle.readData(ofLength: count)
  }

  private static func isoBMFFCompletenessFailure(path: String) -> DecodeFailure? {
    guard let handle = FileHandle(forReadingAtPath: path) else {
      return DecodeFailure(code: "io", message: "cannot read file")
    }
    defer { handle.closeFile() }
    guard let header: Data = readBytes(handle, at: 0, count: 8) else {
      return DecodeFailure(code: "io", message: "cannot read file")
    }
    guard header.count == 8, String(bytes: header.subdata(in: 4..<8), encoding: .ascii) == "ftyp" else {
      return nil
    }
    guard
      let attributes = try? FileManager.default.attributesOfItem(atPath: path),
      let fileSize = (attributes[.size] as? NSNumber)?.uint64Value
    else {
      return DecodeFailure(code: "io", message: "cannot read file")
    }
    let corrupt = DecodeFailure(code: "corrupt", message: "the image could not be decoded")
    var offset: UInt64 = 0
    var sawMdat: Bool = false
    while offset < fileSize {
      let remaining: UInt64 = fileSize - offset
      if remaining < 8 {
        return corrupt
      }
      guard let boxHeader: Data = readBytes(handle, at: offset, count: 8) else {
        return DecodeFailure(code: "io", message: "cannot read file")
      }
      if boxHeader.count < 8 {
        return corrupt
      }
      let size32: UInt64 = bigEndian(boxHeader.prefix(4))
      let boxType: String = String(bytes: boxHeader.subdata(in: 4..<8), encoding: .ascii) ?? ""
      var boxSize: UInt64
      var headerSize: UInt64 = 8
      var endsAtEOF: Bool = false
      if size32 == 1 {
        if remaining < 16 {
          return corrupt
        }
        guard let largeSizeData: Data = readBytes(handle, at: offset + 8, count: 8) else {
          return DecodeFailure(code: "io", message: "cannot read file")
        }
        if largeSizeData.count < 8 {
          return corrupt
        }
        boxSize = bigEndian(largeSizeData)
        headerSize = 16
      } else if size32 == 0 {
        boxSize = remaining
        endsAtEOF = true
      } else {
        boxSize = size32
      }
      // remaining = fileSize - offset, so this cannot overflow (Swift traps on overflow).
      if boxSize < headerSize || boxSize > remaining {
        return corrupt
      }
      if boxType == "mdat" {
        sawMdat = true
      }
      if endsAtEOF {
        break
      }
      offset += boxSize
    }
    if !sawMdat {
      return corrupt
    }
    return nil
  }

  /// Target size: fit inside the frame, portrait aware, aspect kept, never above the source.
  /// Returns the long edge of the target; orientation does not change it.
  static func fitLongEdge(width: Int, height: Int) -> Int {
    let longEdge: Int = max(width, height)
    let shortEdge: Int = max(1, min(width, height))
    let scale: Double = min(
      1.0, min(Double(frameLong) / Double(longEdge), Double(frameShort) / Double(shortEdge)))
    if scale >= 1.0 {
      return longEdge
    }
    return max(1, Int((Double(longEdge) * scale).rounded()))
  }

  /// One target-size thumbnail (upright, never the full raster), then one RGBA buffer with alpha
  /// composited over white, like the Rust decoders.
  static func decode(path: String) -> Result<[String: Any], DecodeFailure> {
    if path.isEmpty {
      return .failure(DecodeFailure(code: "io", message: "empty path"))
    }
    var isDirectory: ObjCBool = false
    if !FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
      || isDirectory.boolValue || !FileManager.default.isReadableFile(atPath: path)
    {
      return .failure(DecodeFailure(code: "io", message: "cannot read file"))
    }
    if let failure = isoBMFFCompletenessFailure(path: path) {
      return .failure(failure)
    }
    return autoreleasepool { () -> Result<[String: Any], DecodeFailure> in
      let url: CFURL = URL(fileURLWithPath: path) as CFURL
      let sourceOptions: CFDictionary = [kCGImageSourceShouldCache: false] as CFDictionary
      guard let source = CGImageSourceCreateWithURL(url, sourceOptions) else {
        return .failure(DecodeFailure(code: "io", message: "cannot read file"))
      }
      guard CGImageSourceGetType(source) != nil else {
        return .failure(
          DecodeFailure(code: "unsupported", message: "the platform has no decoder for this file"))
      }
      let corrupt = DecodeFailure(code: "corrupt", message: "the image could not be decoded")
      guard CGImageSourceGetCount(source) > 0,
        let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
        let srcW = (props[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue,
        let srcH = (props[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue,
        srcW > 0, srcH > 0
      else {
        return .failure(corrupt)
      }
      let thumbOptions: CFDictionary =
        [
          kCGImageSourceCreateThumbnailFromImageAlways: true,
          kCGImageSourceCreateThumbnailWithTransform: true,
          kCGImageSourceShouldCacheImmediately: true,
          kCGImageSourceThumbnailMaxPixelSize: fitLongEdge(width: srcW, height: srcH),
        ] as CFDictionary
      guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbOptions) else {
        return .failure(corrupt)
      }
      let width: Int = image.width
      let height: Int = image.height
      let stride: Int = width * 4
      if width <= 0 || height <= 0 {
        return .failure(corrupt)
      }
      var rgba: Data = Data(count: stride * height)
      let drawn: Bool = rgba.withUnsafeMutableBytes { (buffer: UnsafeMutableRawBufferPointer) -> Bool in
        guard let base = buffer.baseAddress,
          let space = CGColorSpace(name: CGColorSpace.sRGB),
          let context = CGContext(
            data: base, width: width, height: height, bitsPerComponent: 8,
            bytesPerRow: stride, space: space,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else {
          return false
        }
        let rect = CGRect(x: 0, y: 0, width: width, height: height)
        context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        context.fill(rect)
        context.interpolationQuality = .high
        context.draw(image, in: rect)
        return true
      }
      if !drawn {
        return .failure(corrupt)
      }
      let map: [String: Any] = [
        "rgba": FlutterStandardTypedData(bytes: rgba),
        "width": width,
        "height": height,
        "stride": stride,
      ]
      return .success(map)
    }
  }
}
