//! WP-CLI search-replace --regex の、DB に触らない文字列置換。
//!
//! PHP 8.5 の preg_replace に合わせて delimiter / modifiers と置換用の $1・${1}・\1 を読む。
//! PCRE2 の低レベル API を使い、PHP がエラーにする不正 UTF-8 を黙って通さない。
//! シリアライズ値の展開と CLI / DB への接続は次の段階で行う。

use anyhow::{Result, bail};
use pcre2_sys as p;
use std::ptr::{self, NonNull};

/// PHP / WP-CLI の --regex-limit。各 subject string の呼び出しで制限をリセットする。
/// PHP の検証用 $ アンカーは最後の LF も許す。大きな整数は PHP_INT_MAX に飽和する。
pub fn parse_limit(raw: Option<&str>) -> Result<Option<usize>> {
    let Some(raw) = raw else { return Ok(None) };
    let raw = raw.strip_suffix('\n').unwrap_or(raw);
    if raw == "-1" {
        return Ok(None);
    }
    if !raw.is_empty() && raw.bytes().all(|c| c.is_ascii_digit()) {
        let n = raw.bytes().fold(0u64, |n, c| {
            n.saturating_mul(10)
                .saturating_add(u64::from(c - b'0'))
                .min(isize::MAX as u64)
        });
        if n > 0 {
            return Ok(Some(n as usize));
        }
    }
    bail!("`--regex-limit` expects a non-zero positive integer or -1.")
}

/// preg_replace が null を返す実行時エラー（部分的な置換結果は返さない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchError {
    Internal,
    Backtrack,
    Recursion,
    BadUtf8,
    BadUtf8Offset,
    JitStack,
}
impl MatchError {
    #[cfg(test)]
    pub fn preg_code(self) -> u32 {
        match self {
            Self::Internal => 1,
            Self::Backtrack => 2,
            Self::Recursion => 3,
            Self::BadUtf8 => 4,
            Self::BadUtf8Offset => 5,
            Self::JitStack => 6,
        }
    }
    fn from_pcre(code: i32) -> Self {
        match code {
            p::PCRE2_ERROR_MATCHLIMIT => Self::Backtrack,
            p::PCRE2_ERROR_DEPTHLIMIT => Self::Recursion,
            p::PCRE2_ERROR_BADUTFOFFSET => Self::BadUtf8Offset,
            p::PCRE2_ERROR_JIT_STACKLIMIT => Self::JitStack,
            code if (p::PCRE2_ERROR_UTF8_ERR21..=p::PCRE2_ERROR_UTF8_ERR1).contains(&code) => {
                Self::BadUtf8
            }
            _ => Self::Internal,
        }
    }
}
impl std::fmt::Display for MatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Internal => "Internal error",
            Self::Backtrack => "Backtrack limit exhausted",
            Self::Recursion => "Recursion limit exhausted",
            Self::BadUtf8 => "Malformed UTF-8 characters, possibly incorrectly encoded",
            Self::BadUtf8Offset => {
                "The offset did not correspond to the beginning of a valid UTF-8 code point"
            }
            Self::JitStack => "JIT stack limit exhausted",
        })
    }
}
impl std::error::Error for MatchError {}

/// PCRE2 が確保したメモリを対応する関数で必ず解放する。
#[derive(Debug)]
struct Owned<T> {
    pointer: NonNull<T>,
    free: unsafe extern "C" fn(*mut T),
}
impl<T> Owned<T> {
    fn new(
        pointer: *mut T,
        free: unsafe extern "C" fn(*mut T),
    ) -> std::result::Result<Self, MatchError> {
        NonNull::new(pointer)
            .map(|pointer| Self { pointer, free })
            .ok_or(MatchError::Internal)
    }
    fn as_ptr(&self) -> *mut T {
        self.pointer.as_ptr()
    }
}
impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: pointer は PCRE2 が確保した非 NULL の所有ポインタで、free はその対の関数。
        unsafe {
            (self.free)(self.as_ptr());
        }
    }
}

type Code = Owned<p::pcre2_code_8>;

#[derive(Debug, PartialEq, Eq)]
pub struct Replacement {
    pub bytes: Vec<u8>,
    pub matches: usize,
}

#[derive(Debug)]
pub struct RegexReplacer {
    code: Code,
    replacement: Vec<u8>,
    limit: Option<usize>,
    utf: bool,
    jit: bool,
}

