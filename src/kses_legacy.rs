//! WordPress 7.2 より前の wp_kses（正規表現で読む古い版、wp-includes/kses.php）を PHP なしで移したもの。
//!
//! sanitize_option が date_format などに使う wp_kses_data( strip_tags( $value ) ) のためのもの。
//! 許すタグは $allowedtags（4.9〜7.1 で同じ）、許すプロトコルは wp_allowed_protocols()。
//! pre_kses のフィルターは既定のもの（wp_pre_kses_less_than と、ブロックのコメントがなければ
//! 何もしない wp_pre_kses_block_attributes）だけが動く。
//!
//! 版による違い:
//! - 属性名の形は 5.5 から /^[_a-zA-Z][-_a-zA-Z0-9:.]*/（それより前は /^[-a-zA-Z:]+/）
//! - wp_kses_split は 6.6 から "</" のあとが英字でないものと "<!" で始まるものを別に扱う
//! - 7.0 から wp_kses_hair は HTML API（WP_HTML_Tag_Processor）で属性を読む。
//!   7.1 から値の中の CR と CRLF を LF にしてから文字参照を戻す

use crate::url::{self, UrlFlavor};
use anyhow::Result;

/// $allowedtags（要素名, 許す属性）
pub(crate) const ALLOWED_TAGS: &[(&str, &[&str])] = &[
    ("a", &["href", "title"]),
    ("abbr", &["title"]),
    ("acronym", &["title"]),
    ("b", &[]),
    ("blockquote", &["cite"]),
    ("cite", &[]),
    ("code", &[]),
    ("del", &["datetime"]),
    ("em", &[]),
    ("i", &[]),
    ("q", &["cite"]),
    ("s", &[]),
    ("strike", &[]),
    ("strong", &[]),
];

/// wp_kses_uri_attributes（5.1 から関数。$allowedtags の属性で入っているのは href と cite で、
/// 5.0 までの $uris にも入っているので版の差はない）
pub(crate) const URI_ATTRIBUTES: &[&str] = &[
    "action",
    "archive",
    "background",
    "cite",
    "classid",
    "codebase",
    "data",
    "formaction",
    "href",
    "icon",
    "longdesc",
    "manifest",
    "poster",
    "profile",
    "src",
    "usemap",
    "xmlns",
];

/// 版による違いと、外から渡す関数
pub struct Legacy<'a> {
    pub url: UrlFlavor,
    pub norm: crate::html::NormFlavor,
    /// 属性名の形が新しい（5.5 から）
    pub attr_name_55: bool,
    /// wp_kses_split の 6.6 の書き方
    pub split_66: bool,
    /// wp_kses_hair が HTML API を使う（7.0〜7.1）
    pub hair_html_api: bool,
    /// HTML API が属性の値の CR を LF にする（7.1 から）
    pub hair_newlines_71: bool,
    /// esc_html（wp_pre_kses_less_than が使う）
    pub esc_html: &'a dyn Fn(&[u8]) -> Vec<u8>,
}

/// PCRE の \s（空白、\t \n \v \f \r）
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// PCRE の $（/m なし）：終わりか、最後の 1 文字の改行の前
fn at_dollar(s: &[u8], i: usize) -> bool {
    i == s.len() || (i + 1 == s.len() && s[i] == b'\n')
}

