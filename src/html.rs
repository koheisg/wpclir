//! sanitize_option の HTML まわりで使う関数を PHP なしで移したもの。
//!
//! - strip_tags（PHP 8.3 の php_strip_tags_ex。許すタグの指定はなし）
//! - htmlspecialchars（ENT_QUOTES、double_encode = false）
//! - esc_html、_wp_specialchars、wp_check_invalid_utf8、wp_kses_normalize_entities
//! - wp_encode_emoji
//! - wp_kses_data のうち、strip_tags のあとの文字列に必要なところ（WordPress 7.2.0 の
//!   HTML API 版 wp_kses。タグのない文字列では、文字参照を整えて < と > を逃がすだけになる）

use crate::html_tables::{
    EMOJI_PARTIALS, HTML4_ENTITY_NAMES, HTML5_REFS, HTML5_SMALL_REFS, KSES_ENTITY_NAMES,
};

fn is_c_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

// ---------------------------------------------------------------- strip_tags

/// PHP の strip_tags（許すタグなし）。C の状態機械に合わせて、状態ごとに文字で分ける。
#[allow(clippy::collapsible_match)]
pub fn strip_tags(buf: &[u8]) -> Vec<u8> {
    let end = buf.len();
    let at = |i: usize| -> u8 { buf.get(i).copied().unwrap_or(0) };
    let mut out = Vec::with_capacity(end);
    let mut p = 0usize;
    let mut state = 0u8;
    let mut depth = 0usize;
    let mut in_q = 0u8;
    let mut br: i64 = 0;
    let mut lc = 0u8;
    let mut is_xml = false;

    while p < end {
        let c = buf[p];
        match state {
            0 => match c {
                0 => {}
                b'<' => {
                    if in_q != 0 {
                    } else if is_c_space(at(p + 1)) {
                        out.push(c);
                    } else {
                        lc = b'<';
                        state = 1;
                    }
                }
                b'>' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        out.push(c);
                    }
                }
                _ => out.push(c),
            },
            1 => match c {
                0 => {}
                b'<' => {
                    if in_q == 0 && !is_c_space(at(p + 1)) {
                        depth += 1;
                    }
                }
                b'>' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        lc = b'>';
                        if !(is_xml && p >= 1 && buf[p - 1] == b'-') {
                            in_q = 0;
                            state = 0;
                            is_xml = false;
                        }
                    }
                }
                b'"' | b'\'' => {
                    if p != 0 && (in_q == 0 || c == in_q) {
                        in_q = if in_q != 0 { 0 } else { c };
                    }
                }
                b'!' => {
                    if p >= 1 && buf[p - 1] == b'<' {
                        state = 3;
                        lc = c;
                    }
                }
                b'?' => {
                    if p >= 1 && buf[p - 1] == b'<' {
                        br = 0;
                        state = 2;
                    }
                }
                _ => {}
            },
            2 => match c {
                b'(' => {
                    if lc != b'"' && lc != b'\'' {
                        lc = b'(';
                        br += 1;
                    }
                }
                b')' => {
                    if lc != b'"' && lc != b'\'' {
                        lc = b')';
                        br -= 1;
                    }
                }
                b'>' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if in_q == 0 && br == 0 && p >= 1 && lc != b'"' && buf[p - 1] == b'?' {
                        in_q = 0;
                        state = 0;
                    }
                }
                b'"' | b'\'' => {
                    if p >= 1 && buf[p - 1] != b'\\' {
                        if lc == c {
                            lc = 0;
                        } else if lc != b'\\' {
                            lc = c;
                        }
                        if p != 0 && (in_q == 0 || c == in_q) {
                            in_q = if in_q != 0 { 0 } else { c };
                        }
                    }
                }
                b'l' | b'L' => {
                    if p > 4
                        && buf[p - 1].eq_ignore_ascii_case(&b'm')
                        && buf[p - 2].eq_ignore_ascii_case(&b'x')
                        && buf[p - 3] == b'?'
                        && buf[p - 4] == b'<'
                    {
                        state = 1;
                        is_xml = true;
                    }
                }
                _ => {}
            },
            3 => match c {
                b'>' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        in_q = 0;
                        state = 0;
                    }
                }
                b'"' | b'\'' => {
                    if p != 0 && buf[p - 1] != b'\\' && (in_q == 0 || c == in_q) {
                        in_q = if in_q != 0 { 0 } else { c };
                    }
                }
                b'-' => {
                    if p >= 2 && buf[p - 1] == b'-' && buf[p - 2] == b'!' {
                        state = 4;
                    }
                }
                b'e' | b'E' => {
                    if p > 6 && buf[p - 6..p].eq_ignore_ascii_case(b"doctyp") {
                        state = 1;
                    }
                }
                _ => {}
            },
            _ => {
                // state 4: <!-- ... -->
                if c == b'>' && in_q == 0 && p >= 2 && buf[p - 1] == b'-' && buf[p - 2] == b'-' {
                    in_q = 0;
                    state = 0;
                }
            }
        }
        p += 1;
    }
    out
}

