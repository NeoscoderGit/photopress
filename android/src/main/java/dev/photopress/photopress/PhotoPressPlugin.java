package dev.photopress.photopress;

import android.graphics.Bitmap;
import android.graphics.ColorSpace;
import android.graphics.ImageDecoder;
import android.os.Build;
import android.util.Size;

import androidx.annotation.NonNull;
import androidx.annotation.RequiresApi;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import io.flutter.embedding.engine.plugins.FlutterPlugin;
import io.flutter.plugin.common.BinaryMessenger;
import io.flutter.plugin.common.MethodCall;
import io.flutter.plugin.common.MethodChannel;
import io.flutter.plugin.common.StandardMethodCodec;

/**
 * Platform decode route (add-native-image-input 4.1, 4.2): formats the Rust decoders do not read
 * (HEIC, AVIF, vendor RAW) go through {@link ImageDecoder}, already shrunk to the output frame,
 * and come back as RGBA rows for the Rust pixel-buffer entry point.
 *
 * Java, not Kotlin, on purpose: the library then compiles on every Android Gradle Plugin the host
 * app may use (8.x needs a Kotlin plugin on the library's classpath, 9.x has it built in).
 */
public final class PhotoPressPlugin implements FlutterPlugin, MethodChannel.MethodCallHandler {
    static final String CHANNEL = "dev.photopress/platform_decode";
    /** Output frame (long x short edge); the engine never upscales. */
    static final int FRAME_LONG = 1920;
    static final int FRAME_SHORT = 1080;

    private MethodChannel channel;

    @Override
    public void onAttachedToEngine(@NonNull FlutterPluginBinding binding) {
        BinaryMessenger messenger = binding.getBinaryMessenger();
        // Serial background queue: decodes run off the main thread, one at a time.
        BinaryMessenger.TaskQueue queue = messenger.makeBackgroundTaskQueue();
        channel = new MethodChannel(messenger, CHANNEL, StandardMethodCodec.INSTANCE, queue);
        channel.setMethodCallHandler(this);
    }

    @Override
    public void onDetachedFromEngine(@NonNull FlutterPluginBinding binding) {
        if (channel != null) {
            channel.setMethodCallHandler(null);
            channel = null;
        }
    }

    @Override
    public void onMethodCall(@NonNull MethodCall call, @NonNull MethodChannel.Result result) {
        switch (call.method) {
            case "supportedFormats":
                result.success(formatsForSdk(Build.VERSION.SDK_INT));
                break;
            case "decode":
                decodeCall(call, result);
                break;
            default:
                result.notImplemented();
        }
    }

    /** Formats the platform route adds, by API level (4.2). Below 28 there is no route. */
    static List<String> formatsForSdk(int sdk) {
        List<String> out = new ArrayList<>();
        if (sdk >= Build.VERSION_CODES.P) {
            out.add("heic");
            out.add("raw");
        }
        if (sdk >= Build.VERSION_CODES.S) {
            out.add("avif");
        }
        return out;
    }

    /** Target size: fit inside the frame, portrait aware, aspect kept, never above the source. */
    static int[] fit(int w, int h) {
        int longEdge = Math.max(w, h);
        int shortEdge = Math.min(w, h);
        double scale = Math.min(1.0, Math.min(
                (double) FRAME_LONG / longEdge, (double) FRAME_SHORT / shortEdge));
        if (scale >= 1.0) {
            return new int[] {w, h};
        }
        return new int[] {
                Math.max(1, (int) Math.round(w * scale)),
                Math.max(1, (int) Math.round(h * scale))};
    }

    private static void decodeCall(MethodCall call, MethodChannel.Result result) {
        String path = call.argument("path");
        if (path == null || path.isEmpty()) {
            result.error("io", "empty path", null);
            return;
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) {
            result.error("unsupported", "no platform decoder below Android 9", null);
            return;
        }
        File file = new File(path);
        if (!file.isFile() || !file.canRead()) {
            result.error("io", "cannot read file", null);
            return;
        }
        try {
            result.success(decode(file));
        } catch (UnsupportedFormat e) {
            result.error("unsupported", "the platform has no decoder for this file", null);
        } catch (CorruptImage | OutOfMemoryError e) {
            result.error("corrupt", "the image could not be decoded", null);
        }
    }

    private static final class UnsupportedFormat extends Exception {}

    private static final class CorruptImage extends Exception {}

    /**
     * One target-size bitmap, then one byte copy (alpha composited over white, like the Rust
     * decoders); the bitmap is recycled before the bytes are returned.
     */
    @RequiresApi(Build.VERSION_CODES.P)
    private static Map<String, Object> decode(File file) throws UnsupportedFormat, CorruptImage {
        final boolean[] headerDone = {false};
        Bitmap bmp;
        try {
            ImageDecoder.Source src = ImageDecoder.createSource(file);
            bmp = ImageDecoder.decodeBitmap(src, (decoder, info, source) -> {
                headerDone[0] = true;
                decoder.setAllocator(ImageDecoder.ALLOCATOR_SOFTWARE);
                decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB));
                // ImageDecoder reports the size after EXIF orientation, which it also applies.
                Size size = info.getSize();
                int[] t = fit(size.getWidth(), size.getHeight());
                decoder.setTargetSize(t[0], t[1]);
            });
        } catch (IOException | RuntimeException e) {
            // Before the header was read: not an image, or the codec is missing.
            if (headerDone[0]) {
                throw new CorruptImage();
            }
            throw new UnsupportedFormat();
        }
        try {
            if (bmp.getConfig() != Bitmap.Config.ARGB_8888) {
                Bitmap copy = bmp.copy(Bitmap.Config.ARGB_8888, false);
                bmp.recycle();
                if (copy == null) {
                    throw new CorruptImage();
                }
                bmp = copy;
            }
            int width = bmp.getWidth();
            int height = bmp.getHeight();
            int stride = bmp.getRowBytes();
            byte[] rgba = new byte[bmp.getByteCount()];
            bmp.copyPixelsToBuffer(ByteBuffer.wrap(rgba));
            if (bmp.hasAlpha()) {
                overWhite(rgba, width, height, stride);
            }
            Map<String, Object> out = new HashMap<>();
            out.put("rgba", rgba);
            out.put("width", width);
            out.put("height", height);
            out.put("stride", stride);
            return out;
        } finally {
            bmp.recycle();
        }
    }

    /** Premultiplied RGBA over white: c + (255 - a); the alpha byte becomes opaque. */
    static void overWhite(byte[] px, int width, int height, int stride) {
        for (int y = 0; y < height; y++) {
            int i = y * stride;
            for (int x = 0; x < width; x++, i += 4) {
                int inv = 255 - (px[i + 3] & 0xFF);
                for (int c = 0; c < 3; c++) {
                    px[i + c] = (byte) Math.min(255, (px[i + c] & 0xFF) + inv);
                }
                px[i + 3] = (byte) 0xFF;
            }
        }
    }
}
