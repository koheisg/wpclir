//! sanitize_url（esc_url の 'db'）と、そこで使う関数を PHP なしで移したもの。
//!
//! - esc_url（wp-includes/formatting.php、WordPress 7.2.0）
//! - wp_kses_bad_protocol とその下請け（wp-includes/kses.php）
//! - WordPress 4.9 からの違いは [`UrlFlavor`] で切り替える
//! - wp_parse_url と PHP 8.3 の parse_url（ext/standard/url.c の php_url_parse_ex2）

/// wp_allowed_protocols の既定（kses_allowed_protocols のフィルターは動かない）
const ALLOWED_PROTOCOLS: &[&str] = &[
    "http", "https", "ftp", "ftps", "mailto", "news", "irc", "irc6", "ircs", "gopher", "nntp",
    "feed", "telnet", "mms", "rtsp", "sms", "svn", "tel", "fax", "xmpp", "webcal", "urn",
];

/// WordPress のバージョンによる esc_url と wp_kses_bad_protocol の違い
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UrlFlavor {
    /// esc_url が先頭の空白を削る（5.3 から）
    pub ltrim: bool,
    /// 許すプロトコルに sms がある（5.3 から）
    pub sms: bool,
    /// 許すプロトコルに irc6 と ircs がある（5.6 から）
    pub irc6_ircs: bool,
    /// &#58 や &#x3a に ; を足してから区切る（5.3 から）
    pub terminate_colon: bool,
    /// &colon; でも区切る（5.4 から）
    pub colon_entity: bool,
    /// http:// と https:// で始まるならそのまま通す（6.2 から）
    pub http_fast_path: bool,
}

impl UrlFlavor {
    /// いちばん新しい版（テスト用）
    #[cfg(test)]
    pub const LATEST: UrlFlavor = UrlFlavor {
        ltrim: true,
        sms: true,
        irc6_ircs: true,
        terminate_colon: true,
        colon_entity: true,
        http_fast_path: true,
    };

