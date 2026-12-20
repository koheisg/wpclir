// PCRE2 10.50 の NON-AUTOTOOLS-BUILD.md に従い、常に同梱ソースをビルドする。
// システムの PCRE2 / pkg-config / CMake や、ビルド中のダウンロードには依存しない。
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=upstream");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    for (from, to) in [
        ("config.h.generic", "config.h"),
        ("pcre2.h.generic", "pcre2.h"),
        ("pcre2_chartables.c.dist", "pcre2_chartables.c"),
    ] {
        fs::copy(PathBuf::from("upstream/src").join(from), out.join(to))
            .expect("prepare PCRE2 headers");
    }
    let target = env::var("TARGET").expect("TARGET");
    let mut build = cc::Build::new();
    build
        .include(&out)
        .include("upstream/src")
        .include("upstream/deps")
        .define("PCRE2_CODE_UNIT_WIDTH", "8")
        .define("HAVE_CONFIG_H", "1")
        .define("PCRE2_STATIC", "1")
        .define("SUPPORT_PCRE2_8", "1")
        .define("SUPPORT_UNICODE", "1")
        .define("HAVE_STDLIB_H", "1")
        .define("HAVE_MEMMOVE", "1")
        .define("STDC_HEADERS", "1");
    if target.contains("windows") {
        build.define("HAVE_WINDOWS_H", "1");
    }
    // upstream rust-pcre2 と同じく、JIT 非対応の既知ターゲットでは interpreter を使う。
    if !target.contains("apple-ios")
        && !target.contains("apple-tvos")
        && !target.contains("musleabi")
        && !matches!(
            target.as_str(),
            "aarch64-linux-android" | "armv7-linux-androideabi" | "aarch64-unknown-linux-musl"
        )
    {
        build.define("SUPPORT_JIT", "1");
    }
    build.file("upstream/src/pcre2_auto_possess.c");
    build.file("upstream/src/pcre2_chkdint.c");
    build.file(out.join("pcre2_chartables.c"));
    build.file("upstream/src/pcre2_compile.c");
    build.file("upstream/src/pcre2_compile_cgroup.c");
    build.file("upstream/src/pcre2_compile_class.c");
    build.file("upstream/src/pcre2_config.c");
    build.file("upstream/src/pcre2_context.c");
    build.file("upstream/src/pcre2_convert.c");
    build.file("upstream/src/pcre2_dfa_match.c");
    build.file("upstream/src/pcre2_error.c");
    build.file("upstream/src/pcre2_extuni.c");
    build.file("upstream/src/pcre2_find_bracket.c");
    build.file("upstream/src/pcre2_jit_compile.c");
    build.file("upstream/src/pcre2_maketables.c");
    build.file("upstream/src/pcre2_match.c");
    build.file("upstream/src/pcre2_match_data.c");
    build.file("upstream/src/pcre2_match_next.c");
    build.file("upstream/src/pcre2_newline.c");
    build.file("upstream/src/pcre2_ord2utf.c");
    build.file("upstream/src/pcre2_pattern_info.c");
    build.file("upstream/src/pcre2_script_run.c");
    build.file("upstream/src/pcre2_serialize.c");
    build.file("upstream/src/pcre2_string_utils.c");
    build.file("upstream/src/pcre2_study.c");
    build.file("upstream/src/pcre2_substitute.c");
    build.file("upstream/src/pcre2_substring.c");
    build.file("upstream/src/pcre2_tables.c");
    build.file("upstream/src/pcre2_ucd.c");
    build.file("upstream/src/pcre2_valid_utf.c");
    build.file("upstream/src/pcre2_xclass.c");
    build.compile("wpclir_pcre2");
}