// ---------------------------------------------------------------- htmlspecialchars

/// PHP の htmlspecialchars が知っている文字コード
#[derive(Clone, Copy, PartialEq)]
enum Charset {
    Utf8,
    Big5,
    Big5Hkscs,
    Gb2312,
    Sjis,
    EucJp,
    SingleByte,
}

fn determine_charset(hint: &str) -> Charset {
    use Charset::*;
    const MAP: &[(&str, Charset)] = &[
        ("ISO-8859-1", SingleByte),
        ("ISO8859-1", SingleByte),
        ("ISO-8859-15", SingleByte),
        ("ISO8859-15", SingleByte),
        ("utf-8", Utf8),
        ("cp1252", SingleByte),
        ("Windows-1252", SingleByte),
        ("1252", SingleByte),
        ("BIG5", Big5),
        ("950", Big5),
        ("GB2312", Gb2312),
        ("936", Gb2312),
        ("BIG5-HKSCS", Big5Hkscs),
        ("Shift_JIS", Sjis),
        ("SJIS", Sjis),
        ("932", Sjis),
        ("SJIS-win", Sjis),
        ("CP932", Sjis),
        ("EUCJP", EucJp),
        ("EUC-JP", EucJp),
        ("eucJP-win", EucJp),
        ("KOI8-R", SingleByte),
        ("koi8-ru", SingleByte),
        ("koi8r", SingleByte),
        ("cp1251", SingleByte),
        ("Windows-1251", SingleByte),
        ("win-1251", SingleByte),
        ("iso8859-5", SingleByte),
        ("iso-8859-5", SingleByte),
        ("cp866", SingleByte),
        ("866", SingleByte),
        ("ibm866", SingleByte),
        ("MacRoman", SingleByte),
    ];
    // 空なら default_charset（UTF-8）、知らない名前も UTF-8 とみなす（PHP は警告を出す）
    MAP.iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(hint))
        .map_or(Utf8, |(_, cs)| *cs)
}