impl RegexReplacer {
    /// WP-CLI の引数を受け取り、不正パターンは本家と同じエラー文言で拒否する。
    /// --regex-delimiter の未指定 / 空文字は chr(1)。指定値は PHP と同様、正規表現全体へ連結する。
    pub fn new(
        from: &str,
        replacement: &[u8],
        flags: &str,
        delimiter: Option<&str>,
        limit: Option<&str>,
    ) -> Result<Self> {
        if from.is_empty() {
            bail!("Please provide the <old> argument.");
        }
        let limit = parse_limit(limit)?;
        let default_delimiter = delimiter.is_none_or(str::is_empty);
        let delimiter = delimiter.filter(|s| !s.is_empty()).unwrap_or("\x01");
        let full = format!("{delimiter}{from}{delimiter}{flags}");
        let prefix = if default_delimiter {
            let flags = if flags.is_empty() || flags == "0" {
                "no flags".to_string()
            } else {
                format!("flags '{flags}'")
            };
            format!("The regex pattern '{from}' with default delimiter 'chr(1)' and {flags} fails.")
        } else {
            format!("The regex '{full}' fails.")
        };
        let diagnostic = |message: String| anyhow::anyhow!("{prefix}\npreg_match(): {message}.");
        let (pattern, options, extra) = parse_pattern(full.as_bytes()).map_err(diagnostic)?;
        let code = compile(pattern, options, extra).map_err(diagnostic)?;
        let all_options = pattern_info(&code, p::PCRE2_INFO_ALLOPTIONS)?;
        let utf = all_options & p::PCRE2_UTF != 0;
        // PHP-8.5 ブランチの修正版と同じく、(*UTF) で有効化された場合も \C を拒否する。
        if utf
            && options & p::PCRE2_NEVER_BACKSLASH_C == 0
            && pattern_info(&code, p::PCRE2_INFO_HASBACKSLASHC)? != 0
        {
            return Err(diagnostic(
                "Compilation failed: using \\C is incompatible with UTF-8 mode".into(),
            ));
        }
        // SAFETY: code は所有する有効なコンパイル済みパターン。JIT 不可なら通常の matcher を使う。
        let jit = unsafe { p::pcre2_jit_compile_8(code.as_ptr(), p::PCRE2_JIT_COMPLETE) } == 0;
        let result = Self {
            code,
            replacement: replacement.to_vec(),
            limit,
            utf,
            jit,
        };
        // WP-CLI も preg_match(pattern, '') でコンパイルだけでなく実行時の妥当性を検査する。
        let state = MatchState::new(&result.code, jit)?;
        if state.find(&result.code, b"", 0, 0).is_err() {
            bail!("{prefix}");
        }
        Ok(result)
    }

    /// 1 つの文字列だけを置き換える。JSON 用の別形式への自動置換は行わない。
    pub fn replace(&self, subject: &[u8]) -> std::result::Result<Replacement, MatchError> {
        let state = MatchState::new(&self.code, self.jit)?;
        let mut output = Vec::with_capacity(subject.len());
        let (mut at, mut end, mut matches) = (0, 0, 0);
        let mut after_empty = false;
        while self.limit.is_none_or(|n| matches < n) {
            let options = if after_empty {
                p::PCRE2_NOTEMPTY_ATSTART | p::PCRE2_ANCHORED
            } else {
                0
            };
            match state.find(&self.code, subject, at, options)? {
                None if after_empty && at < subject.len() => {
                    at += 1;
                    if self.utf {
                        while subject.get(at).is_some_and(|c| c & 0xc0 == 0x80) {
                            at += 1;
                        }
                    }
                    after_empty = false;
                }
                None => break,
                Some(offsets) => {
                    let (start, stop) = (offsets[0], offsets[1]);
                    if start < end || stop < start || stop > subject.len() {
                        return Err(MatchError::Internal);
                    }
                    output.extend_from_slice(&subject[end..start]);
                    expand_replacement(&self.replacement, subject, &offsets, &mut output);
                    matches += 1;
                    end = stop;
                    at = stop;
                    after_empty = start == stop;
                }
            }
        }
        output.extend_from_slice(&subject[end..]);
        Ok(Replacement {
            bytes: output,
            matches,
        })
    }
}

