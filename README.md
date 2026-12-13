# PhotoPress

[![pub package](https://img.shields.io/pub/v/photopress.svg)](https://pub.dev/packages/photopress) [![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](https://github.com/NeoscoderGit/photopress/blob/main/LICENSE)

On-device photo compression for Flutter apps. Any phone photo becomes a WebP (or AVIF) of at most 80 KB, on the phone, with no network calls.

Platforms: Android and iOS (13+).

## What is it?

PhotoPress compresses a phone photo on the device. The result is a WebP or AVIF fitted inside a 1920x1080 frame (aspect kept, no upscaling), at most 80 KB including the thumbnail, plus a JPEG preview for the UI.

- EXIF, XMP and GPS are stripped from all outputs.
- The engine makes no network calls.
- The device tier (Low, Mid, High) is picked from total RAM. A speed governor steps the encoder faster when a photo takes more than 2 s.
- The engine is written in Rust. The Flutter package `photopress` wraps it with `flutter_rust_bridge`.

Photos can then be signed, hash-chained and packed into sync packs that trickle to a Node.js server. That part is available through the CLI, the Node addon and the server today. It is not in the Flutter package yet (planned).

## How it works

![Photo flow: a JPEG path goes through the process lock, decode, fit into 1920x1080, EXIF rotation, an AVIF or WebP encoder with an 80,000 byte cap, and a JPEG preview, then returns to the app.](https://raw.githubusercontent.com/NeoscoderGit/photopress/v0.3.0/doc/diagrams/photo-flow.png)

One `compressPhoto` call: one photo at a time per app process, decode with bounded memory, fit into 1920x1080 without upscaling, strip metadata, encode under the 80,000 byte cap (thumbnail included), then build the JPEG preview. AVIF times feed the speed governor; WebP times do not.

![Inside the package: your app calls the Dart API, which calls generated flutter_rust_bridge code, the photopress-flutter Rust binding, photopress-core and photopress-adapters, which wrap libavif, libwebp, mozjpeg, fast_image_resize and jpeg-encoder.](https://raw.githubusercontent.com/NeoscoderGit/photopress/v0.3.0/doc/diagrams/package-layers.png)

The Dart API calls Rust through `flutter_rust_bridge`. The core holds the pipeline; adapters wrap the codec libraries. cargokit downloads a signed prebuilt library per ABI from the GitHub mirror when available (verified by public key), falling back to compiling from source.

![App lifecycle: create one engine at start, then for each photo capture, compress, show the preview, store or upload, and delete the original only after the server confirms; errors raise PhotoPressException; dispose at exit.](https://raw.githubusercontent.com/NeoscoderGit/photopress/v0.3.0/doc/diagrams/app-lifecycle.png)

Create one engine per run, compress each photo, store or upload the result, and delete the original only after the server confirms it is stored. Errors arrive as `PhotoPressException`; a background isolate creates its own engine.

## Why?

Field apps take photos on 2 GB RAM phones and upload them over weak 2G networks. A 5 MB photo does not survive that. The product budget for the whole round trip (photo file ready to preview on screen) on a low-end phone is 3.5 s at most, about 2.5 s on average.

Measured on a Pixel 6, synthetic photos (+-30%), 20 round trips, release build:

| run | p50 | max |
|---|---|---|
| Low-tier stand-in (little cores only, one busy) | 1,566 ms | 1,979 ms |
| Auto (all cores, detected High) | 958 ms | 1,137 ms |

More in [Performance](#performance).

## What's new

From [CHANGELOG.md](https://github.com/NeoscoderGit/photopress/blob/v0.3.0/CHANGELOG.md), `0.3.0`:

- **BREAKING:** `compressPhoto` now defaults to `PhotoFormat.webp` (was AVIF); AVIF stays available per call.
- iOS support (min iOS 13): ImageIO platform decode (HEIC/HEIF, AVIF on iOS 16+, RAW), iOS device tiers (`sysctl hw.memsize`), CocoaPods and Swift Package Manager (prebuilt `PhotoPressRust.xcframework`). A truncated HEIC gives `corruptImage`.
- Verified on the iOS simulator (28/28 integration tests, CocoaPods and SwiftPM); physical iPhone timing and memory not yet measured on a physical iPhone.

Earlier (0.2.0):

- Rust engine: native image input. JPEG, PNG, WebP, GIF, BMP, and TIFF decoded by the engine; HEIC/HEIF, AVIF, and RAW via the Android platform decoder (Android 9+/12+). Peak RAM at or below 100 MB per format.
- Flutter package: `PhotoPressErrorCode.unsupportedFormat` and `PhotoPressEngine.supportedFormats()`.
- Fixed: source builds for armeabi-v7a from pub.dev (dot-folder issue). Prebuilt libraries were not affected.

Earlier still (0.1.0):
- Flutter package `photopress` (Android): `PhotoPressEngine.create()`, `compressPhoto(path, {format})` (AVIF or WebP), `CompressedPhoto`, sealed `PhotoPressException`, and an example app with round-trip measurement.
- Auto device tiers from RAM and a speed governor.
- Sync packs, signed confirmation, `photopress-cli`, the `photopress-napi` addon and the Node.js ingest server.

## Features and platform support

| platform | status | details |
|---|---|---|
| Android | Ready | minSdk 24, compileSdk 36, ABIs arm64-v8a, armeabi-v7a, x86_64 (emulator only) |
| iOS | Ready | deployment target 13.0, CocoaPods or Swift Package Manager |

Input formats: JPEG, PNG, WebP, GIF, BMP, and TIFF decoded by the Rust engine on both platforms. HEIC/HEIF and RAW: Android 9 (API 28) and above via `ImageDecoder`, iOS 13+ via ImageIO. AVIF: Android 12 (API 31) and above via `ImageDecoder`, iOS 16+ via ImageIO. Unsupported formats and OS versions give `unsupportedFormat`. Source size is never a reason to reject a photo.

## Requirements on the build machine

Release builds download signed prebuilt libraries (arm64-v8a, armeabi-v7a, x86_64) from the GitHub mirror when available, verified against the embedded public key. If the prebuilt library is unavailable, the build falls back to compiling the Rust engine from source (then `rustup`, `cmake`, `nasm`, and the NDK are required). With `rustup` on the machine the build always compiles from source unless `cargokit_options.yaml` in the app root sets `use_precompiled_binaries: true`.

For source builds, your CI and your developers need:

| tool | version | note |
|---|---|---|
| Flutter / Dart | >=3.44.0 / >=3.12.0 <4.0.0 | tested on 3.44.9 and 3.50.2 |
| rustup | any recent | cargokit installs the pinned Rust toolchain (1.98.1) and the Android targets itself through `rustup`. It does not install rustup. |
| Android NDK | 27.2.12479018 | set as `ndkVersion` in the package |
| cmake and nasm | any recent | libaom is built from source |

For iOS: Xcode (deployment target 13.0). Signed prebuilt Apple libraries let a build machine skip Rust entirely, same as Android; a source build needs `rustup`, cmake and nasm as above. Either CocoaPods (cargokit source build or prebuilt) or Swift Package Manager (prebuilt `PhotoPressRust.xcframework` only) works.

The first build is slow because libaom is compiled for each ABI. Later builds are cached. On a low-RAM machine, limit parallel jobs:
```
export CARGO_BUILD_JOBS=2
```

## Usage

### 1. Add the dependency

```
flutter pub add photopress
```


### 2. Set minSdk 24

In `android/app/build.gradle` or `android/app/build.gradle.kts`:
```kotlin
android {
    defaultConfig {
        minSdk = 24  // Groovy: minSdkVersion 24
    }
}
```

### 3. Create one engine at startup

Create one engine for the app. It detects the tier once from total RAM (unknown is Low) and keeps the speed governor. The first call loads the native library.
```dart
import 'package:photopress/photopress.dart';

final PhotoPressEngine engine = await PhotoPressEngine.create();
// engine.tier is DeviceTier.low, mid or high.
```

### 4. Compress a photo and show the preview

Pass the path of a JPEG file (from the camera or a picker). Work runs off the UI isolate.
```dart
import 'dart:typed_data';
import 'package:flutter/widgets.dart';
import 'package:photopress/photopress.dart';

Future<Widget?> compressAndPreview(PhotoPressEngine engine, String path) async {
  try {
    final CompressedPhoto photo = await engine.compressPhoto(path);
    // photo.totalBytes (image + thumbnail): normally at most 80,000 bytes, fitted inside 1920x1080.
    final Uint8List preview = photo.preview;
    return Image.memory(preview);
  } on PhotoPressException catch (e) {
    return handle(e);
  }
}
```
Store `photo.image` (and `photo.thumbnail`) yourself. WebP is the default; pass `format: PhotoFormat.avif` for a backend that takes AVIF. Do not delete the original photo before the server confirms the data is stored.

### 5. Handle errors

`PhotoPressException` is sealed. Switch on `e.code`:
```dart
Widget? handle(PhotoPressException e) {
  switch (e.code) {
    case PhotoPressErrorCode.corruptImage:
    case PhotoPressErrorCode.ioError:
      // Ask for another photo.
      return null;
    default:
      // Log e.code and e.step only.
      return null;
  }
}
```

### 6. Dispose

```dart
engine.dispose();  // later calls throw EngineFailure (step "disposed")
```

Rules:
- One photo at a time per engine. A second call waits for the first.
- Supported input: JPEG, PNG, WebP, GIF, BMP, TIFF (Rust engine, both platforms); HEIC/HEIF and RAW on Android 9+ or iOS 13+, AVIF on Android 12+ or iOS 16+ (platform decoder). Call `PhotoPressEngine.supportedFormats()` to query at runtime.
- The tier is detected once, at `create()`.
- The engine makes no network calls.

## API reference

`PhotoPressEngine`

| member | meaning |
|---|---|
| `static Future<PhotoPressEngine> create()` | detects the tier from RAM, loads the native library |
| `DeviceTier tier` | tier the engine runs at |
| `Future<CompressedPhoto> compressPhoto(String path, {PhotoFormat format = PhotoFormat.webp})` | compresses the photo at `path` (JPEG, PNG, WebP, GIF, BMP, TIFF, or a platform-decoded format) to WebP or AVIF; one photo at a time in the whole process; throws `PhotoPressException` |
| `void dispose()` | frees the native engine |
| `createForTier(DeviceTier)` | forces a tier; `@visibleForTesting`, tests and measurement only |

`CompressedPhoto`

| field | type | meaning |
|---|---|---|
| `image` | `Uint8List` | AVIF or WebP (see `format`) inside 1920x1080 |
| `format` | `PhotoFormat` | `avif` or `webp`, also the thumbnail codec |
| `thumbnail` | `Uint8List?` | 192 px base layer, counted in the 80,000-byte total |
| `preview` | `Uint8List` | JPEG preview |
| `width`, `height` | `int` | output size |
| `speedUsed` | `int` | encoder speed actually used |
| `elapsed` | `Duration` | engine time, not the full round trip |
| `overSizeCap` | `bool` | warning flag, never an error |
| `totalBytes` | `int` (getter) | image plus thumbnail, normally at most 80,000 (WebP can exceed it; see `overSizeCap`) |

`PhotoFormat`: `avif`, `webp`.

`DeviceTier`: `low` (RAM at or below 2 GB, and unknown), `mid` (at or below 4 GB), `high` (above 4 GB). Tiers change quality, not the size limit. Encoder speeds are 9, 8 and 7.

`PhotoPressException` has `code` (`PhotoPressErrorCode`), `number` (engine code 1..13, 0 for `ioError` and `invalidArgument`), `step` (pipeline step name) and `message`. The one subclass is `EngineFailure`.

Error codes:

| code | raised by the Flutter package today |
|---|---|
| `corruptImage` | bad or undecodable file (recognised format, but data corrupt or truncated) |
| `unsupportedFormat` | unrecognised format, or a format not supported on this OS version (e.g. AVIF below Android 12) |
| `encodeFailed` | encoder failure, including an internal panic (step `panic`) |
| `ioError` | unreadable or missing file; failed native library load (step `load`) |
| `invalidArgument` | empty path, a directory, or use after `dispose()` (step `disposed`) |
| `invalidSettings` | in practice never |
| `tooLarge`, `overSizeCap` | never raised; `overSizeCap` is the flag on the result |
| `badSignature`, `chainBroken`, `chunkChecksum`, `tornRecord`, `storageFull`, `unsupportedVersion`, `malformed` | sync phase, not in the package yet |

## Performance

Round trip means: from the photo file being ready to the preview on screen. Capture time is not included. Setup: Pixel 6, Android 17, release arm64 example app in measurement mode, 5 synthetic photos (2.7-8.8 MB, 4:3) x 4 = 20 round trips. Synthetic, not real photos.

| run | speed | p50 | p90 | max | mean |
|---|---|---|---|---|---|
| Low-tier stand-in | 9 throughout | 1,566 ms | 1,881 ms | 1,979 ms | 1,614 ms |
| Auto (all cores, detected High) | 7 | 958 ms | 1,089 ms | 1,137 ms | 968 ms |

- Low-tier stand-in: `PHOTOPRESS_TIER=low`, `PHOTOPRESS_CPU_MASK=0f` (all app threads on the 4x A55 cores) plus a busy loop on cpu3.
- Total bytes 69,744-75,994. App overhead per photo 20-40 ms.
- RAM: engine plus preview peak is at most about 84 MB over the idle app (estimate from process RSS), at or below 100 MB.

Release APK size (`--split-per-abi`, example app, measured 2026-12-07):

| ABI | APK | `libphotopress_flutter.so` |
|---|---|---|
| arm64-v8a | 24.9 MB | 7,896,032 B |
| armeabi-v7a | 20.3 MB | 5,891,412 B |
| x86_64 (emulator only) | 32.1 MB | 13,914,504 B |

Bench numbers are synthetic (+-30%).

## Debugging and troubleshooting

### Build: `cargo` not found, or rustup missing
Install rustup (https://rustup.rs) and make sure `cargo` and `rustup` are on the `PATH` that Gradle sees. Restart the IDE or daemon after installing. cargokit then installs Rust 1.98.1 and the Android targets on its own.

### Build: wrong NDK version
The package pins NDK `27.2.12479018`. Install it with the Android SDK manager (`sdkmanager "ndk;27.2.12479018"`) or from Android Studio, SDK Tools tab, "Show Package Details".

### Build: cmake or nasm missing
libaom is built from source, so `cmake` and `nasm` must be on the `PATH`. Install them with your package manager and rebuild.

### Build: out of memory while building
```
export CARGO_BUILD_JOBS=2
```
Run one heavy build at a time.

### The first build takes very long
libaom is compiled for every ABI on the first build. Later builds reuse the result. To build one ABI while developing, use `flutter build apk --target-platform android-arm64` or `flutter run` on one device.

### Stale native library after switching branches
```
flutter clean
```

### Which `.so` files are in my APK?
```
unzip -l build/app/outputs/flutter-apk/app-release.apk | grep '\.so$'
```
Expect `libphotopress_flutter.so` for each ABI you built.

### The debug build on the emulator does not start the Dart isolate
Seen on 2026-12-07, root cause unknown. Use a profile build:
```
flutter run --profile
flutter drive --profile
```

### The emulator crashes in gfxstream
Start it with software rendering:
```
emulator -avd <name> -gpu swiftshader_indirect
```

### Which tier did I get? Is the speed governor working?
```dart
final PhotoPressEngine engine = await PhotoPressEngine.create();
final CompressedPhoto photo = await engine.compressPhoto(path);
debugPrint('tier=${engine.tier.name} speed=${photo.speedUsed} elapsed=${photo.elapsed.inMilliseconds} ms');
```
Auto mode starts at speed 9 (Low), 8 (Mid) or 7 (High). The governor steps faster when a photo takes more than 2 s, so a higher `speedUsed` after slow photos means it worked. An unknown RAM reading gives Low.

### What does an error mean, and where did it fail?
See the error table above. `e.step` is the pipeline step name (for example `load`, `panic`, `disposed`). Messages never contain photo bytes, file paths, keys or GPS, so you can log `e.code`, `e.step` and `e.message` freely.

### `overSizeCap` is true. Is that an error?
No. It is a warning flag on the result. The engine never drops or fails a photo because of its size. It sets the flag when the output is still over the size cap after the engine's size steps. The photo is returned as normal. Check `photo.totalBytes` and decide in your app.

### I get `corruptImage` for a valid photo
Input must be JPEG. HEIC and PNG are rejected with `corruptImage`. Convert on the platform side or set the camera to JPEG.

## Acknowledgments

- [flutter_rust_bridge](https://github.com/fzyzcjy/flutter_rust_bridge) 2.13.0 (Dart to Rust bridge).
- [cargokit](https://github.com/irondash/cargokit) (builds the Rust library during the Flutter build; vendored in `flutter/cargokit` with a PhotoPress patch).
- libavif and libaom through `libavif-sys` (AVIF encoder), `mozjpeg-sys` (JPEG decode), `webp`, `fast_image_resize`, `jpeg-encoder`, `zstd`, `p256` (see `crate/` Cargo manifests).

## License

PhotoPress is released under the BSD 3-Clause license. See [LICENSE](https://github.com/NeoscoderGit/photopress/blob/v0.3.0/LICENSE) and [THIRD_PARTY_NOTICES.md](https://github.com/NeoscoderGit/photopress/blob/v0.3.0/THIRD_PARTY_NOTICES.md).
