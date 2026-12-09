# Third-party notices

PhotoPress code is licensed under the license in [LICENSE](LICENSE). The native library `libphotopress_flutter` (built from `rust/bindings/flutter` for Android) links the C libraries in section 1 and the Rust crates in section 2. Their licenses and notices follow. Versions are those locked in `Cargo.lock`.

The Flutter binding enables the AVIF and WebP encoders and the always-on JPEG decoder and encoder only. zstd and the P-256 signer belong to other PhotoPress components (CLI, Node addon) and are not linked into the Flutter binding.

## 1. C libraries linked into the binding

| library | version | provided by | license | license file in the crate source |
|---|---|---|---|---|
| libaom (AV1 encoder) | 3.15.3 | `libaom-sys` 0.18.1+libaom.3.15.3 | BSD-2-Clause, plus the AOMedia Patent License 1.0 | `vendor/LICENSE`, `vendor/PATENTS` |
| libavif | 1.4.2 | `libavif-sys` 0.18.0+libavif.1.4.2 (codec: aom only) | BSD-2-Clause | `libavif/LICENSE` |
| MozJPEG (libjpeg-turbo derived) | bundled in `mozjpeg-sys` 2.2.3 | `mozjpeg-sys` 2.2.3 | IJG AND Zlib AND BSD-3-Clause | `LICENSE` |
| libwebp | 1.3.1 | `libwebp-sys` 0.9.6 | BSD-3-Clause, plus the WebM Additional IP Rights Grant | `vendor/COPYING`, `vendor/PATENTS` |

### 1.1 libaom

Copyright (c) 2016, Alliance for Open Media. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

Patent note: libaom is also covered by the Alliance for Open Media Patent License 1.0 (file `PATENTS` in the libaom source, shipped in the `libaom-sys` crate). In short, each licensor grants a perpetual, worldwide, royalty-free patent license to its Necessary Claims for implementations of the AV1 specification, and the license terminates for a licensee who sues over those claims. The full text in `PATENTS` governs. libaom bundles small third-party parts (libwebm, libyuv, highway and others) with their own license files under `vendor/third_party/`; they are BSD-style licenses.

### 1.2 libavif

Copyright 2019 Joe Drago. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

The libavif source file `libavif/LICENSE` also lists the licenses of its bundled third-party parts (dav1d, libyuv and others). The Flutter binding builds libavif with the libaom codec only; the other parts are not linked.

### 1.3 MozJPEG and libjpeg-turbo (IJG, Zlib, BSD-3-Clause)

This software is based in part on the work of the Independent JPEG Group.