/// PHP の preg_get_backref と、直前の \ によるエスケープ。
fn expand_replacement(replacement: &[u8], subject: &[u8], offsets: &[usize], out: &mut Vec<u8>) {
    let mut at = 0;
    let mut previous_backslash = false;
    while at < replacement.len() {
        let c = replacement[at];
        if matches!(c, b'\\' | b'$') {
            if previous_backslash {
                out.pop();
                out.push(c);
                previous_backslash = false;
                at += 1;
                continue;
            }
            if let Some((group, next)) = backref(replacement, at) {
                if let Some(pair) = offsets.get(group * 2..group * 2 + 2) {
                    if pair[0] != p::PCRE2_UNSET && pair[1] <= subject.len() {
                        out.extend_from_slice(&subject[pair[0]..pair[1]]);
                    }
                }
                at = next;
                // PHP はここで walk_last を更新しない。
                continue;
            }
        }
        out.push(c);
        previous_backslash = c == b'\\';
        at += 1;
    }
}

fn backref(text: &[u8], at: usize) -> Option<(usize, usize)> {
    let mut next = at + 1;
    let brace = text[at] == b'$' && text.get(next) == Some(&b'{');
    if brace {
        next += 1;
    }
    let digit = *text.get(next)?;
    if !digit.is_ascii_digit() {
        return None;
    }
    let mut group = usize::from(digit - b'0');
    next += 1;
    if let Some(c) = text.get(next).filter(|c| c.is_ascii_digit()) {
        group = group * 10 + usize::from(c - b'0');
        next += 1;
    }
    if brace {
        if text.get(next) != Some(&b'}') {
            return None;
        }
        next += 1;
    }
    Some((group, next))
}

// PHP の delimiter 検査は unsigned char を LC_CTYPE の isalnum に渡す。
// Darwin と Linux では C.UTF-8 の高位バイトの分類が違うため、ネイティブと合わせる。
fn php_isalnum(c: u8) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric();
    }
    #[cfg(unix)]
    // SAFETY: c は unsigned char の範囲。作成した locale はこの呼び出しだけで使って解放する。
    unsafe {
        let mut locale = libc::newlocale(libc::LC_CTYPE_MASK, c"C.UTF-8".as_ptr(), ptr::null_mut());
        if locale.is_null() {
            locale = libc::newlocale(libc::LC_CTYPE_MASK, c"C".as_ptr(), ptr::null_mut());
        }
        if !locale.is_null() {
            let previous = libc::uselocale(locale);
            if previous.is_null() {
                libc::freelocale(locale);
                return false;
            }
            let result = libc::isalnum(i32::from(c)) != 0;
            libc::uselocale(previous);
            libc::freelocale(locale);
            return result;
        }
    }
    false
}

fn parse_pattern(full: &[u8]) -> std::result::Result<(&[u8], u32, u32), String> {
    let mut at = 0;
    while full
        .get(at)
        .is_some_and(|c| matches!(c, b' ' | 0x09..=0x0d))
    {
        at += 1;
    }
    let Some(&start) = full.get(at) else {
        return Err("Empty regular expression".into());
    };
    if php_isalnum(start) || matches!(start, b'\\' | 0) {
        return Err("Delimiter must not be alphanumeric, backslash, or NUL byte".into());
    }
    let end = match start {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    };
    at += 1;
    let begin = at;
    let mut depth = 1;
    while at < full.len() {
        if full[at] == b'\\' && at + 1 < full.len() {
            at += 2;
            continue;
        }
        if full[at] == end {
            depth -= 1;
            if depth == 0 {
                break;
            }
        } else if start != end && full[at] == start {
            depth += 1;
        }
        at += 1;
    }
    if at == full.len() {
        return Err(format!(
            "No ending {}delimiter '{}' found",
            if start == end { "" } else { "matching " },
            String::from_utf8_lossy(&[end])
        ));
    }
    let pattern = &full[begin..at];
    let mut options = 0;
    let mut extra = 0;
    for &c in &full[at + 1..] {
        options |= match c {
            b'i' => p::PCRE2_CASELESS,
            b'm' => p::PCRE2_MULTILINE,
            b'n' => p::PCRE2_NO_AUTO_CAPTURE,
            b's' => p::PCRE2_DOTALL,
            b'x' => p::PCRE2_EXTENDED,
            b'A' => p::PCRE2_ANCHORED,
            b'D' => p::PCRE2_DOLLAR_ENDONLY,
            b'U' => p::PCRE2_UNGREEDY,
            b'J' => p::PCRE2_DUPNAMES,
            b'u' => p::PCRE2_UTF | p::PCRE2_UCP | p::PCRE2_NEVER_BACKSLASH_C,
            b'r' => {
                extra |= p::PCRE2_EXTRA_CASELESS_RESTRICT;
                0
            }
            b'S' | b'X' | b' ' | b'\n' | b'\r' => 0,
            0 => return Err("NUL byte is not a valid modifier".into()),
            c => {
                return Err(format!(
                    "Unknown modifier '{}'",
                    String::from_utf8_lossy(&[c])
                ));
            }
        };
    }
    Ok((pattern, options, extra))
}

