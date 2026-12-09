# NDK toolchain pinned to armeabi-v7a / API 24 for libaom-sys (cmake crate cannot pass ANDROID_ABI).
# libaom 3.15 arm32 rtcd omits NEON prototypes under the NDK, so NEON is off for armv7 (C fallbacks).
set(ANDROID_ABI armeabi-v7a)
set(ANDROID_PLATFORM android-24)
set(ENABLE_NEON 0 CACHE BOOL "" FORCE)
include("$ENV{ANDROID_NDK}/build/cmake/android.toolchain.cmake")
