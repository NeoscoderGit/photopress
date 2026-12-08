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
};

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