fn compile(pattern: &[u8], options: u32, extra: u32) -> std::result::Result<Code, String> {
    // SAFETY: 全引数は PCRE2 の要求する長さ・所有権に従う。context はコンパイル後に解放可。
    unsafe {
        let context = Owned::new(
            p::pcre2_compile_context_create_8(ptr::null_mut()),
            p::pcre2_compile_context_free_8,
        )
        .map_err(|e| e.to_string())?;
        if p::pcre2_set_compile_extra_options_8(context.as_ptr(), extra) != 0 {
            return Err("Internal error".into());
        }
        let (mut error, mut offset) = (0, 0);
        let code = p::pcre2_compile_8(
            pattern.as_ptr(),
            pattern.len(),
            options,
            &mut error,
            &mut offset,
            context.as_ptr(),
        );
        if !code.is_null() {
            return Owned::new(code, p::pcre2_code_free_8).map_err(|e| e.to_string());
        }
        let message = if error == p::PCRE2_ERROR_BACKSLASH_C_CALLER_DISABLED as i32 {
            "using \\C is incompatible with the 'u' modifier".into()
        } else {
            pcre_message(error)
        };
        Err(format!("Compilation failed: {message} at offset {offset}"))
    }
}

fn pcre_message(error: i32) -> String {
    let mut buf = [0; 256];
    // SAFETY: buffer は書き込み可能で、指定長はそのサイズ。
    let len = unsafe { p::pcre2_get_error_message_8(error, buf.as_mut_ptr(), buf.len()) };
    if len < 0 {
        return format!("PCRE2 error {error}");
    }
    String::from_utf8_lossy(&buf[..len as usize]).into_owned()
}

fn pattern_info(code: &Code, what: u32) -> std::result::Result<u32, MatchError> {
    let mut value = 0u32;
    // SAFETY: ここで問い合わせる PCRE2_INFO はすべて uint32_t を返す。
    let rc =
        unsafe { p::pcre2_pattern_info_8(code.as_ptr(), what, (&mut value as *mut u32).cast()) };
    if rc != 0 {
        return Err(MatchError::Internal);
    }
    Ok(value)
}