The bundled MozJPEG source carries three licenses (see `LICENSE` in the `mozjpeg-sys` crate for the full text):
- the Independent JPEG Group (IJG) license for the libjpeg code: redistribution is allowed provided the above attribution is kept in the documentation of binary distributions;
- the Zlib license for the bundled code that falls under zlib terms (named in the crate's license expression);
- the BSD-3-Clause license of the libjpeg-turbo Project, copyright (C)2009-2023 D. R. Commander and (C)2015 Viktor Szathmary, among other contributors. It requires that the copyright notice, the conditions and the disclaimer are reproduced in documentation of binary distributions, and that the name of the libjpeg-turbo Project is not used for endorsement.

### 1.4 libwebp

Copyright (c) 2010, Google Inc. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

- Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
- Neither the name of Google nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

Patent note: Google grants a perpetual, worldwide, royalty-free patent license for the WebM codec implementations in libwebp (the "Additional IP Rights Grant" in `PATENTS`, shipped in the `libwebp-sys` crate). The license ends for a licensee who files patent litigation over them. The full text in `PATENTS` governs.

## 2. Rust crates

Normal dependencies of `photopress-flutter` built for Android (`cargo tree -p photopress-flutter -e normal --target aarch64-linux-android --locked --offline`), without the PhotoPress workspace crates. The list may include build-time proc-macro crates. Most are `MIT OR Apache-2.0`; each crate ships its own license files in its source. `jpeg-encoder` adds the IJG license for its JPEG tables, so the IJG attribution in section 1.3 applies to it as well. The table is generated: run `python3 scripts/gen_third_party_notices.py` after any dependency change.

<!-- crates:start -->
| crate | version | license |
|---|---|---|
| addr2line | 0.27.1 | Apache-2.0 OR MIT |
| adler2 | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| aho-corasick | 1.1.5 | Unlicense OR MIT |
| allo-isolate | 0.1.27 | Apache-2.0 (license file in crate) |
| android_log-sys | 0.3.2 | MIT OR Apache-2.0 |
| android_logger | 0.15.1 | MIT OR Apache-2.0 |
| anyhow | 1.0.105 | MIT OR Apache-2.0 |
| atomic | 0.5.3 | Apache-2.0/MIT |
| backtrace | 0.3.77 | MIT OR Apache-2.0 |
| bitflags | 2.13.2 | MIT OR Apache-2.0 |
| block-buffer | 0.10.4 | MIT OR Apache-2.0 |
| byteorder | 1.5.1 | Unlicense OR MIT |
| cfg-if | 1.0.5 | MIT OR Apache-2.0 |
| cpufeatures | 0.2.17 | MIT OR Apache-2.0 |
| crc32fast | 1.5.6 | MIT OR Apache-2.0 |
| crypto-common | 0.1.7 | MIT OR Apache-2.0 |
| dart-sys | 4.1.5 | MIT OR Apache-2.0 |
| delegate-attr | 0.3.1 | MIT |
| digest | 0.10.7 | MIT OR Apache-2.0 |
| document-features | 0.2.12 | MIT OR Apache-2.0 |
| env_filter | 0.1.4 | MIT OR Apache-2.0 |
| fast_image_resize | 6.2.0 | MIT OR Apache-2.0 |
| fdeflate | 0.3.7 | MIT OR Apache-2.0 |
| flate2 | 1.1.11 | MIT OR Apache-2.0 |
| flutter_rust_bridge | 2.13.0 | MIT |
| flutter_rust_bridge_macros | 2.13.0 | MIT |
| futures | 0.3.34 | MIT OR Apache-2.0 |
| futures-channel | 0.3.34 | MIT OR Apache-2.0 |
| futures-core | 0.3.34 | MIT OR Apache-2.0 |
| futures-executor | 0.3.34 | MIT OR Apache-2.0 |
| futures-io | 0.3.34 | MIT OR Apache-2.0 |
| futures-macro | 0.3.34 | MIT OR Apache-2.0 |
| futures-sink | 0.3.34 | MIT OR Apache-2.0 |
| futures-task | 0.3.34 | MIT OR Apache-2.0 |
| futures-util | 0.3.34 | MIT OR Apache-2.0 |
| generic-array | 0.14.7 | MIT |
| gif | 0.13.3 | MIT OR Apache-2.0 |
| gimli | 0.34.0 | MIT OR Apache-2.0 |
| half | 2.7.1 | MIT OR Apache-2.0 |
| hex | 0.4.3 | MIT OR Apache-2.0 |
| jpeg-encoder | 0.7.1 | (MIT OR Apache-2.0) AND IJG |
| lazy_static | 1.5.1 | MIT OR Apache-2.0 |
| libaom-sys | 0.18.1+libaom.3.15.3 | BSD-2-Clause |
| libavif-sys | 0.18.0+libavif.1.4.2 | BSD-2-Clause |
| libc | 0.2.191 | MIT OR Apache-2.0 |
| libwebp-sys | 0.9.6 | MIT |
| litrs | 1.1.0 | MIT OR Apache-2.0 |
| log | 0.4.35 | MIT OR Apache-2.0 |
| md-5 | 0.10.6 | MIT OR Apache-2.0 |
| memchr | 2.8.3 | Unlicense OR MIT |
| miniz_oxide | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| miniz_oxide | 0.9.1 | MIT OR Zlib OR Apache-2.0 |
| mozjpeg-sys | 2.2.3 | IJG AND Zlib AND BSD-3-Clause |
| num-traits | 0.2.19 | MIT OR Apache-2.0 |
| num_cpus | 1.17.0 | MIT OR Apache-2.0 |
| object | 0.40.0 | Apache-2.0 OR MIT |
| pin-project-lite | 0.2.19 | Apache-2.0 OR MIT |
| png | 0.18.1 | MIT OR Apache-2.0 |
| portable-atomic | 1.15.0 | Apache-2.0 OR MIT |
| proc-macro2 | 1.0.107 | MIT OR Apache-2.0 |
| quick-error | 2.0.1 | MIT/Apache-2.0 |
| quote | 1.0.47 | MIT OR Apache-2.0 |
| regex | 1.13.2 | MIT OR Apache-2.0 |
| regex-automata | 0.4.19 | MIT OR Apache-2.0 |
| regex-syntax | 0.8.12 | MIT OR Apache-2.0 |
| rustc-demangle | 0.1.28 | MIT/Apache-2.0 |
| serde | 1.0.229 | MIT OR Apache-2.0 |
| serde_core | 1.0.229 | MIT OR Apache-2.0 |
| serde_derive | 1.0.229 | MIT OR Apache-2.0 |
| sha2 | 0.10.9 | MIT OR Apache-2.0 |
| simd-adler32 | 0.3.10 | MIT |
| slab | 0.4.12 | MIT |
| syn | 2.0.119 | MIT OR Apache-2.0 |
| syn | 3.0.10 | MIT OR Apache-2.0 |
| thiserror | 2.0.21 | MIT OR Apache-2.0 |
| thiserror-impl | 2.0.21 | MIT OR Apache-2.0 |
| threadpool | 1.8.1 | MIT/Apache-2.0 |
| tiff | 0.11.3 | MIT |
| tokio | 1.54.1 | MIT |
| typenum | 1.20.1 | MIT OR Apache-2.0 |
| unicode-ident | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| webp | 0.3.1 | MIT OR Apache-2.0 |
| weezl | 0.1.12 | MIT OR Apache-2.0 |
| zerocopy | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT |
| zerocopy-derive | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT |
<!-- crates:end -->
