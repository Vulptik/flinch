# AMF ABI adapter

The engine owns capture, scheduling, buffers, timestamps, encoding settings and
output in Rust. `amf_bridge.cpp` only translates AMD's C++ interfaces to a small
C ABI. It avoids hand-written copies of AMD vtables in Rust. No private runtime
DLL is distributed and no FFmpeg code is used.

The unmodified public headers in `amf/` are AMD AMF SDK **1.5.0.0**, obtained from
the already installed MSYS2 `mingw-w64-x86_64-amf-headers` package.
Upstream: https://github.com/GPUOpen-LibrariesAndSDKs/AMF . Their MIT notices and
standards notices remain in each header. `amf/hashes.json` records SHA-256 hashes.
Ordinary builds never download or regenerate headers. The runtime is loaded
with `LOAD_LIBRARY_SEARCH_SYSTEM32`; its reported version must support this ABI.

Calls into the driver can block despite the requested timeout. The worker process
is supervised; no destructor in the supervisor waits for native driver teardown.

# x264 (Linux software encoder)

`x264/` is the unmodified x264 source from VideoLAN's `stable` branch at commit
`b35605ace3ddf7c1a5d67a2eb553f034aef41d55` (2025-06-08, API build 165), taken from
`https://code.videolan.org/videolan/x264/-/archive/stable/x264-stable.tar.bz2`
(SHA-256 `740126cb48549ca4e2f09b4ae13beed592d5b54744044e38f28662fd96d0ba56`; the archive's
recorded commit matches). It is GPL-2.0-or-later (`x264/COPYING`), used under Flinch's
GPL-3.0. `x264/hashes.json` records SHA-256 hashes of every file. It is built only for Linux
targets; Windows builds never compile it, and ordinary builds never download or regenerate it.