struct MatchState {
    data: Owned<p::pcre2_match_data_8>,
    context: Owned<p::pcre2_match_context_8>,
    _jit_stack: Option<Owned<p::pcre2_jit_stack_8>>,
}
impl MatchState {
    fn new(code: &Code, jit: bool) -> std::result::Result<Self, MatchError> {
        // SAFETY: 有効な code、NULL の既定 allocator、PHP と同じ JIT stack / limit を使う。
        unsafe {
            let data = Owned::new(
                p::pcre2_match_data_create_from_pattern_8(code.as_ptr(), ptr::null_mut()),
                p::pcre2_match_data_free_8,
            )?;
            let context = Owned::new(
                p::pcre2_match_context_create_8(ptr::null_mut()),
                p::pcre2_match_context_free_8,
            )?;
            if p::pcre2_set_match_limit_8(context.as_ptr(), 1_000_000) != 0
                || p::pcre2_set_depth_limit_8(context.as_ptr(), 100_000) != 0
            {
                return Err(MatchError::Internal);
            }
            let stack = if jit {
                let stack = Owned::new(
                    p::pcre2_jit_stack_create_8(32 * 1024, 192 * 1024, ptr::null_mut()),
                    p::pcre2_jit_stack_free_8,
                )?;
                p::pcre2_jit_stack_assign_8(context.as_ptr(), None, stack.as_ptr().cast());
                Some(stack)
            } else {
                None
            };
            Ok(Self {
                data,
                context,
                _jit_stack: stack,
            })
        }
    }
    fn find(
        &self,
        code: &Code,
        subject: &[u8],
        at: usize,
        options: u32,
    ) -> std::result::Result<Option<Vec<usize>>, MatchError> {
        // 空スライスの dangling pointer は渡さない。JIT は長さ0でも実在するバッファを必要とする。
        let subject_pointer = if subject.is_empty() {
            c"".as_ptr().cast()
        } else {
            subject.as_ptr()
        };
        // SAFETY: subject は呼び出し中生存し、長さと at は検査済み。UTF チェックは無効化しない。
        let rc = unsafe {
            p::pcre2_match_8(
                code.as_ptr(),
                subject_pointer,
                subject.len(),
                at,
                options,
                self.data.as_ptr(),
                self.context.as_ptr(),
            )
        };
        if rc == p::PCRE2_ERROR_NOMATCH {
            return Ok(None);
        }
        if rc <= 0 {
            return Err(MatchError::from_pcre(rc));
        }
        // SAFETY: rc は格納済み capture の個数。match_data は code から確保しているため十分なサイズ。
        let offsets = unsafe {
            std::slice::from_raw_parts(
                p::pcre2_get_ovector_pointer_8(self.data.as_ptr()),
                rc as usize * 2,
            )
        };
        Ok(Some(offsets.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(pattern: &str, replacement: &[u8], flags: &str, text: &[u8]) -> Vec<u8> {
        RegexReplacer::new(pattern, replacement, flags, None, None)
            .unwrap()
            .replace(text)
            .unwrap()
            .bytes
    }
    #[test]
    fn pcre_lookaround_backrefs_and_php_replacement() {
        assert_eq!(
            run(r"(?<=foo)(bar)\1", b"${1}-$0-\\1-$99", "", b"foobarbar"),
            b"foobar-barbar-bar-"
        );
        assert_eq!(
            run(r"(a)?(b)", b"$1/${2}/$3/$100/${100}/\\$2/\\\\1", "", b"b"),
            b"/b//0/${100}/$2/\\1"
        );
        assert_eq!(run("a", b"\\n", "", b"a"), b"\\n");
    }
    #[test]
    fn empty_matches_and_unicode() {
        assert_eq!(run("a*", b"X", "", b"aab"), b"XXbX");
        assert_eq!(run("(?:|a)", b"X", "", b"a"), b"XXX");
        assert_eq!(
            run("(?=.)", b"X", "u", "日本".as_bytes()),
            "X日X本".as_bytes()
        );
        assert_eq!(run(r"\w+", b"X", "u", "日本".as_bytes()), b"X");
    }
    #[test]
    fn limit_is_per_call_and_identical_pattern_is_not_skipped() {
        let r = RegexReplacer::new("(a)", b"$1$1", "", None, Some("1")).unwrap();
        for _ in 0..2 {
            assert_eq!(
                r.replace(b"aa").unwrap(),
                Replacement {
                    bytes: b"aaa".to_vec(),
                    matches: 1
                }
            );
        }
        assert_eq!(run("a+", b"a+", "", b"aa"), b"a+");
        assert_eq!(run("/", b"_", "", b"http://x"), b"http:__x");
    }
    #[test]
    fn byte_strings_and_utf_errors() {
        assert_eq!(run(".", b"X", "", b"\xff\0"), b"XX");
        let r = RegexReplacer::new(".", b"X", "u", None, None).unwrap();
        assert_eq!(r.replace(b"\xff"), Err(MatchError::BadUtf8));
        assert!(
            RegexReplacer::new(r"\C", b"X", "u", None, None)
                .unwrap_err()
                .to_string()
                .contains("incompatible with the 'u' modifier")
        );
    }
    #[test]
    fn limit_validation() {
        assert_eq!(parse_limit(None).unwrap(), None);
        assert_eq!(parse_limit(Some("-1")).unwrap(), None);
        assert_eq!(parse_limit(Some("0002")).unwrap(), Some(2));
        assert_eq!(parse_limit(Some("1\n")).unwrap(), Some(1));
        assert_eq!(
            parse_limit(Some("9999999999999999999999")).unwrap(),
            Some(isize::MAX as usize)
        );
        for value in [
            "", "0", "00", "-2", "+1", " 1", "1.0", "1x", "1\r\n", "1\n\n",
        ] {
            assert!(parse_limit(Some(value)).is_err(), "{value:?}");
        }
    }
    #[test]
    fn php_modifiers_and_default_limits() {
        assert_eq!(run("a+", b"X", "U", b"aaa"), b"XXX");
        assert_eq!(run("a$", b"X", "D", b"a\n"), b"a\n");
        assert_eq!(run("^a$", b"X", "m", b"a\na"), b"X\nX");
        assert_eq!(run(".", b"X", "s", b"a\nb"), b"XXX");
        assert_eq!(run("a", b"X", "A", b"ba"), b"ba");
        assert_eq!(run("(?<x>a)(b)", b"$1/$2", "n", b"ab"), b"a/");
        assert_eq!(run("k", b"X", "iu", "Kk".as_bytes()), b"XX");
        assert_eq!(run("k", b"X", "iur", "Kk".as_bytes()), "KX".as_bytes());
        let backtrack =
            RegexReplacer::new("(*NO_JIT)(*LIMIT_MATCH=10)(a+)+$", b"X", "", None, None).unwrap();
        assert_eq!(
            backtrack.replace(b"aaaaaaaaaaaaaaaaaaaaab"),
            Err(MatchError::Backtrack)
        );
    }

    #[test]
    fn inline_utf_uses_checked_offsets_and_rejects_backslash_c() {
        let r = RegexReplacer::new("(*UTF).", b"X", "", None, None).unwrap();
        assert_eq!(r.replace("日本".as_bytes()).unwrap().bytes, b"XX");
        assert_eq!(r.replace(b"\xff"), Err(MatchError::BadUtf8));
        assert!(
            RegexReplacer::new(r"(*UTF)\C", b"X", "", None, None)
                .unwrap_err()
                .to_string()
                .contains("using \\C is incompatible with UTF-8 mode")
        );
    }

    #[test]
    fn bundled_engine_is_10_50() {
        let mut version = [0u8; 128];
        // SAFETY: VERSION は NUL 終端の短い文字列を書き出す。buffer は十分なサイズ。
        let rc = unsafe { p::pcre2_config_8(p::PCRE2_CONFIG_VERSION, version.as_mut_ptr().cast()) };
        assert!(rc > 0);
        assert!(
            version.starts_with(b"10.50 "),
            "{}",
            String::from_utf8_lossy(&version)
        );
    }

    #[test]
    fn delimiter_and_error_context() {
        assert_eq!(
            RegexReplacer::new("a/b", b"x", "", Some("#"), None)
                .unwrap()
                .replace(b"a/b")
                .unwrap()
                .bytes,
            b"x"
        );
        let default = RegexReplacer::new("[", b"", "", None, None)
            .unwrap_err()
            .to_string();
        assert!(default.starts_with("The regex pattern '[' with default delimiter 'chr(1)' and no flags fails.\npreg_match(): Compilation failed:"));
        let custom = RegexReplacer::new("a/b", b"", "", Some("/"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            custom,
            "The regex '/a/b/' fails.\npreg_match(): Unknown modifier 'b'."
        );
    }
}

/// PHP / 本家 SearchReplacer との DB 非依存の差分検証用。
#[cfg(test)]
mod dump {
    use super::*;
    #[test]
    #[ignore]
    fn regex_replace_dump() {
        let input = std::fs::read_to_string(std::env::var("REGEX_CASES").unwrap()).unwrap();
        let mut output = String::new();
        for line in input.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let text = |key: &str| v[key].as_str();
            let bytes = |key: &str| -> Vec<u8> {
                if let Some(s) = v[key].as_str() {
                    s.as_bytes().to_vec()
                } else {
                    serde_json::from_value(v[key].clone()).unwrap()
                }
            };
            let result = match RegexReplacer::new(
                text("pattern").unwrap(),
                &bytes("replacement"),
                text("flags").unwrap_or(""),
                text("delimiter"),
                text("limit"),
            ) {
                Err(e) => serde_json::json!({"compile_error":e.to_string()}),
                Ok(replacer) => match replacer.replace(&bytes("subject")) {
                    Ok(result) => {
                        serde_json::json!({"bytes":result.bytes,"matches":result.matches,"error":0})
                    }
                    Err(e) => serde_json::json!({"bytes":null,"error":e.preg_code()}),
                },
            };
            output.push_str(&serde_json::to_string(&result).unwrap());
            output.push('\n');
        }
        std::fs::write(std::env::var("REGEX_OUT").unwrap(), output).unwrap();
    }
}
