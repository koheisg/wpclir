# Bundled PCRE2

This internal crate statically builds the official PCRE2 10.50 release. Its C
sources are copied without changes; UPSTREAM.json records the release URL,
commit, archive SHA-256, and each copied file's SHA-256. Programs, test data, and
unused documentation are omitted. Build steps follow upstream/NON-AUTOTOOLS-BUILD.md.

Rust FFI declarations and Rust license files originate from
BurntSushi/rust-pcre2, pcre2-sys 0.2.10 (Unlicense OR MIT). The 8-bit ABI used by
wpclir is unchanged; version constants are updated to the 10.50 header values.
The version string is also verified at runtime with pcre2_config_8.

The C library's BSD license, and the licenses for included SLJIT / Unicode data,
are in upstream/LICENCE.md and the upstream source file headers.

A C compiler and archiver are required, as for other native Cargo dependencies.
No system PCRE2 installation, pkg-config, CMake, or network download is required
while compiling. The build never falls back to a system library.

Keep upstream files byte-for-byte intact, including their original whitespace.
Check hashes against UPSTREAM.json when updating; whitespace checks for our Rust
and build files should exclude upstream/.