impl Legacy<'_> {
    /// wp_kses( $content, current_filter() ) のうち、許すタグが $allowedtags になる場合
    pub fn kses(&self, content: &[u8]) -> Result<Vec<u8>> {
        // wp_kses_no_null( $content, array( 'slash_zero' => 'keep' ) )
        let content: Vec<u8> = content
            .iter()
            .copied()
            .filter(|&c| !matches!(c, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
            .collect();
        let content = crate::html::kses_normalize_entities(&content, self.norm);
        let content = self.pre_kses_less_than(&content);
        self.split(&content)
    }

    /// wp_pre_kses_less_than：'>' で閉じない '<' の並びを esc_html する
    /// （%<[^>]*?((?=<)|>|$)%）
    fn pre_kses_less_than(&self, s: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            if s[i] != b'<' {
                out.push(s[i]);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < s.len() && s[j] != b'<' && s[j] != b'>' {
                j += 1;
            }
            if j < s.len() && s[j] == b'>' {
                out.extend_from_slice(&s[i..=j]);
                i = j + 1;
            } else {
                out.extend_from_slice(&(self.esc_html)(&s[i..j]));
                i = j;
            }
        }
        out
    }

    /// wp_kses_split：タグらしい並びを見つけて wp_kses_split2 に渡す
    fn split(&self, s: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            match self.token_at(s, i) {
                Some(end) => {
                    out.extend_from_slice(&self.split2(&s[i..end])?);
                    i = end;
                }
                None => {
                    out.push(s[i]);
                    i += 1;
                }
            }
        }
        Ok(out)
    }

    /// i から始まるトークンの終わり（合わなければ None）
    fn token_at(&self, s: &[u8], i: usize) -> Option<usize> {
        let c = s[i];
        if c == b'>' {
            return Some(i + 1);
        }
        if c != b'<' {
            return None;
        }
        // (<!--.*?(-->|$))（. は改行に合わない）
        if s[i..].starts_with(b"<!--") {
            let mut k = i + 4;
            loop {
                if s[k..].starts_with(b"-->") {
                    return Some(k + 3);
                }
                if at_dollar(s, k) {
                    return Some(k);
                }
                if s[k] == b'\n' {
                    break;
                }
                k += 1;
            }
        }
        if self.split_66 {
            let close = |from: usize| {
                s[from..]
                    .iter()
                    .position(|&c| c == b'>')
                    .map(|p| from + p + 1)
            };
            // </[^a-zA-Z][^>]*>
            if s.get(i + 1) == Some(&b'/')
                && s.get(i + 2)
                    .is_some_and(|c| !c.is_ascii_alphabetic() && *c != b'>')
                && let Some(end) = close(i + 3)
            {
                return Some(end);
            }
            // <![^>]*>
            if s.get(i + 1) == Some(&b'!')
                && let Some(end) = close(i + 2)
            {
                return Some(end);
            }
        }
        // <[^>]*(>|$)
        match s[i + 1..].iter().position(|&c| c == b'>') {
            Some(p) => Some(i + 1 + p + 1),
            None => Some(s.len()),
        }
    }

    /// wp_kses_split2
    fn split2(&self, content: &[u8]) -> Result<Vec<u8>> {
        // wp_kses_stripslashes：\" を " にする
        let mut c = Vec::with_capacity(content.len());
        let mut i = 0;
        while i < content.len() {
            if content[i] == b'\\' && content.get(i + 1) == Some(&b'"') {
                c.push(b'"');
                i += 2;
            } else {
                c.push(content[i]);
                i += 1;
            }
        }
        let content = c;
        if content.first() != Some(&b'<') {
            return Ok(b"&gt;".to_vec());
        }
        // ~^(?:</[^a-zA-Z][^>]*>|<![a-z][^>]*>)$~（6.6 から）
        if self.split_66 && content.len() >= 3 && content.last() == Some(&b'>') {
            let body = &content[2..content.len() - 1];
            let ok = match content[1] {
                b'/' => !content[2].is_ascii_alphabetic() && !body.contains(&b'>'),
                b'!' => content[2].is_ascii_lowercase() && !body.contains(&b'>'),
                _ => false,
            };
            if ok {
                let mut inner = body.to_vec();
                loop {
                    let next = self.kses(&inner)?;
                    if next == inner {
                        break;
                    }
                    inner = next;
                }
                return Ok([&[b'<', content[1]][..], &inner, b">"].concat());
            }
        }
        if content.starts_with(b"<!--") {
            let mut inner = replace(&replace(&content, b"<!--", b""), b"-->", b"");
            loop {
                let next = self.kses(&inner)?;
                if next == inner {
                    break;
                }
                inner = next;
            }
            if inner.is_empty() {
                return Ok(Vec::new());
            }
            // /--+/ を - に
            let mut squeezed = Vec::with_capacity(inner.len());
            for &b in &inner {
                if b == b'-' && squeezed.last() == Some(&b'-') {
                    continue;
                }
                squeezed.push(b);
            }
            // /-$/ を消す（$ は最後の改行の前にも合う）
            let n = squeezed.len();
            if squeezed.last() == Some(&b'-') {
                squeezed.pop();
            } else if n >= 2 && squeezed[n - 1] == b'\n' && squeezed[n - 2] == b'-' {
                squeezed.remove(n - 2);
            }
            return Ok([b"<!--".as_slice(), &squeezed, b"-->"].concat());
        }
        // %^<\s*(/\s*)?([a-zA-Z0-9-]+)([^>]*)>?$%
        let mut p = 1;
        while p < content.len() && is_space(content[p]) {
            p += 1;
        }
        let mut slash = false;
        if content.get(p) == Some(&b'/') {
            slash = true;
            p += 1;
            while p < content.len() && is_space(content[p]) {
                p += 1;
            }
        }
        let name_start = p;
        while p < content.len() && (content[p].is_ascii_alphanumeric() || content[p] == b'-') {
            p += 1;
        }
        if p == name_start {
            return Ok(Vec::new());
        }
        let elem = &content[name_start..p];
        let rest = &content[p..];
        let attrlist = match rest.iter().position(|&c| c == b'>') {
            // > はトークンの最後にしかない
            Some(q) => &rest[..q],
            None => rest,
        };
        let lower = elem.to_ascii_lowercase();
        let Some((_, allowed_attrs)) = ALLOWED_TAGS.iter().find(|(t, _)| t.as_bytes() == lower)
        else {
            return Ok(Vec::new());
        };
        if slash {
            return Ok([b"</".as_slice(), elem, b">"].concat());
        }
        self.attr(elem, attrlist, allowed_attrs)
    }

    /// wp_kses_attr
    fn attr(&self, elem: &[u8], attr: &[u8], allowed: &[&str]) -> Result<Vec<u8>> {
        // %\s*/\s*$%
        let mut end = attr.len();
        while end > 0 && is_space(attr[end - 1]) {
            end -= 1;
        }
        let xhtml_slash: &[u8] = if end > 0 && attr[end - 1] == b'/' {
            b" /"
        } else {
            b""
        };
        if allowed.is_empty() {
            return Ok([b"<", elem, xhtml_slash, b">"].concat());
        }
        let attrs = self.hair(attr)?;
        let mut attr2 = Vec::new();
        for a in attrs {
            let name_low = a.name.to_ascii_lowercase();
            if allowed.iter().any(|n| n.as_bytes() == name_low) {
                attr2.push(b' ');
                attr2.extend_from_slice(&a.whole);
            }
        }
        attr2.retain(|&c| c != b'<' && c != b'>');
        Ok([b"<", elem, &attr2, xhtml_slash, b">"].concat())
    }

    /// 属性名の長さ（合わなければ 0）
    fn attr_name_len(&self, s: &[u8]) -> usize {
        if self.attr_name_55 {
            // /^[_a-zA-Z][-_a-zA-Z0-9:.]*/
            match s.first() {
                Some(c) if c.is_ascii_alphabetic() || *c == b'_' => {
                    1 + s[1..]
                        .iter()
                        .take_while(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.')
                        })
                        .count()
                }
                _ => 0,
            }
        } else {
            // /^[-a-zA-Z:]+/
            s.iter()
                .take_while(|c| c.is_ascii_alphabetic() || matches!(c, b'-' | b':'))
                .count()
        }
    }

    /// wp_kses_hair：属性の並びを読む
    fn hair(&self, attr: &[u8]) -> Result<Vec<Attr>> {
        if self.hair_html_api {
            return Ok(self.hair_html_api(attr));
        }
        let mut out: Vec<Attr> = Vec::new();
        let add = |out: &mut Vec<Attr>, a: Attr| {
            if !out.iter().any(|x| x.name == a.name) {
                out.push(a);
            }
        };
        let mut attr = attr.to_vec();
        let mut mode = 0;
        let mut name: Vec<u8> = Vec::new();
        while !attr.is_empty() {
            let mut working = false;
            match mode {
                0 => {
                    let n = self.attr_name_len(&attr);
                    if n > 0 {
                        name = attr[..n].to_vec();
                        working = true;
                        mode = 1;
                        attr.drain(..n);
                    }
                }
                1 => {
                    let ws = attr.iter().take_while(|&&c| is_space(c)).count();
                    if attr.get(ws) == Some(&b'=') {
                        let more = attr[ws + 1..].iter().take_while(|&&c| is_space(c)).count();
                        working = true;
                        mode = 2;
                        attr.drain(..ws + 1 + more);
                    } else if ws > 0 {
                        working = true;
                        mode = 0;
                        add(
                            &mut out,
                            Attr {
                                name: name.clone(),
                                whole: name.clone(),
                            },
                        );
                        attr.drain(..ws);
                    }
                }
                _ => {
                    if let Some((value, after)) = quoted(&attr, b'"')
                        && value_end_ok(&attr, after)
                    {
                        let v = self.uri_value(&name, value);
                        add(
                            &mut out,
                            Attr {
                                name: name.clone(),
                                whole: [&name, b"=\"".as_slice(), &v, b"\""].concat(),
                            },
                        );
                        working = true;
                        mode = 0;
                        // /^"[^"]*"(\s+|$)/ で消す（合わなければそのまま）
                        remove_after(&mut attr, after);
                    }
                    if !working
                        && let Some((value, after)) = quoted(&attr, b'\'')
                        && value_end_ok(&attr, after)
                    {
                        let v = self.uri_value(&name, value);
                        add(
                            &mut out,
                            Attr {
                                name: name.clone(),
                                whole: [&name, b"='".as_slice(), &v, b"'"].concat(),
                            },
                        );
                        working = true;
                        mode = 0;
                        remove_after(&mut attr, after);
                    }
                    if !working {
                        // %^([^\s\"']+)(\s+|/?$)% と、消すほうの %^[^\s\"']+(\s+|$)%
                        let run = attr
                            .iter()
                            .take_while(|&&c| !is_space(c) && c != b'"' && c != b'\'')
                            .count();
                        if run > 0 && value_end_ok(&attr, run) {
                            let v = self.uri_value(&name, &attr[..run]);
                            add(
                                &mut out,
                                Attr {
                                    name: name.clone(),
                                    whole: [&name, b"=\"".as_slice(), &v, b"\""].concat(),
                                },
                            );
                            working = true;
                            mode = 0;
                            remove_after(&mut attr, run);
                        }
                    }
                }
            }
            if !working {
                attr = html_error(&attr);
                mode = 0;
            }
        }
        if mode == 1 {
            add(
                &mut out,
                Attr {
                    name: name.clone(),
                    whole: name,
                },
            );
        }
        Ok(out)
    }

    /// 7.0〜7.1 の wp_kses_hair：`<wp {$attr}>` を WP_HTML_Tag_Processor で読み、
    /// 属性ごとに値を戻して（URI なら wp_kses_bad_protocol を通して）書き直す
    fn hair_html_api(&self, attr: &[u8]) -> Vec<Attr> {
        let Some(tokens) = tag_processor_attributes(attr) else {
            return Vec::new();
        };
        tokens
            .into_iter()
            .map(|(name, value)| {
                let Some(raw) = value else {
                    return Attr {
                        whole: name.clone(),
                        name,
                    };
                };
                let raw = if self.hair_newlines_71 {
                    replace(&replace(&raw, b"\r\n", b"\n"), b"\r", b"\n")
                } else {
                    raw
                };
                let value = self.uri_value(&name, &decode_attribute(&raw));
                let mut recoded = Vec::with_capacity(value.len());
                for &c in &value {
                    match c {
                        b'&' => recoded.extend_from_slice(b"&amp;"),
                        b'<' => recoded.extend_from_slice(b"&lt;"),
                        b'>' => recoded.extend_from_slice(b"&gt;"),
                        b'\'' => recoded.extend_from_slice(b"&apos;"),
                        b'"' => recoded.extend_from_slice(b"&quot;"),
                        _ => recoded.push(c),
                    }
                }
                Attr {
                    whole: [&name, b"=\"".as_slice(), &recoded, b"\""].concat(),
                    name,
                }
            })
            .collect()
    }

    /// URI の属性なら wp_kses_bad_protocol を通す
    fn uri_value(&self, name: &[u8], value: &[u8]) -> Vec<u8> {
        let low = name.to_ascii_lowercase();
        if URI_ATTRIBUTES.iter().any(|u| u.as_bytes() == low) {
            url::kses_bad_protocol(value, self.url)
        } else {
            value.to_vec()
        }
    }
}

