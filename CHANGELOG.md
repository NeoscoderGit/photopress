# Changelog

## 0.3.0

### Changed
- **BREAKING: Flutter package `compressPhoto` defaults to `PhotoFormat.webp`** (was AVIF). AVIF stays available per call (`format: PhotoFormat.avif`). WebP displays on every supported Android (7+) and iOS (13+) version; AVIF needs Android 12+ or iOS 16+ to display. The Rust engine's own default (CLI, server) is unchanged, still AVIF.

### Added
- iOS support for the Flutter package: minimum iOS 13.0. A Swift plugin (`PhotoPressPlugin`) answers the same `dev.photopress/platform_decode` channel as Android, decoding HEIC/HEIF, AVIF (iOS 16+) and RAW through ImageIO, bounded to the output frame size. A truncated HEIC gives `corruptImage` (ISO-BMFF completeness check; ImageIO itself can report a truncated file as complete).
- CocoaPods: real podspec metadata (BSD-3-Clause, Neoscoder, homepage), builds the Rust engine from source or downloads the signed prebuilt library, same as Android.

## 0.2.0

### Added
- Rust engine: native image input. JPEG, PNG, WebP, GIF, BMP, and TIFF are decoded by the engine with bounded peak RAM (JPEG 14 MB, WebP 16 MB, PNG 37 MB, GIF/BMP 36 MB, TIFF 38 MB on a 50 MP source). HEIC/HEIF, AVIF, and RAW are decoded by the Android platform (`ImageDecoder` with `setTargetSize` and software allocator): HEIC and RAW on Android 9 (API 28) and above, AVIF on Android 12 (API 31) and above. A format unsupported on the running OS returns `unsupportedFormat`.
- Flutter package: `PhotoPressErrorCode.unsupportedFormat` (engine code 13) for input formats that are unrecognised or unsupported on the running OS version. `PhotoPressEngine.supportedFormats()` returns the list of formats the current build and OS can decode.

### Fixed
- Flutter plugin: source builds for armeabi-v7a from pub.dev failed because the armv7 libaom toolchain setting lived in a dot-folder that pub.dev leaves out; prebuilt libraries were not affected.

## 0.1.0

### Changed
- Flutter package: `CompressedPhoto.avif` renamed `image` (it holds AVIF or WebP; see `format`).
- Flutter package: SDK range widened to Flutter >=3.44.0 and Dart >=3.12.0 <4.0.0, `meta ^1.15.0`.
- Flutter plugin: `plugin.gradle` uses the AGP variant API (`androidComponents.onVariants`), so it works on AGP 8.12 and 9.x; the library's AGP `buildscript` classpath is removed.
- Flutter plugin: cargo builds with the plugin's own NDK 27.2.12479018, not the app's `flutter.ndkVersion`.

### Added
- Flutter package: `PhotoFormat` (`avif`, `webp`), the `format` parameter of `compressPhoto` (default AVIF) and the `CompressedPhoto.format` field. The WebP output adds about 0.17 MB gzip per ABI to the native library.
- Flutter package: one photo at a time per process (a process-wide lock across engines and isolates), and background isolate support (one engine per isolate).
- Rust engine (`crate/`: domain, core, adapters): photo to AVIF fitted inside a 1920x1080 frame (aspect kept, no upscaling), at most 80 KB, plus a JPEG preview. Peak RAM at or below 100 MB. EXIF, XMP and GPS stripped. No network calls.
- Auto device tiers from total RAM (low at or below 2 GB, mid at or below 4 GB, high above 4 GB, unknown is low) choosing encoder speed 9/8/7, and a speed governor that steps faster when a photo takes more than 2 s.
- Flutter package `photopress` (Android): `PhotoPressEngine.create()`, `compressPhoto(path)` returning `CompressedPhoto` (avif, thumbnail, preview, width, height, speedUsed, elapsed, overSizeCap), sealed `PhotoPressException` with the engine error codes, example app with round-trip measurement. Pixel 6 numbers (synthetic photos, 20 round trips, from file ready to preview on screen): low-tier stand-in p50 1,566 / max 1,979 / mean 1,614 ms; auto p50 958 / max 1,137 / mean 968 ms; engine-plus-preview peak about 84 MB over the idle app; release APK arm64-v8a 24.9 MB. iOS not built yet (gated on a Mac).
