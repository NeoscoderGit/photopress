/// On-device photo compression: AVIF (default) or WebP in a 1920x1080 frame, at most 80,000 bytes
/// (or flagged `overSizeCap`; a photo is never dropped for size).
library;

export 'src/engine.dart' show PhotoPressEngine;
export 'src/types.dart'
    show
        CompressedPhoto,
        DeviceTier,
        EngineFailure,
        InputFormat,
        PhotoFormat,
        PhotoPressErrorCode,
        PhotoPressException;