struct Attr {
    name: Vec<u8>,
    whole: Vec<u8>,
}

/// HTML の空白（HTML API の " \t\f\r\n"）
fn is_html_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | 0x0c | b'\r' | b'\n')
}

/// 小文字の属性名と生の値（値なしは None）
type RawAttr = (Vec<u8>, Option<Vec<u8>>);

/// WP_HTML_Tag_Processor が `<wp {$attr}>` から読む属性（小文字の名前, 生の値。値なしは None）。
/// 同じ名前は最初のものだけ。タグが閉じない（引用符が閉じないなど）ときは None。
/// $attr は wp_kses_split2 が切り出したものなので `>` も NUL も入っていない。
fn tag_processor_attributes(attr: &[u8]) -> Option<Vec<RawAttr>> {
    let html = [b"<wp ".as_slice(), attr, b">"].concat();
    let len = html.len();
    let span = |from: usize, stop: &dyn Fn(u8) -> bool| {
        html[from.min(len)..]
            .iter()
            .take_while(|&&c| !stop(c))
            .count()
    };
    let name_stop = |c: u8| c == b'=' || c == b'/' || c == b'>' || is_html_space(c);
    let mut out: Vec<RawAttr> = Vec::new();
    let mut at = 3;
    loop {
        // parse_next_attribute
        at += span(at, &|c| !(is_html_space(c) || c == b'/'));
        if at >= len {
            return None;
        }
        let name_len = if html[at] == b'=' {
            1 + span(at + 1, &name_stop)
        } else {
            span(at, &name_stop)
        };
        if name_len == 0 || at + name_len >= len {
            break;
        }
        let attribute_start = at;
        let name = &html[at..at + name_len];
        at += name_len;
        at += span(at, &|c| !is_html_space(c));
        if at >= len {
            return None;
        }
        let (value, attribute_end) = if html[at] == b'=' {
            at += 1;
            at += span(at, &|c| !is_html_space(c));
            if at >= len {
                return None;
            }
            match html[at] {
                q @ (b'"' | b'\'') => {
                    let start = at + 1;
                    let end = start + span(start, &|c| c == q);
                    at = end + 1;
                    (Some(html[start..end.min(len)].to_vec()), end + 1)
                }
                _ => {
                    let start = at;
                    at += span(start, &|c| c == b'>' || is_html_space(c));
                    (Some(html[start..at].to_vec()), at)
                }
            }
        } else {
            (None, attribute_start + name_len)
        };
        if attribute_end >= len {
            return None;
        }
        let comparable = name.to_ascii_lowercase();
        if !out.iter().any(|(n, _)| *n == comparable) {
            out.push((comparable, value));
        }
    }
    Some(out)
}