/// get_next_char が失敗しないか（失敗したら htmlspecialchars は "" を返す）
fn valid_in_charset(s: &[u8], cs: Charset) -> bool {
    let mut pos = 0;
    let n = s.len();
    let byte = |i: usize| s[i];
    while pos < n {
        let c = byte(pos);
        let step = match cs {
            Charset::SingleByte => 1,
            Charset::Utf8 => {
                // 正しい UTF-8 かどうかは std と同じ判定になる
                return std::str::from_utf8(s).is_ok();
            }
            Charset::Big5 | Charset::Big5Hkscs => {
                if (0x81..=0xfe).contains(&c) {
                    if pos + 1 >= n {
                        return false;
                    }
                    let next = byte(pos + 1);
                    if !((0x40..=0x7e).contains(&next) || (0xa1..=0xfe).contains(&next)) {
                        return false;
                    }
                    2
                } else {
                    1
                }
            }
            Charset::Gb2312 => {
                let lead = |c: u8| c != 0x8e && c != 0x8f && c != 0xa0 && c != 0xff;
                if (0xa1..=0xfe).contains(&c) {
                    if pos + 1 >= n || !(0xa1..=0xfe).contains(&byte(pos + 1)) {
                        return false;
                    }
                    2
                } else if lead(c) {
                    1
                } else {
                    return false;
                }
            }
            Charset::Sjis => {
                if (0x81..=0x9f).contains(&c) || (0xe0..=0xfc).contains(&c) {
                    let trail = |c: u8| c >= 0x40 && c != 0x7f && c < 0xfd;
                    if pos + 1 >= n || !trail(byte(pos + 1)) {
                        return false;
                    }
                    2
                } else if c < 0x80 || (0xa1..=0xdf).contains(&c) {
                    1
                } else {
                    return false;
                }
            }
            Charset::EucJp => {
                let kanji = |c: u8| (0xa1..=0xfe).contains(&c);
                if kanji(c) {
                    if pos + 1 >= n || !kanji(byte(pos + 1)) {
                        return false;
                    }
                    2
                } else if c == 0x8e {
                    if pos + 1 >= n || !(0xa1..=0xdf).contains(&byte(pos + 1)) {
                        return false;
                    }
                    2
                } else if c == 0x8f {
                    if pos + 2 >= n || !kanji(byte(pos + 1)) || !kanji(byte(pos + 2)) {
                        return false;
                    }
                    3
                } else if c != 0xa0 && c != 0xff {
                    1
                } else {
                    return false;
                }
            }
        };
        pos += step;
    }
    true
}

/// process_numeric_entity。buf は "#" の次から。成功したら ";" の位置までの長さを返す。
fn numeric_entity_len(buf: &[u8]) -> Option<usize> {
    let hex = matches!(buf.first(), Some(b'x' | b'X'));
    let mut i = usize::from(hex);
    let digit = |c: u8| {
        if hex {
            c.is_ascii_hexdigit()
        } else {
            c.is_ascii_digit()
        }
    };
    if !buf.get(i).is_some_and(|&c| digit(c)) {
        return None;
    }
    // strtol は 16 進なら先頭の "0x" も読む
    if hex
        && buf.get(i) == Some(&b'0')
        && matches!(buf.get(i + 1), Some(b'x' | b'X'))
        && buf.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        i += 2;
    }
    let start = i;
    while buf.get(i).is_some_and(|&c| digit(c)) {
        i += 1;
    }
    if buf.get(i) != Some(&b';') {
        return None;
    }
    let digits = std::str::from_utf8(&buf[start..i]).ok()?;
    // 大きすぎる数は strtol が端に寄せるので、0x10FFFF を超える
    let value = u64::from_str_radix(digits.trim_start_matches('0'), if hex { 16 } else { 10 })
        .unwrap_or(if digits.trim_start_matches('0').is_empty() {
            0
        } else {
            u64::MAX
        });
    if value > 0x10ffff {
        return None;
    }
    Some(i)
}