    fn allows(&self, scheme: &[u8]) -> bool {
        ALLOWED_PROTOCOLS.iter().any(|p| {
            p.as_bytes() == scheme
                && (self.sms || *p != "sms")
                && (self.irc6_ircs || !matches!(*p, "irc6" | "ircs"))
        })
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// str_replace（1 つの検索語）。置き換えた数も返す。
fn str_replace(hay: &[u8], needle: &[u8], rep: &[u8]) -> (Vec<u8>, usize) {
    if needle.is_empty() {
        return (hay.to_vec(), 0);
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut count = 0;
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(needle) {
            out.extend_from_slice(rep);
            i += needle.len();
            count += 1;
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    (out, count)
}

fn replace(hay: &[u8], needle: &[u8], rep: &[u8]) -> Vec<u8> {
    str_replace(hay, needle, rep).0
}

/// trim の既定の文字
fn is_trim_char(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b)
}

fn trim(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|&c| !is_trim_char(c)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&c| !is_trim_char(c))
        .map_or(start, |e| e + 1);
    &s[start..end]
}

// ---------------------------------------------------------------- parse_url

#[derive(Debug, Default, PartialEq)]
pub struct Url {
    pub scheme: Option<Vec<u8>>,
    pub user: Option<Vec<u8>>,
    pub pass: Option<Vec<u8>>,
    pub host: Option<Vec<u8>>,
    pub port: Option<u16>,
}

/// php_replace_controlchars_ex
fn ctrl(s: &[u8]) -> Vec<u8> {
    s.iter()
        .map(|&c| if c < 0x20 || c == 0x7f { b'_' } else { c })
        .collect()
}

/// binary_strcspn：s..e のうち、chars のどれかが最初に出る位置（なければ e）
fn strcspn_pos(buf: &[u8], s: usize, e: usize, chars: &[u8]) -> usize {
    buf[s..e]
        .iter()
        .position(|c| chars.contains(c))
        .map_or(e, |i| s + i)
}

/// port を strtol で読む（先頭の空白と符号を許し、数字のあとは無視する）。
/// 数字がないときや 0〜65535 に入らないときは None。
fn read_port(buf: &[u8]) -> Option<u16> {
    let mut i = buf
        .iter()
        .take_while(|&&c| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))
        .count();
    let neg = buf.get(i) == Some(&b'-');
    if matches!(buf.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let n = buf[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    if n == 0 {
        return None;
    }
    let v: u64 = std::str::from_utf8(&buf[i..i + n])
        .ok()?
        .parse()
        .unwrap_or(u64::MAX);
    if neg && v != 0 {
        return None;
    }
    u16::try_from(v).ok()
}

/// PHP の parse_url。失敗したら None（PHP の false）。path、query、fragment は使わないので読まない。
pub fn parse_url(buf: &[u8]) -> Option<Url> {
    let mut ret = Url::default();
    // port の値（0 なら「まだない」とみなす C の書き方に合わせて、値と有無を分けて持つ）
    let mut port_val: u16 = 0;
    let ue = buf.len();
    let mut s = 0usize;
    let colon = buf.iter().position(|&c| c == b':');

    enum Next {
        Port(usize),
        Host,
        Path,
    }

    let next = match colon {
        Some(e) if e != s => {
            let valid_scheme = buf[s..e]
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'));
            if !valid_scheme {
                if e + 1 < ue && e < strcspn_pos(buf, s, ue, b"?#") {
                    Next::Port(e)
                } else if s + 1 < ue && buf[s] == b'/' && buf[s + 1] == b'/' {
                    s += 2;
                    Next::Host
                } else {
                    Next::Path
                }
            } else if e + 1 == ue {
                ret.scheme = Some(ctrl(&buf[s..e]));
                return Some(ret);
            } else if buf[e + 1] != b'/' {
                let mut p = e + 1;
                while p < ue && buf[p].is_ascii_digit() {
                    p += 1;
                }
                if (p == ue || buf[p] == b'/') && p - e < 7 {
                    Next::Port(e)
                } else {
                    ret.scheme = Some(ctrl(&buf[s..e]));
                    s = e + 1;
                    Next::Path
                }
            } else {
                ret.scheme = Some(ctrl(&buf[s..e]));
                if e + 2 < ue && buf[e + 2] == b'/' {
                    s = e + 3;
                    let is_file = ret
                        .scheme
                        .as_deref()
                        .is_some_and(|sc| sc.eq_ignore_ascii_case(b"file"));
                    if is_file && e + 3 < ue && buf[e + 3] == b'/' {
                        if e + 5 < ue && buf[e + 5] == b':' {
                            s = e + 4;
                        }
                        Next::Path
                    } else {
                        Next::Host
                    }
                } else {
                    s = e + 1;
                    Next::Path
                }
            }
        }
        Some(e) => Next::Port(e),
        None => {
            if s + 1 < ue && buf[s] == b'/' && buf[s + 1] == b'/' {
                s += 2;
                Next::Host
            } else {
                Next::Path
            }
        }
    };

    let next = match next {
        Next::Port(e) => {
            let p = e + 1;
            let mut pp = p;
            while pp < ue && pp - p < 6 && buf[pp].is_ascii_digit() {
                pp += 1;
            }
            if pp - p > 0 && pp - p < 6 && (pp == ue || buf[pp] == b'/') {
                let port = read_port(&buf[p..pp])?;
                ret.port = Some(port);
                port_val = port;
                if s + 1 < ue && buf[s] == b'/' && buf[s + 1] == b'/' {
                    s += 2;
                }
                Next::Host
            } else if p == pp && pp == ue {
                return None;
            } else if s + 1 < ue && buf[s] == b'/' && buf[s + 1] == b'/' {
                s += 2;
                Next::Host
            } else {
                Next::Path
            }
        }
        other => other,
    };

    if let Next::Host = next {
        let e = strcspn_pos(buf, s, ue, b"/?#");
        if let Some(at) = buf[s..e].iter().rposition(|&c| c == b'@').map(|i| s + i) {
            match buf[s..at].iter().position(|&c| c == b':').map(|i| s + i) {
                Some(pp) => {
                    ret.user = Some(ctrl(&buf[s..pp]));
                    ret.pass = Some(ctrl(&buf[pp + 1..at]));
                }
                None => ret.user = Some(ctrl(&buf[s..at])),
            }
            s = at + 1;
        }
        let ipv6 = s < ue && buf[s] == b'[' && e > 0 && buf[e - 1] == b']';
        let colon = if ipv6 {
            None
        } else {
            buf[s..e.max(s)]
                .iter()
                .rposition(|&c| c == b':')
                .map(|i| s + i)
        };
        let host_end = match colon {
            Some(p) => {
                if port_val == 0 {
                    let digits = &buf[p + 1..e];
                    if digits.len() > 5 {
                        return None;
                    } else if !digits.is_empty() {
                        let port = read_port(digits)?;
                        ret.port = Some(port);
                    }
                }
                p
            }
            None => e,
        };
        if host_end < s + 1 {
            return None;
        }
        ret.host = Some(ctrl(&buf[s..host_end]));
    }
    Some(ret)
}

/// wp_parse_url（"//" や "/" で始まる URL も読めるようにする）
fn wp_parse_url(url: &[u8]) -> Option<Url> {
    if url.starts_with(b"//") {
        let mut u = parse_url(&[b"placeholder:".as_slice(), url].concat())?;
        u.scheme = None;
        Some(u)
    } else if url.starts_with(b"/") {
        let mut u = parse_url(&[b"placeholder://placeholder".as_slice(), url].concat())?;
        u.scheme = None;
        u.host = None;
        Some(u)
    } else {
        parse_url(url)
    }
}

// ---------------------------------------------------------------- wp_kses_bad_protocol

/// wp_kses_no_null（slash_zero は remove）
fn kses_no_null(s: &[u8]) -> Vec<u8> {
    let s: Vec<u8> = s
        .iter()
        .copied()
        .filter(|&c| !matches!(c, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
        .collect();
    // /\\+0+/ を消す
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' {
            let mut j = i;
            while j < s.len() && s[j] == b'\\' {
                j += 1;
            }
            let mut k = j;
            while k < s.len() && s[k] == b'0' {
                k += 1;
            }
            if k > j {
                i = k;
                continue;
            }
            out.extend_from_slice(&s[i..j]);
            i = j;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// PHP の chr（256 で割った余り）
fn chr(n: i128) -> u8 {
    n.rem_euclid(256) as u8
}

/// wp_kses_decode_entities
fn kses_decode_entities(s: &[u8]) -> Vec<u8> {
    // &#(\d+);
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(b"&#") {
            let n = s[i + 2..].iter().take_while(|c| c.is_ascii_digit()).count();
            if n > 0 && s.get(i + 2 + n) == Some(&b';') {
                let digits = std::str::from_utf8(&s[i + 2..i + 2 + n]).unwrap_or("0");
                out.push(chr(digits.parse::<i128>().unwrap_or(i128::MAX)));
                i += n + 3;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    // &#[Xx]([0-9A-Fa-f]+);
    let s = out;
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(b"&#") && matches!(s.get(i + 2), Some(b'x' | b'X')) {
            let n = s[i + 3..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count();
            if n > 0 && s.get(i + 3 + n) == Some(&b';') {
                let digits = std::str::from_utf8(&s[i + 3..i + 3 + n]).unwrap_or("0");
                out.push(chr(i128::from_str_radix(digits, 16).unwrap_or(i128::MAX)));
                i += n + 4;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// wp_kses_bad_protocol_once2
fn bad_protocol_once2(scheme: &[u8], flavor: UrlFlavor) -> Vec<u8> {
    let scheme = kses_decode_entities(scheme);
    // /\s/（PCRE の \s：空白、\t \n \v \f \r）
    let scheme: Vec<u8> = scheme
        .into_iter()
        .filter(|c| !matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))
        .collect();
    let scheme = kses_no_null(&scheme).to_ascii_lowercase();
    if flavor.allows(&scheme) {
        [scheme.as_slice(), b":"].concat()
    } else {
        Vec::new()
    }
}

/// &#0*58 や &#x0*3a のあとに ; がなければ足す
/// （/(&#0*58(?![;0-9])|&#x0*3a(?![;a-f0-9]))/i）
fn terminate_colon_refs(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(b"&#") {
            let rest = &s[i + 2..];
            let hex = matches!(rest.first(), Some(b'x' | b'X'));
            let body = if hex { &rest[1..] } else { rest };
            let zeros = body.iter().take_while(|&&c| c == b'0').count();
            let want: &[u8] = if hex { b"3a" } else { b"58" };
            if body.len() >= zeros + 2 && body[zeros..zeros + 2].eq_ignore_ascii_case(want) {
                let after = body.get(zeros + 2);
                let blocked = match after {
                    Some(b';') => true,
                    Some(c) if hex => c.is_ascii_hexdigit(),
                    Some(c) => c.is_ascii_digit(),
                    None => false,
                };
                // 0* は後ろから減らしても合わない（先が 5 や 3 でなくなる）ので、最長で決めてよい
                let len = 2 + usize::from(hex) + zeros + 2;
                if !blocked {
                    out.extend_from_slice(&s[i..i + len]);
                    out.push(b';');
                    i += len;
                    continue;
                }
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// /:|&#0*58;|&#x0*3a;|&colon;/i で最初に区切れる位置と長さ
fn find_colon(s: &[u8], colon_entity: bool) -> Option<(usize, usize)> {
    for i in 0..s.len() {
        if s[i] == b':' {
            return Some((i, 1));
        }
        if s[i] != b'&' {
            continue;
        }
        let rest = &s[i + 1..];
        if colon_entity && rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"colon;") {
            return Some((i, 7));
        }
        if rest.first() == Some(&b'#') {
            let hex = matches!(rest.get(1), Some(b'x' | b'X'));
            let body = &rest[if hex { 2 } else { 1 }..];
            let zeros = body.iter().take_while(|&&c| c == b'0').count();
            let want: &[u8] = if hex { b"3a;" } else { b"58;" };
            if body.len() >= zeros + 3 && body[zeros..zeros + 3].eq_ignore_ascii_case(want) {
                return Some((i, 1 + if hex { 2 } else { 1 } + zeros + 3));
            }
        }
    }
    None
}

/// wp_kses_bad_protocol_once
fn bad_protocol_once(content: &[u8], count: u32, flavor: UrlFlavor) -> Vec<u8> {
    let content = if flavor.terminate_colon {
        terminate_colon_refs(content)
    } else {
        content.to_vec()
    };
    let Some((at, len)) = find_colon(&content, flavor.colon_entity) else {
        return content;
    };
    let (head, tail) = (&content[..at], &content[at + len..]);
    if find(head, b"/?").is_some() {
        return content;
    }
    let mut rest = trim(tail).to_vec();
    let protocol = bad_protocol_once2(head, flavor);
    if protocol == b"feed:" {
        if count > 2 {
            return Vec::new();
        }
        rest = bad_protocol_once(&rest, count + 1, flavor);
        // empty()：'' と '0' は空
        if rest.is_empty() || rest == b"0" {
            return rest;
        }
    }
    [protocol, rest].concat()
}

/// wp_kses_bad_protocol
pub fn kses_bad_protocol(content: &[u8], flavor: UrlFlavor) -> Vec<u8> {
    let mut content = kses_no_null(content);
    if flavor.http_fast_path
        && (content.starts_with(b"https://") || content.starts_with(b"http://"))
    {
        return content;
    }
    let mut iterations = 0;
    loop {
        let original = content.clone();
        content = bad_protocol_once(&content, 1, flavor);
        iterations += 1;
        if original == content {
            return content;
        }
        if iterations >= 6 {
            return Vec::new();
        }
    }
}

// ---------------------------------------------------------------- esc_url

/// esc_url の URL に残す文字（|[^a-z0-9-~+_.?#=!&;,/:%@$\|*\'()\[\]\x80-\xff]|i の補集合）
fn url_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c >= 0x80 || b"-~+_.?#=!&;,/:%@$|*'()[]".contains(&c)
}

/// sanitize_url（= esc_url( $url, null, 'db' )）。$url はもう文字列にしてあるもの。
pub fn sanitize_url(url: &[u8], flavor: UrlFlavor) -> Vec<u8> {
    if url.is_empty() {
        return Vec::new();
    }
    let start = if flavor.ltrim {
        url.iter()
            .position(|&c| !is_trim_char(c))
            .unwrap_or(url.len())
    } else {
        0
    };
    let url = replace(&url[start..], b" ", b"%20");
    let mut url: Vec<u8> = url.into_iter().filter(|&c| url_char(c)).collect();
    if url.is_empty() {
        return url;
    }
    if !(url.len() >= 7 && url[..7].eq_ignore_ascii_case(b"mailto:")) {
        // _deep_replace：なくなるまで繰り返す
        loop {
            let mut total = 0;
            for pat in [b"%0d", b"%0a", b"%0D", b"%0A"] {
                let (next, n) = str_replace(&url, pat, b"");
                url = next;
                total += n;
            }
            if total == 0 {
                break;
            }
        }
    }
    let mut url = replace(&url, b";//", b"://");
    let php_prefix = {
        let n = url
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'-')
            .count();
        n > 0 && url[n..].len() >= 4 && url[n..n + 4].eq_ignore_ascii_case(b".php")
    };
    // _deep_replace で空になっていると $url[0] は ""（警告つき）なので、http:// が付く
    if !url.contains(&b':') && !matches!(url.first(), Some(b'/' | b'#' | b'?')) && !php_prefix {
        url = [b"http://".as_slice(), &url].concat();
    }

    if url.contains(&b'[') || url.contains(&b']') {
        let parsed = wp_parse_url(&url);
        let mut front = Vec::new();
        let p = parsed.unwrap_or_default();
        if let Some(scheme) = &p.scheme {
            front.extend_from_slice(scheme);
            front.extend_from_slice(b"://");
        } else if url.first() == Some(&b'/') {
            front.extend_from_slice(b"//");
        }
        if let Some(user) = &p.user {
            front.extend_from_slice(user);
        }
        if let Some(pass) = &p.pass {
            front.push(b':');
            front.extend_from_slice(pass);
        }
        if p.user.is_some() || p.pass.is_some() {
            front.push(b'@');
        }
        if let Some(host) = &p.host {
            front.extend_from_slice(host);
        }
        if let Some(port) = p.port {
            front.extend_from_slice(format!(":{port}").as_bytes());
        }
        let end_dirty = replace(&url, &front, b"");
        let end_clean = replace(&replace(&end_dirty, b"[", b"%5B"), b"]", b"%5D");
        url = replace(&url, &end_dirty, &end_clean);
    }

    if url.first() == Some(&b'/') {
        return url;
    }
    let good = kses_bad_protocol(&url, flavor);
    if !good.eq_ignore_ascii_case(&url) {
        return Vec::new();
    }
    good
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_like_php() {
        // 期待値は PHP 8.3 の parse_url
        let u = parse_url(b"http://user:pw@[::1]:8080/p?q#f").unwrap();
        assert_eq!(u.scheme.as_deref(), Some(b"http".as_slice()));
        assert_eq!(u.user.as_deref(), Some(b"user".as_slice()));
        assert_eq!(u.pass.as_deref(), Some(b"pw".as_slice()));
        assert_eq!(u.host.as_deref(), Some(b"[::1]".as_slice()));
        assert_eq!(u.port, Some(8080));
        assert_eq!(parse_url(b"http:///x"), None);
        assert_eq!(parse_url(b"example.com:80").unwrap().port, Some(80));
    }

    #[test]
    fn sanitize_url_by_version() {
        // 期待値は各版のコードを写した PHP の参照実装の結果
        let old = UrlFlavor {
            ltrim: false,
            sms: false,
            irc6_ircs: false,
            terminate_colon: false,
            colon_entity: false,
            http_fast_path: false,
        };
        let l = UrlFlavor::LATEST;
        assert_eq!(sanitize_url(b"sms:123", l), b"sms:123");
        assert_eq!(sanitize_url(b"sms:123", old), b"");
        assert_eq!(sanitize_url(b"ircs://a.b", l), b"ircs://a.b");
        assert_eq!(sanitize_url(b"ircs://a.b", old), b"");
        assert_eq!(sanitize_url(b" /cat", l), b"/cat");
        assert_eq!(sanitize_url(b" /cat", old), b"http://%20/cat");
        // 6.2 より前は http:// で始まっても &#58 に ; を足す（5.3 から）
        let mid = UrlFlavor {
            http_fast_path: false,
            ..l
        };
        assert_eq!(
            sanitize_url(b"http://a.com/?x=&#58", l),
            b"http://a.com/?x=&#58"
        );
        assert_eq!(sanitize_url(b"http://a.com/?x=&#58", mid), b"");
    }
}