/// WP_HTML_Decoder::decode_attribute（7.0 と 7.1 で結果は同じ）
pub(crate) fn decode_attribute(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut was_at = 0;
    let mut at = 0;
    while let Some(p) = text[at..].iter().position(|&c| c == b'&') {
        let amp = at + p;
        if let Some((rep, n)) = read_character_reference(text, amp) {
            out.extend_from_slice(&text[was_at..amp]);
            out.extend_from_slice(rep.as_bytes());
            at = amp + n;
            was_at = at;
        } else {
            at = amp + 1;
        }
    }
    out.extend_from_slice(&text[was_at..]);
    out
}

/// 0x80〜0x9F の数値参照は Windows-1252 として読む
const WINDOWS_1252: [u32; 32] = [
    0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
];

/// WP_HTML_Decoder::read_character_reference（属性の中）：（戻した文字, 読んだバイト数）
fn read_character_reference(text: &[u8], at: usize) -> Option<(String, usize)> {
    let len = text.len();
    if at + 1 >= len {
        return None;
    }
    if text[at + 1] == b'#' {
        if at + 2 >= len {
            return None;
        }
        let mut digits_at = at + 2;
        let hex = matches!(text[digits_at], b'x' | b'X');
        let (max_digits, is_digit): (usize, fn(&u8) -> bool) = if hex {
            digits_at += 1;
            (6, u8::is_ascii_hexdigit)
        } else {
            (7, u8::is_ascii_digit)
        };
        let count = |from: usize, f: &dyn Fn(&u8) -> bool| {
            text[from.min(len)..].iter().take_while(|c| f(c)).count()
        };
        let zeros = count(digits_at, &|c| *c == b'0');
        let digits = count(digits_at + zeros, &is_digit);
        let after = digits_at + zeros + digits;
        let end = if text.get(after) == Some(&b';') {
            after + 1
        } else {
            after
        };
        if digits == 0 && zeros == 0 {
            return None;
        }
        if digits == 0 || digits > max_digits {
            return Some(("\u{FFFD}".to_string(), end - at));
        }
        let s = std::str::from_utf8(&text[digits_at + zeros..after]).ok()?;
        let mut cp = u32::from_str_radix(s, if hex { 16 } else { 10 }).ok()?;
        if (0x80..=0x9F).contains(&cp) {
            cp = WINDOWS_1252[(cp - 0x80) as usize];
        }
        let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
        return Some((ch.to_string(), end - at));
    }
    let name_at = at + 1;
    if name_at + 2 > len {
        return None;
    }
    let (name, rep) = named_reference(&text[name_at..])?;
    let after = name_at + name.len();
    if name.last() != Some(&b';')
        && after < len
        && (text[after].is_ascii_alphanumeric() || text[after] == b'=')
    {
        // セミコロンなしで英数字か = が続くものは、属性の中では戻さない
        return None;
    }
    Some((rep.to_string(), after - at))
}

