import 'rust/api.dart' as gen;
import 'types.dart';

/// Pure conversions from the generated bridge types to the public facade types.
/// Kept apart from the engine so they test without the native library.

DeviceTier mapTier(gen.DeviceTierDto tier) => switch (tier) {
  gen.DeviceTierDto.low => DeviceTier.low,
  gen.DeviceTierDto.mid => DeviceTier.mid,
  gen.DeviceTierDto.high => DeviceTier.high,
};

gen.DeviceTierDto tierToDto(DeviceTier tier) => switch (tier) {
  DeviceTier.low => gen.DeviceTierDto.low,
  DeviceTier.mid => gen.DeviceTierDto.mid,
  DeviceTier.high => gen.DeviceTierDto.high,
};

PhotoFormat mapFormat(gen.PhotoFormatDto format) => switch (format) {
  gen.PhotoFormatDto.avif => PhotoFormat.avif,
  gen.PhotoFormatDto.webp => PhotoFormat.webp,
};

gen.PhotoFormatDto formatToDto(PhotoFormat format) => switch (format) {
  PhotoFormat.avif => gen.PhotoFormatDto.avif,
  PhotoFormat.webp => gen.PhotoFormatDto.webp,
};

PhotoPressErrorCode mapErrorCode(gen.ErrorCodeDto code) => switch (code) {
  gen.ErrorCodeDto.corruptImage => PhotoPressErrorCode.corruptImage,
  gen.ErrorCodeDto.tooLarge => PhotoPressErrorCode.tooLarge,
  gen.ErrorCodeDto.encodeFailed => PhotoPressErrorCode.encodeFailed,
  gen.ErrorCodeDto.overSizeCap => PhotoPressErrorCode.overSizeCap,
  gen.ErrorCodeDto.badSignature => PhotoPressErrorCode.badSignature,
  gen.ErrorCodeDto.chainBroken => PhotoPressErrorCode.chainBroken,
  gen.ErrorCodeDto.chunkChecksum => PhotoPressErrorCode.chunkChecksum,
  gen.ErrorCodeDto.tornRecord => PhotoPressErrorCode.tornRecord,
  gen.ErrorCodeDto.storageFull => PhotoPressErrorCode.storageFull,
  gen.ErrorCodeDto.invalidSettings => PhotoPressErrorCode.invalidSettings,
  gen.ErrorCodeDto.unsupportedVersion => PhotoPressErrorCode.unsupportedVersion,
  gen.ErrorCodeDto.malformed => PhotoPressErrorCode.malformed,
  gen.ErrorCodeDto.ioError => PhotoPressErrorCode.ioError,
  gen.ErrorCodeDto.invalidArgument => PhotoPressErrorCode.invalidArgument,
  gen.ErrorCodeDto.unsupportedFormat => PhotoPressErrorCode.unsupportedFormat,
};

InputFormat mapInputFormat(gen.InputFormatDto f) => switch (f) {
  gen.InputFormatDto.jpeg => InputFormat.jpeg,
  gen.InputFormatDto.png => InputFormat.png,
  gen.InputFormatDto.webp => InputFormat.webp,
  gen.InputFormatDto.gif => InputFormat.gif,
  gen.InputFormatDto.bmp => InputFormat.bmp,
  gen.InputFormatDto.tiff => InputFormat.tiff,
  gen.InputFormatDto.heic => InputFormat.heic,
  gen.InputFormatDto.avif => InputFormat.avif,
  gen.InputFormatDto.raw => InputFormat.raw,
};

/// Rust list plus platform list, deduplicated, in [InputFormat] order.
List<InputFormat> mergeFormats(
  Iterable<InputFormat> rust,
  Iterable<InputFormat> platform,
) {
  final Set<InputFormat> all = <InputFormat>{...rust, ...platform};
  return InputFormat.values.where(all.contains).toList(growable: false);
}

PhotoPressException mapFailure(gen.EngineFailure failure) => EngineFailure(
  code: mapErrorCode(failure.code),
  number: failure.number,
  step: failure.step,
  message: failure.message,
);

CompressedPhoto mapPhoto(gen.CompressedPhotoDto dto) => CompressedPhoto(
  image: dto.image,
  format: mapFormat(dto.format),
  thumbnail: dto.thumbnail,
  preview: dto.preview,
  width: dto.width,
  height: dto.height,
  speedUsed: dto.speedUsed,
  elapsed: Duration(milliseconds: dto.elapsedMs.toInt()),
  overSizeCap: dto.overSizeCap,
);
