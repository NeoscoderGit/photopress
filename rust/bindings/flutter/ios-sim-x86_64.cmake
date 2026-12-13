# libaom-sys's CMake derives nasm's object format (AOM_TARGET_SYSTEM) from
# CMAKE_SYSTEM_NAME; cmake-rs sets that to "iOS" for x86_64-apple-ios, which emits
# ELF instead of macho64 and fails to link. Force the C fallbacks (no x86 asm) for
# this one target only; aarch64-apple-ios(-sim) are unaffected and must not get this.
set(CMAKE_SYSTEM_NAME iOS)
set(CMAKE_SYSTEM_PROCESSOR x86_64)
set(CMAKE_OSX_ARCHITECTURES x86_64)
set(CMAKE_OSX_SYSROOT iphonesimulator)
set(AOM_TARGET_CPU generic)