/// 先頭に合う一番長い HTML5 の名前つき文字参照（WP_Token_Map::read_token）
fn named_reference(s: &[u8]) -> Option<(&'static [u8], &'static str)> {
    use crate::html_tables::HTML5_NAMED_REFS as T;
    let key = &s[..2];
    let from = T.partition_point(|(n, _)| &n[..2] < key);
    T[from..]
        .iter()
        .take_while(|(n, _)| &n[..2] == key)
        .filter(|(n, _)| s.starts_with(n))
        .max_by_key(|(n, _)| n.len())
        .copied()
}

/// 先頭が q で囲まれた値なら（値, 閉じた引用符の次の位置）
fn quoted(s: &[u8], q: u8) -> Option<(&[u8], usize)> {
    if s.first() != Some(&q) {
        return None;
    }
    let close = s[1..].iter().position(|&c| c == q)? + 1;
    Some((&s[1..close], close + 1))
}

/// 値のあとが (\s+|/?$) か
fn value_end_ok(s: &[u8], at: usize) -> bool {
    if s.get(at).is_some_and(|&c| is_space(c)) {
        return true;
    }
    (s.get(at) == Some(&b'/') && at_dollar(s, at + 1)) || at_dollar(s, at)
}

/// 値を消す正規表現（値のあとが \s+ か $）に合えば、そこまでを消す
fn remove_after(s: &mut Vec<u8>, at: usize) {
    let ws = s[at..].iter().take_while(|&&c| is_space(c)).count();
    if ws > 0 {
        s.drain(..at + ws);
    } else if at_dollar(s, at) {
        s.drain(..at);
    }
}