/// htmlspecialchars( $text, ENT_QUOTES, $charset, false )
pub fn htmlspecialchars_no_double(text: &[u8], charset: &str) -> Vec<u8> {
    if !valid_in_charset(text, determine_charset(charset)) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(text.len() + 16);
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        match c {
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'\'' => out.extend_from_slice(b"&#039;"),
            b'&' => {
                let rest = &text[i + 1..];
                let ent_len = if rest.first() == Some(&b'#') {
                    numeric_entity_len(&rest[1..]).map(|n| n + 1)
                } else {
                    let n = rest
                        .iter()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .count();
                    (n > 0
                        && rest.get(n) == Some(&b';')
                        && HTML4_ENTITY_NAMES
                            .iter()
                            .any(|e| e.as_bytes() == &rest[..n]))
                    .then_some(n)
                };
                match ent_len {
                    Some(n) => {
                        out.push(b'&');
                        out.extend_from_slice(&rest[..n]);
                        out.push(b';');
                        i += n + 2;
                        continue;
                    }
                    None => out.extend_from_slice(b"&amp;"),
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- wp_kses_normalize_entities

/// valid_unicode
fn valid_unicode(i: u64) -> bool {
    i == 0x9
        || i == 0xa
        || i == 0xd
        || (0x20..=0xd7ff).contains(&i)
        || (0xe000..=0xfffd).contains(&i)
        || (0x10000..=0x10ffff).contains(&i)
}

/// wp_kses_normalize_entities( $content, 'html' )（以前からある正規表現版）
pub fn kses_normalize_entities(content: &[u8], flavor: NormFlavor) -> Vec<u8> {
    // & を &amp; にする
    let mut s = Vec::with_capacity(content.len());
    for &c in content {
        if c == b'&' {
            s.extend_from_slice(b"&amp;");
        } else {
            s.push(c);
        }
    }
    let (dec, hex): (RefFn, RefFn) = if flavor.nonzero_digit {
        (decimal_ref, hex_ref)
    } else {
        (decimal_ref_old, hex_ref_old)
    };
    if flavor.numeric_first {
        let s = replace_amp_refs(&s, dec);
        let s = replace_amp_refs(&s, hex);
        replace_amp_refs(&s, named_ref)
    } else {
        let s = replace_amp_refs(&s, named_ref);
        let s = replace_amp_refs(&s, dec);
        replace_amp_refs(&s, hex)
    }
}

/// WordPress のバージョンによる wp_kses_normalize_entities の違い
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormFlavor {
    /// 数値の文字参照を名前の文字参照より先に直す（6.9 から）
    pub numeric_first: bool,
    /// 数値の最初の桁が 0 でない（/&amp;#(0*[1-9][0-9]{0,6});/、7.0 から）
    pub nonzero_digit: bool,
}

impl NormFlavor {
    #[cfg(test)]
    pub const LATEST: NormFlavor = NormFlavor {
        numeric_first: true,
        nonzero_digit: true,
    };
}

/// 0* のあとに桁が続く形（7.0 より前の /&amp;#(0*[0-9]{1,7});/ と /&amp;#[Xx](0*[0-9A-Fa-f]{1,6});/）。
/// 0 を除いた桁が `max` 個までで、すぐ後ろが ; のときに桁の並び全体を返す。
fn old_digits(body: &[u8], is_digit: fn(&u8) -> bool, max: usize) -> Option<&[u8]> {
    let run = body.iter().take_while(|c| is_digit(c)).count();
    if run == 0 || body.get(run) != Some(&b';') {
        return None;
    }
    let zeros = body[..run].iter().take_while(|&&c| c == b'0').count();
    // 全部 0 なら、最後の 1 桁を [0-9]{1,7} が取る
    if run - zeros > max {
        return None;
    }
    Some(&body[..run])
}

/// /&amp;#(0*[0-9]{1,7});/ と wp_kses_normalize_entities2（7.0 より前）
fn decimal_ref_old(s: &[u8]) -> Option<(usize, Vec<u8>)> {
    if s.first() != Some(&b'#') {
        return None;
    }
    let all = old_digits(&s[1..], u8::is_ascii_digit, 7)?;
    let len = 1 + all.len() + 1;
    // empty( $matches[1] )：'0' だけなら消す
    if all == b"0" {
        return Some((len, Vec::new()));
    }
    let text = std::str::from_utf8(all).ok()?;
    let value: u64 = text.parse().ok()?;
    let rep = if valid_unicode(value) {
        format!("&#{:0>3};", text.trim_start_matches('0'))
    } else {
        format!("&amp;#{text};")
    };
    Some((len, rep.into_bytes()))
}

/// /&amp;#[Xx](0*[0-9A-Fa-f]{1,6});/ と wp_kses_normalize_entities3（7.0 より前）
fn hex_ref_old(s: &[u8]) -> Option<(usize, Vec<u8>)> {
    if s.first() != Some(&b'#') || !matches!(s.get(1), Some(b'x' | b'X')) {
        return None;
    }
    let all = old_digits(&s[2..], u8::is_ascii_hexdigit, 6)?;
    let len = 2 + all.len() + 1;
    if all == b"0" {
        return Some((len, Vec::new()));
    }
    let text = std::str::from_utf8(all).ok()?;
    let value = u64::from_str_radix(text, 16).ok()?;
    let rep = if valid_unicode(value) {
        format!("&#x{};", text.trim_start_matches('0'))
    } else {
        format!("&amp;#x{text};")
    };
    Some((len, rep.into_bytes()))
}

/// "&amp;" のあとを読んで、（読んだバイト数, 置き換え）を返す関数
type RefFn = fn(&[u8]) -> Option<(usize, Vec<u8>)>;

/// "&amp;" の位置ごとに f を試し、合えば置き換える（preg_replace_callback と同じく左から重ならずに）
fn replace_amp_refs(s: &[u8], f: RefFn) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(b"&amp;")
            && let Some((len, rep)) = f(&s[i + 5..])
        {
            out.extend_from_slice(&rep);
            i += 5 + len;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// /&amp;#(0*[1-9][0-9]{0,6});/
fn decimal_ref(s: &[u8]) -> Option<(usize, Vec<u8>)> {
    if s.first() != Some(&b'#') {
        return None;
    }
    let body = &s[1..];
    let zeros = body.iter().take_while(|&&c| c == b'0').count();
    if !body.get(zeros).is_some_and(|c| (b'1'..=b'9').contains(c)) {
        return None;
    }
    let digits = body[zeros..]
        .iter()
        .take(7)
        .take_while(|c| c.is_ascii_digit())
        .count();
    if body.get(zeros + digits) != Some(&b';') {
        return None;
    }
    let num = std::str::from_utf8(&body[zeros..zeros + digits]).ok()?;
    let value: u64 = num.parse().ok()?;
    let all = std::str::from_utf8(&body[..zeros + digits]).ok()?;
    let rep = if valid_unicode(value) {
        format!("&#{num:0>3};")
    } else {
        format!("&amp;#{all};")
    };
    Some((1 + zeros + digits + 1, rep.into_bytes()))
}

/// /&amp;#[Xx](0*[1-9A-Fa-f][0-9A-Fa-f]{0,5});/
fn hex_ref(s: &[u8]) -> Option<(usize, Vec<u8>)> {
    if s.first() != Some(&b'#') || !matches!(s.get(1), Some(b'x' | b'X')) {
        return None;
    }
    let body = &s[2..];
    let zeros = body.iter().take_while(|&&c| c == b'0').count();
    if !body
        .get(zeros)
        .is_some_and(|c| c.is_ascii_hexdigit() && *c != b'0')
    {
        return None;
    }
    let digits = body[zeros..]
        .iter()
        .take(6)
        .take_while(|c| c.is_ascii_hexdigit())
        .count();
    if body.get(zeros + digits) != Some(&b';') {
        return None;
    }
    let hexchars = std::str::from_utf8(&body[..zeros + digits]).ok()?;
    let value = u64::from_str_radix(hexchars, 16).ok()?;
    let rep = if valid_unicode(value) {
        format!("&#x{};", hexchars.trim_start_matches('0'))
    } else {
        format!("&amp;#x{hexchars};")
    };
    Some((2 + zeros + digits + 1, rep.into_bytes()))
}

/// /&amp;([A-Za-z]{2,8}[0-9]{0,2});/
fn named_ref(s: &[u8]) -> Option<(usize, Vec<u8>)> {
    let letters = s
        .iter()
        .take(8)
        .take_while(|c| c.is_ascii_alphabetic())
        .count();
    if letters < 2 {
        return None;
    }
    // 英字は貪欲に読むが、後ろが合わなければ短くして試す（正規表現のバックトラック）
    for l in (2..=letters).rev() {
        let digits = s[l..]
            .iter()
            .take(2)
            .take_while(|c| c.is_ascii_digit())
            .count();
        for d in (0..=digits).rev() {
            if s.get(l + d) == Some(&b';') {
                let name = std::str::from_utf8(&s[..l + d]).ok()?;
                let rep = if KSES_ENTITY_NAMES.contains(&name) {
                    format!("&{name};")
                } else {
                    format!("&amp;{name};")
                };
                return Some((l + d + 1, rep.into_bytes()));
            }
        }
    }
    None
}

// ---------------------------------------------------------------- esc_html

/// esc_html。$text はもう文字列にしてあるもの。
/// - `charset`: _wp_specialchars が htmlspecialchars に渡す文字コード
/// - `is_utf8`: wp_check_invalid_utf8 がサイトを UTF-8 とみなすか
pub fn esc_html(text: &[u8], charset: &str, is_utf8: bool, flavor: NormFlavor) -> Vec<u8> {
    // wp_check_invalid_utf8：サイトが UTF-8 で、正しい UTF-8 でなければ空にする
    if text.is_empty() || (is_utf8 && std::str::from_utf8(text).is_err()) {
        return Vec::new();
    }
    // _wp_specialchars( $text, ENT_QUOTES )
    if !text
        .iter()
        .any(|c| matches!(c, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return text.to_vec();
    }
    let normalized = kses_normalize_entities(text, flavor);
    htmlspecialchars_no_double(&normalized, charset)
}

/// _canonical_charset
pub fn canonical_charset(charset: &str) -> String {
    if charset.eq_ignore_ascii_case("UTF-8") || charset.eq_ignore_ascii_case("UTF8") {
        "UTF-8".into()
    } else if charset.eq_ignore_ascii_case("iso-8859-1")
        || charset.eq_ignore_ascii_case("iso8859-1")
    {
        "ISO-8859-1".into()
    } else {
        charset.into()
    }
}

// ---------------------------------------------------------------- wp_encode_emoji

/// html_entity_decode で "&#x1f600;&#x200d;" のような並びを文字にする
fn decode_hex_entities(s: &str) -> Vec<u8> {
    let mut out = String::new();
    for part in s.split(';').filter(|p| !p.is_empty()) {
        let hex = part.trim_start_matches("&#x");
        if let Some(c) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
            out.push(c);
        }
    }
    out.into_bytes()
}

/// wp_encode_emoji。絵文字の文字そのものを正規表現にして置き換えるので、正規表現として
/// 作れない並び（"*" で始まるもの）があれば PHP は null を返す。いまの表にはそういう並びは
/// ないが、同じ動きにしておく（None）。
/// `present` は、その項目がこのバージョンの表にあるか（項目はどれも 1 文字なので、順番は結果に効かない）。
pub fn encode_emoji(content: &[u8], present: &dyn Fn(&str) -> bool) -> Option<Vec<u8>> {
    let mut content = content.to_vec();
    for partial in EMOJI_PARTIALS.iter().filter(|p| present(p)) {
        let ch = decode_hex_entities(partial);
        if ch.is_empty() || !contains(&content, &ch) {
            continue;
        }
        if ch[0] == b'*' {
            return None;
        }
        content = replace_all(&content, &ch, partial.as_bytes());
    }
    Some(content)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn replace_all(hay: &[u8], needle: &[u8], rep: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(needle) {
            out.extend_from_slice(rep);
            i += needle.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------- wp_kses_data（タグのない文字列）

/// WP_HTML_Decoder::read_character_reference( 'data', $text, $at )。
/// 読めたら（置き換える文字, 参照のバイト数）。
fn read_character_reference(text: &[u8], at: usize) -> Option<(Vec<u8>, usize)> {
    let length = text.len();
    if at + 1 >= length || text[at] != b'&' {
        return None;
    }
    if text[at + 1] == b'#' {
        if at + 2 >= length {
            return None;
        }
        let mut digits_at = at + 2;
        let hex = matches!(text[digits_at], b'x' | b'X');
        let max_digits = if hex { 6 } else { 7 };
        if hex {
            digits_at += 1;
        }
        let is_digit = |c: &u8| {
            if hex {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_digit()
            }
        };
        let zero_count = text[digits_at.min(length)..]
            .iter()
            .take_while(|&&c| c == b'0')
            .count();
        let digit_count = text[(digits_at + zero_count).min(length)..]
            .iter()
            .take_while(|c| is_digit(c))
            .count();
        let after = digits_at + zero_count + digit_count;
        let has_semicolon = after < length && text[after] == b';';
        let end_of_span = if has_semicolon { after + 1 } else { after };
        if digit_count == 0 && zero_count == 0 {
            return None;
        }
        let fffd = "\u{FFFD}".as_bytes().to_vec();
        if digit_count == 0 || digit_count > max_digits {
            return Some((fffd, end_of_span - at));
        }
        let digits = std::str::from_utf8(&text[digits_at + zero_count..after]).ok()?;
        let mut cp = u32::from_str_radix(digits, if hex { 16 } else { 10 }).ok()?;
        if (0x80..=0x9f).contains(&cp) {
            const WIN1252: [u32; 32] = [
                0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030,
                0x0160, 0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D,
                0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E,
                0x0178,
            ];
            cp = WIN1252[(cp - 0x80) as usize];
        }
        let ch = char::from_u32(cp).map_or(fffd, |c| c.to_string().into_bytes());
        return Some((ch, end_of_span - at));
    }
    let name_at = at + 1;
    if name_at + 2 > length {
        return None;
    }
    let rest = &text[name_at..];
    // WP_Token_Map::read_token：先頭 2 バイトのまとまりから、WordPress の並び順で最初に合うもの
    if length > 2 {
        let key = &rest[..2];
        if key.contains(&0) {
            return None;
        }
        if let Some((name, rep)) = HTML5_REFS
            .iter()
            .filter(|(name, _)| name.len() > 2 && &name[..2] == key)
            .find(|(name, _)| rest.starts_with(name))
        {
            return Some((rep.to_vec(), 1 + name.len()));
        }
    }
    HTML5_SMALL_REFS
        .iter()
        .find(|(name, _)| rest.starts_with(name))
        .map(|(name, rep)| (rep.to_vec(), 1 + name.len()))
}

/// normalize_text( 'data', ... )。文字参照を整え、< と > を逃がす。
fn normalize_text_data(html: &[u8]) -> Vec<u8> {
    let end = html.len();
    let mut output = Vec::with_capacity(end);
    let mut at = 0;
    let mut was_at = 0;
    while at < end {
        let Some(off) = html[at..].iter().position(|&c| c == b'&') else {
            break;
        };
        let next_at = at + off;
        let Some((decoded, ref_length)) = read_character_reference(html, next_at) else {
            output.extend_from_slice(&html[was_at..next_at]);
            output.extend_from_slice(b"&amp;");
            at = next_at + 1;
            was_at = at;
            continue;
        };
        let has_semicolon = html[next_at + ref_length - 1] == b';';
        if html[next_at + 1] == b'#' {
            let digits_end = next_at + ref_length - usize::from(has_semicolon);
            let hex_sigil = html[next_at + 2];
            let is_hex = hex_sigil == b'x' || hex_sigil == b'X';
            let digits_at = next_at + if is_hex { 3 } else { 2 };
            let zero_count = html[digits_at..digits_end]
                .iter()
                .take_while(|&&c| c == b'0')
                .count();
            let non_zero_start = digits_at + zero_count;
            let digits = &html[non_zero_start..digits_end];
            let has_no_lowers = !digits.iter().any(|c| (b'a'..=b'f').contains(c));
            let want: &[u8] = if is_hex { b"FFFD" } else { b"65533" };
            if decoded == "\u{FFFD}".as_bytes()
                && (digits.is_empty() || !digits.eq_ignore_ascii_case(want))
            {
                output.extend_from_slice(&html[was_at..next_at]);
                output.extend_from_slice("\u{FFFD}".as_bytes());
                at = next_at + ref_length;
                was_at = at;
                continue;
            }
            if zero_count == 0 && has_semicolon && (!is_hex || (hex_sigil == b'x' && has_no_lowers))
            {
                at = next_at + ref_length;
                continue;
            }
            output.extend_from_slice(&html[was_at..next_at]);
            output.extend_from_slice(b"&#");
            if is_hex {
                output.push(b'x');
            }
            output.extend(digits.iter().map(u8::to_ascii_uppercase));
            output.push(b';');
            at = next_at + ref_length;
            was_at = at;
            continue;
        }
        if has_semicolon {
            at = next_at + ref_length;
            continue;
        }
        output.extend_from_slice(&html[was_at..next_at + ref_length]);
        output.push(b';');
        at = next_at + ref_length;
        was_at = at;
    }
    if was_at == 0 {
        output = html.to_vec();
    } else if was_at < end {
        output.extend_from_slice(&html[was_at..]);
    }
    let mut escaped = Vec::with_capacity(output.len());
    for c in output {
        match c {
            b'<' => escaped.extend_from_slice(b"&lt;"),
            b'>' => escaped.extend_from_slice(b"&gt;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// wp_kses_data を、strip_tags を通したあとの文字列にかける（WordPress 7.2.0 の HTML API 版）。
/// 制御文字を消したあとにタグの形が現れる（"<\x0bb>" が "<b>" になる）ときは、HTML の
/// 構文解析まで移していないので None を返す。
pub fn kses_data_stripped(content: &[u8]) -> Option<Vec<u8>> {
    let content: Vec<u8> = content
        .iter()
        .copied()
        .filter(|&c| !matches!(c, 0x01..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
        .collect();
    let tag_like = content.windows(2).any(|w| {
        w[0] == b'<' && (w[1].is_ascii_alphabetic() || matches!(w[1], b'/' | b'!' | b'?'))
    });
    if tag_like {
        return None;
    }
    let text = normalize_text_data(&content);
    // HTML の名前空間のテキストでは NUL を消し、改行を \n にそろえる
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            0 => {}
            b'\r' => {
                out.push(b'\n');
                if text.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_entities_by_version() {
        // 期待値は 6.8 と 6.9 の書き方を写した php -r の結果（名前は amp と copy だけ許す表で確かめたが、
        // ここに出る名前は amp だけ）
        let input = b"&amp;#59; &#0; &#x0; &#0000; &#00000000065; &#x0000041; &#12345678;";
        let old = NormFlavor {
            numeric_first: false,
            nonzero_digit: false,
        };
        let mid = NormFlavor {
            numeric_first: true,
            nonzero_digit: false,
        };
        assert_eq!(
            kses_normalize_entities(input, old),
            b"&#059;   &amp;#0000; &#065; &#x41; &amp;#12345678;"
        );
        assert_eq!(
            kses_normalize_entities(input, mid),
            b"&amp;#59;   &amp;#0000; &#065; &#x41; &amp;#12345678;"
        );
        // 7.0 からは 0 だけの参照に触れない
        assert_eq!(
            kses_normalize_entities(b"&#0; &#x0;", NormFlavor::LATEST),
            b"&amp;#0; &amp;#x0;"
        );
    }

    #[test]
    fn strip_tags_like_php() {
        // 期待値は PHP 8.3 の strip_tags
        let cases: &[(&[u8], &[u8])] = &[
            (b"a<b>c</b>d", b"acd"),
            (b"a < b > c", b"a < b > c"),
            (b"x<!-- c -->y", b"xy"),
            (b"x<?php echo 1; ?>y", b"xy"),
            (b"a<", b"a"),
            (b"a\0b", b"ab"),
        ];
        for (input, want) in cases {
            assert_eq!(
                strip_tags(input),
                *want,
                "{:?}",
                String::from_utf8_lossy(input)
            );
        }
    }
}

#[cfg(test)]
mod emoji_tests {
    #[test]
    fn encode_emoji_like_php() {
        // 期待値は PHP 8.3 で wp_encode_emoji と同じ処理をした結果
        let got = super::encode_emoji("絵文字 😀 と 👨‍👩‍👧 #️⃣ ©️ 🇯🇵".as_bytes(), &|_| true).unwrap();
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "絵文字 &#x1f600; と &#x1f468;&#x200d;&#x1f469;&#x200d;&#x1f467; #&#xfe0f;&#x20e3; ©&#xfe0f; &#x1f1ef;&#x1f1f5;"
        );
        assert_eq!(
            super::encode_emoji("x *️⃣ y".as_bytes(), &|_| true).unwrap(),
            b"x *&#xfe0f;&#x20e3; y"
        );
        assert_eq!(
            super::encode_emoji("x *\u{20e3} y".as_bytes(), &|_| true).unwrap(),
            b"x *&#x20e3; y"
        );
    }
}