/// wp_kses_html_error：/^("[^"]*("|$)|\'[^\']*(\'|$)|\S)*\s*/ を消す
fn html_error(s: &[u8]) -> Vec<u8> {
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == b'"' || c == b'\'' {
            match s[i + 1..].iter().position(|&x| x == c) {
                Some(p) => i = i + 1 + p + 1,
                None => i = s.len(),
            }
        } else if !is_space(c) {
            i += 1;
        } else {
            break;
        }
    }
    while i < s.len() && is_space(s[i]) {
        i += 1;
    }
    s[i..].to_vec()
}

fn replace(hay: &[u8], needle: &[u8], rep: &[u8]) -> Vec<u8> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(esc: &dyn Fn(&[u8]) -> Vec<u8>) -> Legacy<'_> {
        Legacy {
            url: UrlFlavor::LATEST,
            norm: crate::html::NormFlavor::LATEST,
            attr_name_55: true,
            split_66: true,
            hair_html_api: false,
            hair_newlines_71: false,
            esc_html: esc,
        }
    }

    #[test]
    fn keeps_allowed_tags() {
        let esc =
            |t: &[u8]| crate::html::esc_html(t, "UTF-8", true, crate::html::NormFlavor::LATEST);
        let k = legacy(&esc);
        assert_eq!(k.kses(b"< b>bold").unwrap(), b"<b>bold");
    }

    #[test]
    fn html_api_reads_attributes() {
        let esc =
            |t: &[u8]| crate::html::esc_html(t, "UTF-8", true, crate::html::NormFlavor::LATEST);
        let mut k = legacy(&esc);
        k.hair_html_api = true;
        let run = |k: &Legacy, s: &str| String::from_utf8(k.kses(s.as_bytes()).unwrap()).unwrap();
        // 名前は小文字、同じ名前は最初だけ、値は戻してから書き直す
        assert_eq!(
            run(&k, "< a HREF=javascript:x TITLE='a&quot;b' title=c>"),
            "<a href=\"x\" title=\"a&quot;b\">"
        );
        // セミコロンなしで英数字か = が続く参照は戻さない
        assert_eq!(
            run(&k, "< a title=\"&notit;&not=1&copy\">"),
            "<a title=\"&amp;notit;&amp;not=1&amp;copy\">"
        );
        // 引用符が閉じないとタグが閉じず、属性はなし
        assert_eq!(run(&k, "< a title=\"x>"), "<a>");
        // CR は 7.1 から LF にする
        assert_eq!(run(&k, "< a title=\"a\r\nb\">"), "<a title=\"a\r\nb\">");
        k.hair_newlines_71 = true;
        assert_eq!(run(&k, "< a title=\"a\r\nb\">"), "<a title=\"a\nb\">");
    }
}

/// PHP の参照実装との突き合わせ用（cargo test -- --ignored kses_dump）。
/// KSES_CASES の各行（JSON 文字列）に strip_tags と古い wp_kses をかけ、KSES_OUT に base64 で書く。
#[cfg(test)]
mod dump {
    use super::*;

    #[test]
    #[ignore]
    fn kses_dump() {
        let cases = std::env::var("KSES_CASES").unwrap();
        let out = std::env::var("KSES_OUT").unwrap();
        let v: Vec<u32> = std::env::var("KSES_VER")
            .unwrap()
            .split('.')
            .map(|x| x.parse().unwrap())
            .collect();
        let ge = |a: u32, b: u32| (v[0], v[1]) >= (a, b);
        let norm = crate::html::NormFlavor {
            numeric_first: ge(6, 9),
            nonzero_digit: ge(7, 0),
        };
        let esc = |t: &[u8]| crate::html::esc_html(t, "", false, norm);
        let k = Legacy {
            url: UrlFlavor {
                ltrim: ge(5, 3),
                sms: ge(5, 3),
                irc6_ircs: ge(5, 6),
                terminate_colon: ge(5, 3),
                colon_entity: ge(5, 4),
                http_fast_path: ge(6, 2),
            },
            norm,
            attr_name_55: ge(5, 5),
            split_66: ge(6, 6),
            hair_html_api: ge(7, 0),
            hair_newlines_71: ge(7, 1),
            esc_html: &esc,
        };
        let mut w = String::new();
        for line in std::fs::read_to_string(cases).unwrap().lines() {
            let s: String = serde_json::from_str(line).unwrap();
            let text = crate::html::strip_tags(s.as_bytes());
            match k.kses(&text) {
                Ok(r) => {
                    use std::fmt::Write;
                    let b64 = std::process::Command::new("base64")
                        .arg("-w0")
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .and_then(|mut c| {
                            use std::io::Write as _;
                            c.stdin.take().unwrap().write_all(&r)?;
                            c.wait_with_output()
                        })
                        .unwrap();
                    writeln!(w, "{}", String::from_utf8_lossy(&b64.stdout)).unwrap();
                }
                Err(_) => w.push_str("ERROR\n"),
            }
        }
        std::fs::write(out, w).unwrap();
    }
}
