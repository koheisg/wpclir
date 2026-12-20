//! WordPress 7.2 の wp_kses（HTML API で読む版、wp-includes/kses.php の wp_sanitize_html_kses）を
//! PHP なしで移したもの。
//!
//! sanitize_option が date_format などに使う wp_kses_data( strip_tags( $value ) ) のためのもの。
//! 7.2 の default-filters.php が wp_kses_force_legacy_parser を false にするので、wp_kses は
//! この版で動く。pre_kses の既定のフィルター（wp_pre_kses_less_than と
//! wp_pre_kses_block_attributes）は、この版では何もしない。
//!
//! 許すタグは $allowedtags だけなので、TEMPLATE、SVG と MathML、SCRIPT などの特別な要素、
//! PRE は出力されない。それでも、出力を打ち切る条件と、名前空間による読み方の違いは WordPress と
//! 同じに追う。
//!
//! ブロック区切りコメントは属性を再帰的にサニタイズし、開いたままのブロックを閉じる。

use crate::html::{normalize_text, read_character_reference};
use crate::kses_legacy::{ALLOWED_TAGS, URI_ATTRIBUTES, decode_attribute};
use crate::serialized::{Key, Value};
use crate::url::{self, UrlFlavor};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ns {
    Html,
    Svg,
    Math,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ready,
    Complete,
    Incomplete,
    Tag,
    Text,
    Cdata,
    Comment,
    Doctype,
    Presumptuous,
    Funky,
    Pi,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CommentType {
    Html,
    Abrupt,
    Invalid,
    CdataLookalike,
    PiLookalike,
}

/// WP_HTML_Attribute_Token
#[derive(Clone, Debug)]
struct Attr {
    /// 小文字にして NUL を U+FFFD にした名前
    name: Vec<u8>,
    value_start: usize,
    value_len: usize,
    start: usize,
    len: usize,
    is_true: bool,
}

enum AttrValue {
    True,
    Str(Vec<u8>),
}

/// HTML の空白（" \t\f\r\n"）
fn is_html_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | 0x0c | b'\r' | b'\n')
}

fn find_from(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn find_byte(hay: &[u8], from: usize, c: u8) -> Option<usize> {
    hay.get(from..)?
        .iter()
        .position(|&x| x == c)
        .map(|p| from + p)
}

/// strspn( $s, $set, $from )
fn span(s: &[u8], from: usize, f: impl Fn(u8) -> bool) -> usize {
    s.get(from..)
        .map_or(0, |r| r.iter().take_while(|&&c| f(c)).count())
}

/// NUL を U+FFFD にする
fn nul_to_fffd(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for &c in s {
        if c == 0 {
            out.extend_from_slice("\u{FFFD}".as_bytes());
        } else {
            out.push(c);
        }
    }
    out
}

/// "\r\n" と "\r" を "\n" にする
fn newlines_to_lf(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\r' {
            out.push(b'\n');
            if s.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
        } else {
            out.push(s[i]);
        }
        i += 1;
    }
    out
}

/// WP_HTML_Tag_Processor のうち、wp_sanitize_html_kses が使うところ（7.2.0）。
/// 特別な要素の開始タグはいつも要素になる（inserts_special_atomic_elements が true のまま。
/// TEMPLATE は許さないので、その中に開始タグを書くことがない）。
struct Tokenizer<'a> {
    html: &'a [u8],
    at: usize,
    ns: Ns,
    state: State,
    token_start: usize,
    token_len: usize,
    tag_name_start: Option<usize>,
    tag_name_len: usize,
    text_start: usize,
    text_len: usize,
    closing: bool,
    self_closing: bool,
    attrs: Vec<Attr>,
    comment_type: Option<CommentType>,
}

impl<'a> Tokenizer<'a> {
    fn new(html: &'a [u8]) -> Self {
        Tokenizer {
            html,
            at: 0,
            ns: Ns::Html,
            state: State::Ready,
            token_start: 0,
            token_len: 0,
            tag_name_start: None,
            tag_name_len: 0,
            text_start: 0,
            text_len: 0,
            closing: false,
            self_closing: false,
            attrs: Vec::new(),
            comment_type: None,
        }
    }

    fn after_tag(&mut self) {
        self.token_start = 0;
        self.token_len = 0;
        self.self_closing = false;
        self.tag_name_start = None;
        self.tag_name_len = 0;
        self.text_start = 0;
        self.text_len = 0;
        self.closing = false;
        self.attrs.clear();
        self.comment_type = None;
    }

    /// base_class_next_token
    fn next_token(&mut self) -> bool {
        let was_at = self.at;
        self.after_tag();
        if matches!(self.state, State::Complete | State::Incomplete) {
            return false;
        }
        self.state = State::Ready;
        let len = self.html.len();
        if self.at >= len {
            self.state = State::Complete;
            return false;
        }
        if !self.parse_next_tag() {
            if self.state == State::Incomplete {
                self.at = was_at;
            }
            return false;
        }
        if self.state != State::Tag {
            return true;
        }
        while self.parse_next_attribute() {}
        if self.state == State::Incomplete || self.at >= len {
            self.state = State::Incomplete;
            self.at = was_at;
            return false;
        }
        let Some(tag_ends_at) = find_byte(self.html, self.at, b'>') else {
            self.state = State::Incomplete;
            self.at = was_at;
            return false;
        };
        self.state = State::Tag;
        self.at = tag_ends_at + 1;
        self.token_len = self.at - self.token_start;

        let name_start = self.tag_name_start.unwrap_or(0);
        if self.closing
            || self.ns != Ns::Html
            || !b"iIlLnNpPsStTxX".contains(&self.html[name_start])
        {
            return true;
        }
        let tag_name = self.tag();
        if tag_name == b"LISTING" || tag_name == b"PRE" {
            return true;
        }
        let saved_name = (self.tag_name_start, self.tag_name_len);
        let tag_ends_at = self.token_start + self.token_len;
        let saved_self_closing = self.self_closing;
        let saved_attrs = std::mem::take(&mut self.attrs);
        let found = match tag_name.as_slice() {
            b"SCRIPT" => self.skip_script_data(),
            b"TEXTAREA" | b"TITLE" | b"IFRAME" | b"NOEMBED" | b"NOFRAMES" | b"STYLE" | b"XMP" => {
                self.skip_rcdata(&tag_name)
            }
            _ => {
                self.attrs = saved_attrs;
                return true;
            }
        };
        if !found {
            self.state = State::Incomplete;
            self.at = was_at;
            return false;
        }
        self.token_start = was_at;
        self.token_len = self.at - self.token_start;
        self.text_start = tag_ends_at;
        self.text_len = self.tag_name_start.unwrap_or(0) - self.text_start;
        (self.tag_name_start, self.tag_name_len) = saved_name;
        self.self_closing = saved_self_closing;
        self.attrs = saved_attrs;
        true
    }

    /// skip_rcdata（skip_rawtext も同じ）
    fn skip_rcdata(&mut self, tag_name: &[u8]) -> bool {
        let html = self.html;
        let doc_length = html.len();
        let tag_length = tag_name.len();
        let mut at = self.at;
        'outer: while at < doc_length {
            let Some(p) = find_from(html, at, b"</") else {
                self.tag_name_start = None;
                return false;
            };
            at = p;
            self.tag_name_start = Some(at);
            if at + 2 + tag_length >= doc_length {
                return false;
            }
            at += 2;
            for i in 0..tag_length {
                if html[at + i].to_ascii_uppercase() != tag_name[i] {
                    at += i;
                    continue 'outer;
                }
            }
            at += tag_length;
            self.at = at;
            if at >= doc_length {
                return false;
            }
            let c = html[at];
            if !is_html_space(c) && c != b'/' && c != b'>' {
                continue;
            }
            while self.parse_next_attribute() {}
            at = self.at;
            if at >= doc_length {
                return false;
            }
            if html[at] == b'>' {
                self.at = at + 1;
                return true;
            }
            if at + 1 >= doc_length {
                return false;
            }
            if html[at] == b'/' && html[at + 1] == b'>' {
                self.at = at + 2;
                return true;
            }
        }
        false
    }

    /// skip_script_data
    fn skip_script_data(&mut self) -> bool {
        #[derive(PartialEq)]
        enum S {
            Unescaped,
            Escaped,
            DoubleEscaped,
        }
        let mut state = S::Unescaped;
        let html = self.html;
        let doc_length = html.len();
        let mut at = self.at;
        while at < doc_length {
            at += span(html, at, |c| c != b'-' && c != b'<');
            if at + 8 >= doc_length {
                return false;
            }
            if html[at] == b'-' && html[at + 1] == b'-' && html[at + 2] == b'>' {
                at += 3;
                state = S::Unescaped;
                continue;
            }
            let was = html[at];
            at += 1;
            if was != b'<' {
                continue;
            }
            if state == S::Unescaped
                && html[at] == b'!'
                && html[at + 1] == b'-'
                && html[at + 2] == b'-'
            {
                at += 3;
                at += span(html, at, |c| c == b'-');
                if at < doc_length && html[at] == b'>' {
                    at += 1;
                    continue;
                }
                state = S::Escaped;
                continue;
            }
            let mut closer_potentially_starts_at = 0;
            let is_closing = if html[at] == b'/' {
                closer_potentially_starts_at = at - 1;
                at += 1;
                true
            } else {
                false
            };
            if !html[at..at + 6].eq_ignore_ascii_case(b"script") {
                continue;
            }
            at += 6;
            let c = html[at];
            if c != b'>' && !is_html_space(c) && c != b'/' {
                continue;
            }
            if state == S::Escaped && !is_closing {
                state = S::DoubleEscaped;
                continue;
            }
            if state == S::DoubleEscaped && is_closing {
                state = S::Escaped;
                continue;
            }
            if is_closing {
                self.at = at;
                self.tag_name_start = Some(closer_potentially_starts_at);
                if self.at >= doc_length {
                    return false;
                }
                while self.parse_next_attribute() {}
                if self.at >= doc_length {
                    return false;
                }
                if html[self.at] == b'>' {
                    self.at += 1;
                    return true;
                }
            }
            at += 1;
        }
        false
    }

    /// parse_next_tag
    fn parse_next_tag(&mut self) -> bool {
        let html = self.html;
        let doc_length = html.len();
        let was_at = self.at;
        let mut at = was_at;
        let incomplete = |s: &mut Self| {
            s.state = State::Incomplete;
            false
        };
        while at < doc_length {
            let Some(p) = find_byte(html, at, b'<') else {
                break;
            };
            at = p;
            if at > was_at {
                let next_ok = html
                    .get(at + 1)
                    .is_some_and(|&c| c.is_ascii_alphabetic() || matches!(c, b'!' | b'/' | b'?'));
                if !next_ok {
                    at += 1;
                    continue;
                }
                self.state = State::Text;
                self.token_start = was_at;
                self.token_len = at - was_at;
                self.text_start = was_at;
                self.text_len = self.token_len;
                self.at = at;
                return true;
            }
            self.token_start = at;
            if at + 1 < doc_length && html[at + 1] == b'/' {
                self.closing = true;
                at += 1;
            } else {
                self.closing = false;
            }
            let prefix = span(html, at + 1, |c| c.is_ascii_alphabetic());
            if prefix > 0 {
                at += 1;
                self.state = State::Tag;
                self.tag_name_start = Some(at);
                self.tag_name_len = prefix
                    + span(html, at + prefix, |c| {
                        !is_html_space(c) && c != b'/' && c != b'>'
                    });
                self.at = at + self.tag_name_len;
                return true;
            }
            if at + 1 >= doc_length {
                return incomplete(self);
            }
            if !self.closing && html[at + 1] == b'!' {
                if html[at + 2..].starts_with(b"--") {
                    let mut closer_at = at + 4;
                    if doc_length <= closer_at {
                        return incomplete(self);
                    }
                    let span_of_dashes = span(html, closer_at, |c| c == b'-');
                    if doc_length <= span_of_dashes + closer_at {
                        return incomplete(self);
                    }
                    if html[closer_at + span_of_dashes] == b'>' {
                        self.state = State::Comment;
                        self.comment_type = Some(CommentType::Abrupt);
                        self.token_len = closer_at + span_of_dashes + 1 - self.token_start;
                        if span_of_dashes >= 2 {
                            self.comment_type = Some(CommentType::Html);
                            self.text_start = self.token_start + 4;
                            self.text_len = span_of_dashes - 2;
                        }
                        self.at = closer_at + span_of_dashes + 1;
                        return true;
                    }
                    closer_at -= 1;
                    loop {
                        closer_at += 1;
                        if closer_at >= doc_length {
                            break;
                        }
                        let Some(p) = find_from(html, closer_at, b"--") else {
                            return incomplete(self);
                        };
                        closer_at = p;
                        if closer_at + 2 < doc_length && html[closer_at + 2] == b'>' {
                            self.state = State::Comment;
                            self.comment_type = Some(CommentType::Html);
                            self.token_len = closer_at + 3 - self.token_start;
                            self.text_start = self.token_start + 4;
                            self.text_len = closer_at - self.text_start;
                            self.at = closer_at + 3;
                            return true;
                        }
                        if closer_at + 3 < doc_length
                            && html[closer_at + 2] == b'!'
                            && html[closer_at + 3] == b'>'
                        {
                            self.state = State::Comment;
                            self.comment_type = Some(CommentType::Html);
                            self.token_len = closer_at + 4 - self.token_start;
                            self.text_start = self.token_start + 4;
                            self.text_len = closer_at - self.text_start;
                            self.at = closer_at + 4;
                            return true;
                        }
                    }
                }
                if doc_length > at + 8 && html[at + 2..at + 9].eq_ignore_ascii_case(b"DOCTYPE") {
                    let Some(closer_at) = find_byte(html, at + 9, b'>') else {
                        return incomplete(self);
                    };
                    self.state = State::Doctype;
                    self.token_len = closer_at + 1 - self.token_start;
                    self.text_start = self.token_start + 9;
                    self.text_len = closer_at - self.text_start;
                    self.at = closer_at + 1;
                    return true;
                }
                if self.ns != Ns::Html && doc_length > at + 8 && &html[at + 2..at + 9] == b"[CDATA["
                {
                    let Some(closer_at) = find_from(html, at + 9, b"]]>") else {
                        return incomplete(self);
                    };
                    self.state = State::Cdata;
                    self.text_start = at + 9;
                    self.text_len = closer_at - self.text_start;
                    self.token_len = closer_at + 3 - self.token_start;
                    self.at = closer_at + 3;
                    return true;
                }
                let Some(closer_at) = find_byte(html, at + 1, b'>') else {
                    return incomplete(self);
                };
                self.state = State::Comment;
                self.comment_type = Some(CommentType::Invalid);
                self.token_len = closer_at + 1 - self.token_start;
                self.text_start = self.token_start + 2;
                self.text_len = closer_at - self.text_start;
                self.at = closer_at + 1;
                let ts = self.token_start;
                if self.token_len >= 10
                    && &html[ts + 2..ts + 9] == b"[CDATA["
                    && html[closer_at - 1] == b']'
                    && html[closer_at - 2] == b']'
                {
                    self.comment_type = Some(CommentType::CdataLookalike);
                    self.text_start += 7;
                    self.text_len -= 9;
                }
                return true;
            }
            if html[at + 1] == b'>' {
                if !self.closing {
                    at += 1;
                    continue;
                }
                self.state = State::Presumptuous;
                self.token_len = at + 2 - self.token_start;
                self.at = at + 2;
                return true;
            }
            if !self.closing && html[at + 1] == b'?' {
                let Some(closer_at) = find_byte(html, at + 2, b'>') else {
                    return incomplete(self);
                };
                let target_at = at + 2;
                let mut target_length = 0;
                let first_char = html[target_at];
                if first_char.is_ascii_alphabetic() || first_char == b'_' {
                    target_length = 1 + span(html, target_at + 1, |c| {
                        c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
                    });
                }
                let target = &html[target_at..target_at + target_length];
                let is_valid_pi = target_length != 0
                    && b" \t\x0c\r\n?>".contains(&html[target_at + target_length])
                    && !target.eq_ignore_ascii_case(b"xml")
                    && !target.eq_ignore_ascii_case(b"xml-stylesheet");
                if is_valid_pi {
                    let mut data_at = target_at + target_length;
                    data_at += span(html, data_at, is_html_space);
                    let mut data_length = closer_at as isize - data_at as isize;
                    if data_length > 0 && html[closer_at - 1] == b'?' {
                        data_length -= 1;
                    }
                    self.state = State::Pi;
                    self.tag_name_start = Some(target_at);
                    self.tag_name_len = target_length;
                    self.token_len = closer_at + 1 - self.token_start;
                    self.text_start = data_at;
                    self.text_len = data_length.max(0) as usize;
                    self.at = closer_at + 1;
                    return true;
                }
                self.state = State::Comment;
                self.comment_type = Some(CommentType::Invalid);
                self.token_len = closer_at + 1 - self.token_start;
                self.text_start = self.token_start + 2;
                self.text_len = closer_at - self.text_start;
                self.at = closer_at + 1;
                if self.token_len >= 5 && html[closer_at - 1] == b'?' {
                    let ts = self.token_start;
                    let comment_text = &html[ts + 2..ts + self.token_len - 2];
                    let mut pi_target_length = span(comment_text, 0, |c| {
                        c.is_ascii_alphabetic() || matches!(c, b':' | b'_')
                    });
                    if pi_target_length > 0 {
                        pi_target_length += span(comment_text, pi_target_length, |c| {
                            c.is_ascii_alphanumeric() || matches!(c, b':' | b'_' | b'-' | b'.')
                        });
                        self.comment_type = Some(CommentType::PiLookalike);
                        self.tag_name_start = Some(ts + 2);
                        self.tag_name_len = pi_target_length;
                        self.text_start += pi_target_length;
                        self.text_len -= pi_target_length + 1;
                    }
                }
                return true;
            }
            if self.closing {
                if at + 3 > doc_length {
                    return incomplete(self);
                }
                let Some(closer_at) = find_byte(html, at + 2, b'>') else {
                    return incomplete(self);
                };
                self.state = State::Funky;
                self.token_len = closer_at + 1 - self.token_start;
                self.text_start = self.token_start + 2;
                self.text_len = closer_at - self.text_start;
                self.at = closer_at + 1;
                return true;
            }
            at += 1;
        }
        self.state = State::Text;
        self.token_start = was_at;
        self.token_len = doc_length - was_at;
        self.text_start = was_at;
        self.text_len = self.token_len;
        self.at = doc_length;
        true
    }

    /// parse_next_attribute
    fn parse_next_attribute(&mut self) -> bool {
        let html = self.html;
        let doc_length = html.len();
        let skipped = span(html, self.at, |c| is_html_space(c) || c == b'/');
        self.at += skipped;
        if self.at >= doc_length {
            self.state = State::Incomplete;
            return false;
        }
        if html[self.at] == b'>' {
            if skipped > 0 && html[self.at - 1] == b'/' {
                self.self_closing = true;
            }
            return false;
        }
        let not_name = |c: u8| c == b'=' || c == b'/' || c == b'>' || is_html_space(c);
        let name_length = if html[self.at] == b'=' {
            1 + span(html, self.at + 1, |c| !not_name(c))
        } else {
            span(html, self.at, |c| !not_name(c))
        };
        if name_length == 0 || self.at + name_length >= doc_length {
            return false;
        }
        let attribute_start = self.at;
        let attribute_name = &html[attribute_start..attribute_start + name_length];
        self.at += name_length;
        self.at += span(html, self.at, is_html_space);
        if self.at >= doc_length {
            self.state = State::Incomplete;
            return false;
        }
        let has_value = html[self.at] == b'=';
        let (value_start, value_length, attribute_end);
        if has_value {
            self.at += 1;
            self.at += span(html, self.at, is_html_space);
            if self.at >= doc_length {
                self.state = State::Incomplete;
                return false;
            }
            match html[self.at] {
                q @ (b'\'' | b'"') => {
                    value_start = self.at + 1;
                    let end_quote_at = find_byte(html, value_start, q).unwrap_or(doc_length);
                    value_length = end_quote_at - value_start;
                    attribute_end = end_quote_at + 1;
                    self.at = attribute_end;
                }
                _ => {
                    value_start = self.at;
                    value_length = span(html, value_start, |c| c != b'>' && !is_html_space(c));
                    attribute_end = value_start + value_length;
                    self.at = attribute_end;
                }
            }
        } else {
            value_start = self.at;
            value_length = 0;
            attribute_end = attribute_start + name_length;
        }
        if attribute_end >= doc_length {
            self.state = State::Incomplete;
            return false;
        }
        if self.closing {
            return true;
        }
        let comparable = nul_to_fffd(attribute_name).to_ascii_lowercase();
        if !self.attrs.iter().any(|a| a.name == comparable) {
            self.attrs.push(Attr {
                name: comparable,
                value_start,
                value_len: value_length,
                start: attribute_start,
                len: attribute_end - attribute_start,
                is_true: !has_value,
            });
        }
        true
    }

    /// get_tag（開始・終了タグのとき。大文字）
    fn tag(&self) -> Vec<u8> {
        match self.tag_name_start {
            Some(s) => nul_to_fffd(&self.html[s..s + self.tag_name_len]).to_ascii_uppercase(),
            None => Vec::new(),
        }
    }

    /// get_token_name（タグ以外は "#text" などの名前）
    fn token_name(&self) -> Vec<u8> {
        match self.state {
            State::Tag => self.tag(),
            State::Text => b"#text".to_vec(),
            State::Cdata => b"#cdata-section".to_vec(),
            State::Comment => b"#comment".to_vec(),
            State::Doctype => b"html".to_vec(),
            State::Presumptuous => b"#presumptuous-tag".to_vec(),
            State::Funky => b"#funky-comment".to_vec(),
            State::Pi => b"#processing-instruction".to_vec(),
            _ => Vec::new(),
        }
    }

    /// is_tag_closer（</br> は開始タグとして扱う）
    fn is_closer(&self) -> bool {
        self.state == State::Tag && self.closing && self.tag() != b"BR"
    }

    fn has_self_closing_flag(&self) -> bool {
        self.state == State::Tag && self.self_closing
    }

    /// get_attribute
    fn attribute(&self, name: &[u8]) -> Option<AttrValue> {
        if self.state != State::Tag {
            return None;
        }
        let a = self.attrs.iter().find(|a| a.name == name)?;
        if a.is_true {
            return Some(AttrValue::True);
        }
        let raw = &self.html[a.value_start..a.value_start + a.value_len];
        Some(AttrValue::Str(decode_attribute(&nul_to_fffd(
            &newlines_to_lf(raw),
        ))))
    }

    /// get_modifiable_text（コメント、CDATA、ファンキーコメントのとき。文字参照は戻さない）
    fn comment_text(&self) -> Vec<u8> {
        if self.text_len == 0 {
            return Vec::new();
        }
        let raw = &self.html[self.text_start..self.text_start + self.text_len];
        nul_to_fffd(&newlines_to_lf(raw))
    }

    /// could_escape_foreign_content
    fn could_escape_foreign_content(
        &self,
        in_mathml_tip: bool,
        in_svg_hip: bool,
        annotation_xml_depth: usize,
    ) -> bool {
        let name = self.tag();
        let is_closer = self.is_closer();
        let self_closing = !is_closer && self.has_self_closing_flag();
        if !is_closer && in_svg_hip {
            return true;
        }
        if !is_closer && in_mathml_tip {
            return !(self_closing && (name == b"MGLYPH" || name == b"MALIGNMARK"));
        }
        if !is_closer
            && name == b"FONT"
            && (self.attribute(b"color").is_some()
                || self.attribute(b"face").is_some()
                || self.attribute(b"size").is_some())
        {
            return true;
        }
        const BREAKOUT: &[&[u8]] = &[
            b"B",
            b"BIG",
            b"BLOCKQUOTE",
            b"BODY",
            b"BR",
            b"CENTER",
            b"CODE",
            b"DD",
            b"DIV",
            b"DL",
            b"DT",
            b"EM",
            b"EMBED",
            b"H1",
            b"H2",
            b"H3",
            b"H4",
            b"H5",
            b"H6",
            b"HEAD",
            b"HR",
            b"I",
            b"IMG",
            b"LI",
            b"LISTING",
            b"MENU",
            b"META",
            b"NOBR",
            b"OL",
            b"P",
            b"PRE",
            b"RUBY",
            b"S",
            b"SMALL",
            b"SPAN",
            b"STRONG",
            b"STRIKE",
            b"SUB",
            b"SUP",
            b"TABLE",
            b"TT",
            b"U",
            b"UL",
            b"VAR",
        ];
        if (!is_closer && BREAKOUT.contains(&name.as_slice()))
            || (is_closer && (name == b"BR" || name == b"P"))
        {
            return true;
        }
        if self.ns == Ns::Math && !is_closer && !self_closing {
            if name == b"ANNOTATION-XML"
                && let Some(AttrValue::Str(enc)) = self.attribute(b"encoding")
                && (enc.eq_ignore_ascii_case(b"text/html")
                    || enc.eq_ignore_ascii_case(b"application/xhtml+xml"))
            {
                return true;
            }
            if name == b"SVG" && annotation_xml_depth > 0 {
                return true;
            }
        }
        false
    }
}

/// WP_Block_Processor の区切り種別（OPENER / CLOSER / VOID）。
/// 閉じフラグ（`/`）と自己完結フラグ（`/-->`）の両方があるときは仕様どおり Void になる。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BlockDelimiterType {
    Opener,
    Closer,
    Void,
}

/// 1 つの HTML コメントから WP_Block_Processor が認識するブロック区切り。
#[derive(Clone, PartialEq, Eq, Debug)]
struct BlockDelimiter<'a> {
    /// 入力中の名前部分（名前空間ありなら "ns/name"、なければ "name"）。ASCII のみ。
    raw_type: &'a str,
    delimiter_type: BlockDelimiterType,
    has_closing_flag: bool,
    /// 属性 JSON の生スライス（"{...}"）。CLOSER に付いた JSON も解析結果としては保持する。
    json_span: Option<&'a [u8]>,
    /// 先頭から `-->` 直後までのバイト長
    matched_len: usize,
}

impl<'a> BlockDelimiter<'a> {
    /// WP_Block_Processor::get_block_type() と同じ完全名（暗黙の名前空間は "core/"）。
    fn block_type(&self) -> String {
        if self.raw_type.contains('/') {
            self.raw_type.to_string()
        } else {
            format!("core/{}", self.raw_type)
        }
    }

    /// wp_sanitize_html_kses が出力に使う短い名前（"core/" を省く）。
    fn implicit_block_type(&self) -> &'a str {
        self.raw_type.strip_prefix("core/").unwrap_or(self.raw_type)
    }

    /// WP_Block_Processor::opens_block()（!is_html() のとき）と同じ。
    fn opens_block(&self) -> bool {
        self.delimiter_type != BlockDelimiterType::Closer
    }

    /// WP_Block_Processor::allocate_and_return_parsed_attributes() の対象になる JSON スライス。
    fn attributes_json(&self) -> Option<&'a [u8]> {
        if self.opens_block() {
            self.json_span
        } else {
            None
        }
    }
}

/// WP_Block_Processor::find_html_comment_end( $comment_starting_at, $search_end )
fn find_block_comment_end(text: &[u8], comment_starting_at: usize) -> usize {
    let search_end = text.len();

    let span_of_dashes = span(text, comment_starting_at + 2, |c| c == b'-');
    if comment_starting_at + 2 + span_of_dashes < search_end
        && text[comment_starting_at + 2 + span_of_dashes] == b'>'
    {
        return comment_starting_at + 2 + span_of_dashes + 1;
    }

    let mut now_at = comment_starting_at + 4;
    while now_at < search_end {
        let Some(dashes_at) = find_from(text, now_at, b"--") else {
            return search_end;
        };
        let mut closer_must_be_at = dashes_at + 2 + span(text, dashes_at + 2, |c| c == b'-');
        if closer_must_be_at < search_end && text[closer_must_be_at] == b'!' {
            closer_must_be_at += 1;
        }
        if closer_must_be_at < search_end && text[closer_must_be_at] == b'>' {
            return closer_must_be_at + 1;
        }
        now_at = closer_must_be_at;
    }

    search_end
}

fn is_block_name_char(c: u8) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_'
}

/// `new WP_Block_Processor( $comment )` に対して `$p->next_token() && ! $p->is_html()` が
/// 真になるかどうかの判定と、そのときの区切り情報の取り出し。
fn parse_block_delimiter(comment: &[u8]) -> Option<BlockDelimiter<'_>> {
    let end = comment.len();
    if !comment.starts_with(b"<!--") {
        return None;
    }

    let opening_ws_at = 4;
    if opening_ws_at >= end {
        return None;
    }
    let opening_ws_len = span(comment, opening_ws_at, is_html_space);
    let mut wp_prefix_at = opening_ws_at + opening_ws_len;
    if wp_prefix_at >= end || opening_ws_len == 0 {
        return None;
    }

    let has_closer = if comment[wp_prefix_at] == b'/' {
        wp_prefix_at += 1;
        true
    } else {
        false
    };

    if comment.get(wp_prefix_at..wp_prefix_at + 3) != Some(b"wp:") {
        return None;
    }

    let namespace_at = wp_prefix_at + 3;
    if namespace_at >= end || !comment[namespace_at].is_ascii_lowercase() {
        return None;
    }

    let namespace_len = 1 + span(comment, namespace_at + 1, is_block_name_char);
    let separator_at = namespace_at + namespace_len;
    if separator_at >= end {
        return None;
    }

    let (name_at, name_len) = if comment[separator_at] == b'/' {
        let name_at = separator_at + 1;
        if name_at >= end || !comment[name_at].is_ascii_lowercase() {
            return None;
        }
        let name_len = 1 + span(comment, name_at + 1, is_block_name_char);
        (name_at, name_len)
    } else {
        (namespace_at, namespace_len)
    };

    let after_name_ws_at = name_at + name_len;
    if after_name_ws_at >= end {
        return None;
    }
    let after_name_ws_len = span(comment, after_name_ws_at, is_html_space);
    let json_at = after_name_ws_at + after_name_ws_len;
    if json_at >= end || after_name_ws_len == 0 {
        return None;
    }

    let has_json = comment[json_at] == b'{';
    let after_comment_end = find_block_comment_end(comment, 0);
    if after_comment_end >= end && !comment.ends_with(b"-->") && !comment.ends_with(b"--!>") {
        return None;
    }
    if after_comment_end < 3 || comment[after_comment_end - 2] == b'!' {
        return None;
    }

    let comment_closing_at = after_comment_end - 3;
    let (has_void_flag, void_flag_len) =
        if comment_closing_at > 0 && comment[comment_closing_at - 1] == b'/' {
            (true, 1)
        } else {
            (false, 0)
        };

    let limit = comment_closing_at.saturating_sub(void_flag_len);
    let json_span = if !has_json {
        if after_name_ws_at + after_name_ws_len != limit {
            return None;
        }
        None
    } else {
        let mut json_len = 0;
        let mut after_json_ws_len = 0;
        for char_at in (json_at + 1..limit).rev() {
            let ch = comment[char_at];
            if is_html_space(ch) {
                after_json_ws_len += 1;
            } else if ch == b'}' {
                json_len = char_at - json_at + 1;
                break;
            } else {
                return None;
            }
        }
        if json_len == 0 || after_json_ws_len == 0 {
            return None;
        }
        Some(&comment[json_at..json_at + json_len])
    };

    let delimiter_type = if has_void_flag {
        BlockDelimiterType::Void
    } else if has_closer {
        BlockDelimiterType::Closer
    } else {
        BlockDelimiterType::Opener
    };

    let raw_type = std::str::from_utf8(&comment[namespace_at..name_at + name_len])
        .expect("block type is ASCII");

    Some(BlockDelimiter {
        raw_type,
        delimiter_type,
        has_closing_flag: has_closer,
        json_span,
        matched_len: after_comment_end,
    })
}

/// PHP の連想配列への代入。既存キーの位置を保持する。
fn block_array_set(items: &mut Vec<(Key, Value)>, key: Key, value: Value) {
    if let Some(entry) = items.iter_mut().find(|(k, _)| *k == key) {
        entry.1 = value;
    } else {
        items.push((key, value));
    }
}

fn block_key(s: Vec<u8>) -> Key {
    crate::serialized::numeric_key(&s).map_or(Key::Str(s), Key::Int)
}

/// json_decode(..., 512, JSON_OBJECT_AS_ARRAY | JSON_INVALID_UTF8_SUBSTITUTE)。
/// serde_json の既定の深さ 128 に制限されないよう、コンテナだけここで読む。
struct BlockJson<'a> {
    text: &'a [u8],
    at: usize,
}

impl BlockJson<'_> {
    fn ws(&mut self) {
        self.at += span(self.text, self.at, |c| {
            matches!(c, b' ' | b'\t' | b'\r' | b'\n')
        });
    }

    fn string(&mut self) -> Option<Vec<u8>> {
        let start = self.at;
        if self.text.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        while let Some(&c) = self.text.get(self.at) {
            self.at += 1;
            match c {
                b'\\' => self.at += 1,
                b'"' => {
                    return serde_json::from_slice::<String>(&self.text[start..self.at])
                        .ok()
                        .map(String::into_bytes);
                }
                _ => {}
            }
        }
        None
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        self.ws();
        match *self.text.get(self.at)? {
            b'{' | b'[' => {
                // PHP はルートのコンテナも深さに含め、512 未満だけ許す。
                if depth >= 511 {
                    return None;
                }
                let object = self.text[self.at] == b'{';
                let close = if object { b'}' } else { b']' };
                self.at += 1;
                self.ws();
                let mut items = Vec::new();
                if self.text.get(self.at) == Some(&close) {
                    self.at += 1;
                    return Some(Value::Array(items));
                }
                loop {
                    self.ws();
                    let key = if object {
                        let key = block_key(self.string()?);
                        self.ws();
                        if self.text.get(self.at) != Some(&b':') {
                            return None;
                        }
                        self.at += 1;
                        key
                    } else {
                        Key::Int(items.len() as i64)
                    };
                    let value = self.value(depth + 1)?;
                    block_array_set(&mut items, key, value);
                    self.ws();
                    match self.text.get(self.at)? {
                        c if *c == close => {
                            self.at += 1;
                            break;
                        }
                        b',' => self.at += 1,
                        _ => return None,
                    }
                }
                Some(Value::Array(items))
            }
            b'"' => self.string().map(Value::Str),
            _ => {
                let start = self.at;
                self.at += span(self.text, self.at, |c| {
                    !matches!(c, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n')
                });
                let raw = &self.text[start..self.at];
                match raw {
                    b"null" => Some(Value::Null),
                    b"true" => Some(Value::Bool(true)),
                    b"false" => Some(Value::Bool(false)),
                    _ => {
                        static NUMBER: std::sync::OnceLock<regex::Regex> =
                            std::sync::OnceLock::new();
                        let number = NUMBER.get_or_init(|| {
                            regex::Regex::new(
                                r"\A-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?\z",
                            )
                            .expect("JSON number syntax")
                        });
                        let raw = std::str::from_utf8(raw).ok()?;
                        if !number.is_match(raw) {
                            return None;
                        }
                        if !raw.contains(['.', 'e', 'E']) {
                            if let Ok(n) = raw.parse::<i64>() {
                                return Some(Value::Int(n));
                            }
                        }
                        // PHP と同じく範囲外の整数も浮動小数点数にし、INF も保持する。
                        raw.parse::<f64>().ok().map(Value::Float)
                    }
                }
            }
        }
    }
}

fn decode_block_attributes(raw: &[u8]) -> Option<Value> {
    // PHP は不正な UTF-8 シーケンスをバイトごとに U+FFFD へ置換する。
    let mut text = String::new();
    let mut rest = raw;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                text.push_str(s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                text.push_str(std::str::from_utf8(&rest[..valid]).ok()?);
                let bad = e.error_len().unwrap_or(rest.len() - valid);
                for _ in 0..bad {
                    text.push('�');
                }
                rest = &rest[valid + bad..];
            }
        }
    }
    let mut parser = BlockJson {
        text: text.as_bytes(),
        at: 0,
    };
    let value = parser.value(0)?;
    parser.ws();
    (parser.at == parser.text.len() && matches!(value, Value::Array(_))).then_some(value)
}

fn block_empty(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::Int(n) => *n == 0,
        Value::Float(n) => *n == 0.0,
        Value::Str(s) => s.is_empty() || s == b"0",
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// filter_block_kses_value。foreach は元のエントリを走査し、書き込みは同じ配列へ行う。
fn filter_block_attributes(value: Value, template_part: bool, url: UrlFlavor) -> Option<Value> {
    match value {
        Value::Str(s) => kses_data(&s, url).map(Value::Str),
        Value::Array(mut items) => {
            for (key, value) in items.clone() {
                let filtered_key = match &key {
                    Key::Str(s) => block_key(kses_data(s, url)?),
                    key => key.clone(),
                };
                let mut value = filter_block_attributes(value, template_part, url)?;
                if template_part
                    && filtered_key == Key::Str(b"tagName".to_vec())
                    && !block_empty(&value)
                {
                    let allowed = match &value {
                        Value::Str(s) => allowed_attributes(s).is_some(),
                        Value::Array(_) => return None, // PHP の Illegal offset type
                        _ => false,
                    };
                    if !allowed {
                        value = Value::Str(Vec::new());
                    }
                }
                if filtered_key != key {
                    items.retain(|(k, _)| *k != key);
                }
                block_array_set(&mut items, filtered_key, value);
            }
            Some(Value::Array(items))
        }
        value => Some(value),
    }
}

/// PHP の JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE（U+2028/2029 はエスケープ）。
fn block_json(value: &Value, out: &mut String) -> Option<()> {
    match value {
        Value::Array(items) => {
            let list = items
                .iter()
                .enumerate()
                .all(|(i, (k, _))| *k == Key::Int(i as i64));
            out.push(if list { '[' } else { '{' });
            for (i, (key, value)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !list {
                    let key = match key {
                        Key::Int(n) => n.to_string().into_bytes(),
                        Key::Str(s) => s.clone(),
                    };
                    block_json(&Value::Str(key), out)?;
                    out.push(':');
                }
                block_json(value, out)?;
            }
            out.push(if list { ']' } else { '}' });
        }
        Value::Str(s) => {
            let s = std::str::from_utf8(s).ok()?;
            out.push_str(
                &serde_json::to_string(s)
                    .ok()?
                    .replace('\u{2028}', "\\u2028")
                    .replace('\u{2029}', "\\u2029"),
            );
        }
        value => out.push_str(&crate::output::json_encode(value)?),
    }
    Some(())
}

fn serialize_block_attributes(value: &Value) -> Vec<u8> {
    let mut json = String::new();
    if block_json(value, &mut json).is_none() {
        return Vec::new();
    }
    // strtr は同時置換（生成したエスケープを再置換しない）。
    let replacements: &[(&[u8], &[u8])] = &[
        (b"\\\\", b"\\u005c"),
        (b"--", b"\\u002d\\u002d"),
        (b"<", b"\\u003c"),
        (b">", b"\\u003e"),
        (b"&", b"\\u0026"),
        (b"\\\"", b"\\u0022"),
    ];
    let mut out = Vec::new();
    let mut at = 0;
    while at < json.len() {
        if let Some((from, to)) = replacements
            .iter()
            .find(|(from, _)| json.as_bytes()[at..].starts_with(from))
        {
            out.extend_from_slice(to);
            at += from.len();
        } else {
            out.push(json.as_bytes()[at]);
            at += 1;
        }
    }
    out
}

/// 許すタグの属性（なければ None）
fn allowed_attributes(tag: &[u8]) -> Option<&'static [&'static str]> {
    ALLOWED_TAGS
        .iter()
        .find(|(name, _)| name.as_bytes() == tag)
        .map(|(_, attrs)| *attrs)
}

/// wp_kses_data( $content ) を 7.2.0 の wp_sanitize_html_kses で（許すタグは $allowedtags）。
/// template-part の tagName が配列で PHP の型エラーに相当する場合は None。
pub fn kses_data(content: &[u8], url: UrlFlavor) -> Option<Vec<u8>> {
    // 古い版と同じく、使わない C0 制御文字を消す
    let html: Vec<u8> = content
        .iter()
        .copied()
        .filter(|&c| !matches!(c, 0x01..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
        .collect();
    let html = html.as_slice();
    let mut t = Tokenizer::new(html);
    let mut output: Vec<u8> = Vec::new();
    let mut template_depth = 0usize;
    let mut open_blocks: Vec<String> = Vec::new();
    let mut input_special_newline_at: Option<usize> = None;
    // None は PHP_INT_MAX（異なる名前空間に入っていない）
    let mut foreign_content_starts_at: Option<usize> = None;
    let mut foreign_content_stack: Vec<Vec<u8>> = Vec::new();
    let mut math_annotation_xml_depth = 0usize;
    let mut in_mathml_tip = false;
    let mut in_svg_hip = false;

    while t.next_token() {
        let token_name = t.token_name();
        let state = t.state;
        let mut ns = t.ns;
        let is_closer = t.is_closer();
        let (here_start, here_len) = (t.token_start, t.token_len);
        let name = token_name.as_slice();

        if !is_closer && ns == Ns::Html && (name == b"PRE" || name == b"LISTING") {
            input_special_newline_at = Some(here_start + here_len);
        }
        if name == b"NOSCRIPT" && !is_closer {
            break;
        }
        if name == b"FRAMESET" && ns == Ns::Html {
            continue;
        }
        if name == b"PLAINTEXT" && ns == Ns::Html && !is_closer {
            if template_depth > 0 {
                break;
            }
            // 残りはすべて文字として書く（PRE を書かないので、先頭の改行の扱いはない）
            let rest = &html[here_start + here_len..];
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    0 => output.extend_from_slice("\u{FFFD}".as_bytes()),
                    b'\r' => {
                        output.push(b'\n');
                        if rest.get(i + 1) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'<' => output.extend_from_slice(b"&lt;"),
                    b'&' => output.extend_from_slice(b"&amp;"),
                    b'>' => output.extend_from_slice(b"&gt;"),
                    c => output.push(c),
                }
                i += 1;
            }
            break;
        }

        let in_text_integration_point = in_mathml_tip || (!is_closer && in_svg_hip);
        let is_svg_or_math = name == b"MATH" || name == b"SVG";
        let has_self_closing_flag = !is_closer && t.has_self_closing_flag();
        if is_svg_or_math && !is_closer && ns == Ns::Html {
            t.ns = if name == b"SVG" { Ns::Svg } else { Ns::Math };
            ns = t.ns;
        }

        if ns != Ns::Html && state == State::Tag {
            if is_closer {
                match foreign_content_stack.pop() {
                    Some(open) if open == name => {
                        if ns == Ns::Math && open == b"ANNOTATION-XML" {
                            math_annotation_xml_depth = math_annotation_xml_depth.saturating_sub(1);
                        }
                    }
                    _ => break,
                }
                if foreign_content_stack.is_empty() {
                    foreign_content_starts_at = None;
                }
            } else {
                if foreign_content_stack.is_empty() {
                    foreign_content_starts_at = Some(output.len());
                }
                foreign_content_stack.push(token_name.clone());
                if ns == Ns::Math && name == b"ANNOTATION-XML" {
                    math_annotation_xml_depth += 1;
                }
            }
        }

        if name == b"TEMPLATE" && ns == Ns::Html && !is_closer {
            template_depth += 1;
        }

        // TEMPLATE、SVG、MATH は許さないので、その中は書かない
        let skip_token = template_depth > 0 || !foreign_content_stack.is_empty();

        match state {
            State::Text => {
                if !skip_token {
                    let raw = &html[here_start..here_start + here_len];
                    let mut text = newlines_to_lf(&normalize_text(raw, false));
                    // PRE と LISTING は先頭の改行を 1 つ食う（PRE は書かないので、戻すこともない）
                    if input_special_newline_at == Some(here_start) {
                        let (starting, newline_length) = match text.first() {
                            Some(b'&') => match read_character_reference(&text, 0, false) {
                                Some((d, n)) => (Some(d), n),
                                None => (None, 1),
                            },
                            Some(&c) => (Some(vec![c]), 1),
                            None => (None, 1),
                        };
                        if starting.as_deref() == Some(b"\n") {
                            text.drain(..newline_length);
                        }
                    }
                    if ns == Ns::Html || in_text_integration_point {
                        text.retain(|&c| c != 0);
                    } else {
                        text = nul_to_fffd(&text);
                    }
                    output.extend_from_slice(&text);
                }
            }
            State::Doctype | State::Presumptuous | State::Pi => {}
            State::Funky => {
                if !skip_token && !t.comment_text().contains(&b'<') {
                    output.extend_from_slice(&html[here_start..here_start + here_len]);
                }
            }
            State::Comment => {
                if !skip_token && t.comment_type == Some(CommentType::Html) {
                    let comment = &html[here_start..here_start + here_len];
                    let was_incorrectly_closed = comment[comment.len() - 2] == b'!';
                    if !was_incorrectly_closed {
                        let mut text = t.comment_text();
                        if let Some(block) = parse_block_delimiter(comment) {
                            debug_assert_eq!(block.matched_len, comment.len());
                            debug_assert!(
                                block.delimiter_type != BlockDelimiterType::Closer
                                    || block.has_closing_flag
                            );
                            let name = block.implicit_block_type();
                            match block.delimiter_type {
                                BlockDelimiterType::Opener => open_blocks.push(name.to_string()),
                                BlockDelimiterType::Closer => {
                                    if open_blocks.pop().is_none() {
                                        continue;
                                    }
                                }
                                BlockDelimiterType::Void => {}
                            }
                            text = if block.delimiter_type == BlockDelimiterType::Closer {
                                format!(" /wp:{name} ").into_bytes()
                            } else {
                                let attributes =
                                    match block.attributes_json().and_then(decode_block_attributes)
                                    {
                                        Some(v) => Some(filter_block_attributes(
                                            v,
                                            block.block_type() == "core/template-part",
                                            url,
                                        )?),
                                        None => None,
                                    };
                                let mut text = format!(" wp:{name} ").into_bytes();
                                if let Some(attributes) = attributes.filter(|v| !block_empty(v)) {
                                    text.extend_from_slice(&serialize_block_attributes(
                                        &attributes,
                                    ));
                                    text.push(b' ');
                                }
                                if block.delimiter_type == BlockDelimiterType::Void {
                                    text.push(b'/');
                                }
                                text
                            };
                        }
                        output.extend_from_slice(b"<!--");
                        for c in text {
                            if c == b'<' {
                                output.extend_from_slice(b"&lt;");
                            } else {
                                output.push(c);
                            }
                        }
                        output.extend_from_slice(b"-->");
                    }
                }
            }
            State::Cdata => {
                if !skip_token {
                    for c in t.comment_text() {
                        match c {
                            b'<' => output.extend_from_slice(b"&lt;"),
                            b'&' => output.extend_from_slice(b"&amp;"),
                            b'>' => output.extend_from_slice(b"&gt;"),
                            c => output.push(c),
                        }
                    }
                }
            }
            State::Tag => {
                if ns != Ns::Html
                    && t.could_escape_foreign_content(
                        in_mathml_tip,
                        in_svg_hip,
                        math_annotation_xml_depth,
                    )
                {
                    break;
                }
                if !skip_token {
                    let tag_name = name.to_ascii_lowercase();
                    if let Some(spec) = allowed_attributes(&tag_name) {
                        if is_closer {
                            output.extend_from_slice(b"</");
                            output.extend_from_slice(&tag_name);
                            output.push(b'>');
                        } else {
                            write_start_tag(&mut output, &t, &tag_name, spec, url);
                        }
                    }
                }
            }
            State::Ready | State::Complete | State::Incomplete => {}
        }

        // HTML の名前空間に戻る
        if ns != Ns::Html {
            if has_self_closing_flag {
                foreign_content_stack.pop();
                if ns == Ns::Math && name == b"ANNOTATION-XML" {
                    math_annotation_xml_depth = math_annotation_xml_depth.saturating_sub(1);
                }
            }
            if foreign_content_stack.is_empty() {
                in_mathml_tip = false;
                in_svg_hip = false;
                t.ns = Ns::Html;
                foreign_content_starts_at = None;
            } else if state == State::Tag && !has_self_closing_flag {
                match name {
                    b"MI" | b"MN" | b"MO" | b"MS" | b"MTEXT" => {
                        in_mathml_tip = !is_closer && ns == Ns::Math;
                    }
                    b"DESC" | b"FOREIGNOBJECT" | b"TITLE" => {
                        in_svg_hip = !is_closer && ns == Ns::Svg;
                    }
                    _ => {}
                }
            }
        }

        if name == b"TEMPLATE" && template_depth > 0 && is_closer && ns == Ns::Html {
            template_depth -= 1;
        }
    }

    // 閉じていない異なる名前空間のところは捨てる（その中は書いていないので、長さは変わらない）
    if let Some(at) = foreign_content_starts_at {
        output.truncate(at);
    }
    for name in open_blocks.iter().rev() {
        output.extend_from_slice(format!("<!-- /wp:{name} -->").as_bytes());
    }
    Some(output)
}

/// 許すタグの開始タグを、許す属性だけで書き直す（tag_maker の get_updated_html）
fn write_start_tag(
    output: &mut Vec<u8>,
    t: &Tokenizer,
    tag_name: &[u8],
    spec: &[&str],
    url: UrlFlavor,
) {
    let html = t.html;
    let mut updates: Vec<Vec<u8>> = Vec::new();
    for attr in &t.attrs {
        let name = attr.name.as_slice();
        // $allowedtags の属性はすべて true なので、値を確かめる決まりはない
        if !spec.iter().any(|s| s.as_bytes() == name) {
            continue;
        }
        let Some(raw) = t.attribute(name) else {
            continue;
        };
        let given = match &raw {
            AttrValue::True => Vec::new(),
            AttrValue::Str(s) => s.clone(),
        };
        let value = if URI_ATTRIBUTES.iter().any(|u| u.as_bytes() == name) {
            url::kses_bad_protocol(&given, url)
        } else {
            given.clone()
        };
        let mut update = vec![b' '];
        update.extend_from_slice(name);
        let should_remain_true = matches!(raw, AttrValue::True) && value.is_empty();
        if !should_remain_true {
            let mut escaped = None;
            // 値が変わらなければ、元の書き方をなるべく残す
            if matches!(raw, AttrValue::Str(_)) && given == value {
                let original_at = attr.start;
                let original_end = attr.start + attr.len;
                let equals_at = original_at
                    + 1
                    + html[original_at + 1..original_end]
                        .iter()
                        .take_while(|&&c| c != b'=')
                        .count();
                if equals_at < original_end && matches!(html[original_end - 1], b'"' | b'\'') {
                    let quoting_at = equals_at
                        + 1
                        + html[equals_at + 1..original_end]
                            .iter()
                            .take_while(|&&c| is_html_space(c))
                            .count();
                    if quoting_at + 1 < original_end && html[original_end - 1] == html[quoting_at] {
                        let inner = &html[quoting_at + 1..original_end - 1];
                        escaped = Some(nul_to_fffd(&newlines_to_lf(&normalize_text(inner, true))));
                    }
                }
            }
            let escaped = escaped.unwrap_or_else(|| {
                let mut e = Vec::with_capacity(value.len());
                for &c in &value {
                    match c {
                        b'\r' => e.extend_from_slice(b"&#xD;"),
                        b'"' => e.extend_from_slice(b"&quot;"),
                        b'\'' => e.extend_from_slice(b"&apos;"),
                        b'<' => e.extend_from_slice(b"&lt;"),
                        b'&' => e.extend_from_slice(b"&amp;"),
                        b'>' => e.extend_from_slice(b"&gt;"),
                        b'[' => e.extend_from_slice(b"&#x5B;"),
                        b']' => e.extend_from_slice(b"&#x5D;"),
                        c => e.push(c),
                    }
                }
                e
            });
            update.extend_from_slice(b"=\"");
            update.extend_from_slice(&escaped);
            update.push(b'"');
        }
        updates.push(update);
    }
    // 同じ位置に入る置き換えは、文字列の順に並ぶ（sort_start_ascending）
    updates.sort();
    output.push(b'<');
    output.extend_from_slice(tag_name);
    for u in updates {
        output.extend_from_slice(&u);
    }
    output.push(b'>');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &[u8]) -> String {
        String::from_utf8(kses_data(s, UrlFlavor::LATEST).unwrap()).unwrap()
    }

    #[test]
    fn keeps_allowed_tags_and_attributes() {
        assert_eq!(run(b"<b>x</b><u>y</u>"), "<b>x</b>y");
        assert_eq!(
            run(b"<A TITLE='t' onclick=x HREF=\"javascript:alert(1)\">a</A>"),
            "<a href=\"alert(1)\" title=\"t\">a</a>"
        );
        // 値が変わらなければ元の引用符の中を整えて使う
        assert_eq!(
            run(b"<abbr title='a\"b&amp'>"),
            "<abbr title=\"a&quot;b&amp;\">"
        );
        // 値なしの属性はそのまま
        assert_eq!(run(b"<a href title>"), "<a href title>");
    }

    #[test]
    fn drops_special_and_foreign_content() {
        assert_eq!(run(b"a<script>alert(1)</script>b"), "ab");
        assert_eq!(run(b"a<svg><b>x</b></svg>c"), "a");
        assert_eq!(run(b"a<svg><g></g></svg>c"), "ac");
        assert_eq!(run(b"a<template><b>x</b></template>c"), "ac");
        assert_eq!(run(b"a<pre>\nb"), "ab");
        assert_eq!(run(b"a<plaintext><b>&"), "a&lt;b&gt;&amp;");
        assert_eq!(run(b"a<noscript>b"), "a");
    }

    #[test]
    fn comments() {
        assert_eq!(run(b"<!-- x<y -->"), "<!-- x&lt;y -->");
        assert_eq!(run(b"<?php x ?>a<!x>b</ c>"), "ab</ c>");
        assert_eq!(
            run(b"<!-- wp:paragraph -->"),
            "<!-- wp:paragraph --><!-- /wp:paragraph -->"
        );
    }

    #[test]
    fn block_delimiter_basic_types_and_namespaces() {
        let d = parse_block_delimiter(b"<!-- wp:paragraph -->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Opener);
        assert!(!d.has_closing_flag);
        assert!(d.opens_block());
        assert_eq!(d.block_type(), "core/paragraph");
        assert_eq!(d.implicit_block_type(), "paragraph");
        assert_eq!(d.json_span, None);
        assert_eq!(d.matched_len, 21);

        let d = parse_block_delimiter(b"<!-- /wp:core/paragraph -->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Closer);
        assert!(d.has_closing_flag);
        assert!(!d.opens_block());
        assert_eq!(d.block_type(), "core/paragraph");
        assert_eq!(d.implicit_block_type(), "paragraph");

        let d = parse_block_delimiter(b"<!-- wp:my-ns_1/card_2 /-->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Void);
        assert!(!d.has_closing_flag);
        assert!(d.opens_block());
        assert_eq!(d.block_type(), "my-ns_1/card_2");
        assert_eq!(d.implicit_block_type(), "my-ns_1/card_2");

        // 閉じフラグと自己完結フラグの両方があるときは Void 扱い
        let d = parse_block_delimiter(b"<!-- /wp:spacer {\"h\":1} /-->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Void);
        assert!(d.has_closing_flag);
        assert!(d.opens_block());
        assert_eq!(d.attributes_json(), Some(&b"{\"h\":1}"[..]));

        // 名前の中に "--" を含んでも、後続が ">" / "!" でなければ終端にならない
        let d = parse_block_delimiter(b"<!-- wp:a--b/c--d -->").unwrap();
        assert_eq!(d.block_type(), "a--b/c--d");
    }

    #[test]
    fn block_delimiter_whitespace_and_json_spans() {
        // 5 種の HTML 空白（space, tab, ff, cr, lf）をすべて受け入れる
        let d = parse_block_delimiter(b"<!-- \t\x0c\r\nwp:group\t\n{\"a\":1}\r\x0c /-->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Void);
        assert_eq!(d.block_type(), "core/group");
        assert_eq!(d.json_span, Some(&b"{\"a\":1}"[..]));

        // 垂直タブ (0x0b) は HTML 空白ではない
        assert!(parse_block_delimiter(b"<!--\x0bwp:paragraph -->").is_none());
        assert!(parse_block_delimiter(b"<!-- wp:paragraph\x0b-->").is_none());
        assert!(parse_block_delimiter(b"<!-- wp:paragraph {}\x0b-->").is_none());

        // JSON 構文の妥当性は解析段階では検証しない（外側 { ... } を切り出すだけ）
        let d = parse_block_delimiter(b"<!-- wp:p { not valid } } -->").unwrap();
        assert_eq!(d.json_span, Some(&b"{ not valid } }"[..]));
        assert_eq!(d.attributes_json(), Some(&b"{ not valid } }"[..]));

        // CLOSER に JSON が付いても区切りとしてはマッチするが、属性 JSON としては無視する
        let d = parse_block_delimiter(b"<!-- /wp:p {\"a\":1} -->").unwrap();
        assert_eq!(d.delimiter_type, BlockDelimiterType::Closer);
        assert_eq!(d.json_span, Some(&b"{\"a\":1}"[..]));
        assert_eq!(d.attributes_json(), None);

        // JSON 文字列中に "--" があっても "-->" でなければ継続する
        let d = parse_block_delimiter(b"<!-- wp:p {\"a\":\"--\"} -->").unwrap();
        assert_eq!(d.json_span, Some(&b"{\"a\":\"--\"}"[..]));

        // 後続テキストがあっても先頭コメント分でマッチする
        let d = parse_block_delimiter(b"<!-- wp:p -->tail").unwrap();
        assert_eq!(d.matched_len, 13);
    }

    #[test]
    fn block_delimiter_invalid_forms() {
        let invalid: &[&[u8]] = &[
            b"",
            b"<!--",
            b"<!-- ",
            b"<!-- /",
            b"<!-- wp:",
            b"<!-- wp:a",
            b"<!-- wp:a ",
            b"<!-- wp:a/",
            b" <!-- wp:a -->",
            b"<!--wp:a -->",
            b"<!-- wp:a-->",
            b"<!-- wp:a/-->",
            b"<!-- wp:a / -->",
            b"<!-- wp:a {}-->",
            b"<!-- wp:a {}/-->",
            b"<!-- wp:a {} / -->",
            b"<!-- wp:a { -->",
            b"<!-- wp:a } -->",
            b"<!-- wp:a foo -->",
            b"<!-- wp:a {} foo -->",
            b"<!-- wp:A -->",
            b"<!-- wp:0a -->",
            b"<!-- wp:-a -->",
            b"<!-- wp:_a -->",
            b"<!-- wp:/a -->",
            b"<!-- wp:a/ -->",
            b"<!-- wp:a/B -->",
            b"<!-- wp:a/1b -->",
            b"<!-- wp:a/b/c -->",
            b"<!-- wp:a --!>",
            b"<!-- wp:a --->",
            b"<!-- wp:a {} --->",
            b"<!-- wp:a {\"x\":\"-->\"} -->",
            b"<!-- wp:a !-->",
            b"<!-- / wp:a -->",
            b"<!-- //wp:a -->",
        ];
        for case in invalid {
            assert!(
                parse_block_delimiter(case).is_none(),
                "expected None for {:?}",
                String::from_utf8_lossy(case)
            );
        }
    }
    // WordPress 7.2 / PHP 8.5 の wp_kses_data で確認した期待値。
    #[test]
    fn block_comment_normalization() {
        assert_eq!(
            run("<!-- wp:core/paragraph -->x".as_bytes()),
            "<!-- wp:paragraph -->x<!-- /wp:paragraph -->"
        );
        assert_eq!(run("<!-- /wp:p -->x".as_bytes()), "x");
        assert_eq!(
            run("<!-- wp:p --><!-- wp:q --><!-- /wp:wrong -->".as_bytes()),
            "<!-- wp:p --><!-- wp:q --><!-- /wp:wrong --><!-- /wp:p -->"
        );
        assert_eq!(
            run("<!-- wp:p --><svg><!-- /wp:p --></svg>x".as_bytes()),
            "<!-- wp:p -->x<!-- /wp:p -->"
        );
        assert_eq!(
            run("<!-- wp:p --><svg><b>x".as_bytes()),
            "<!-- wp:p --><!-- /wp:p -->"
        );
        assert_eq!(
            run("<!-- wp:p --><template><!-- wp:q --></template>".as_bytes()),
            "<!-- wp:p --><!-- /wp:p -->"
        );
        assert_eq!(
            run("<!-- wp:core/p {bad} /-->".as_bytes()),
            "<!-- wp:p /-->"
        );
        assert_eq!(run("<!-- wp:p{} -->".as_bytes()), "<!-- wp:p{} -->");
        assert_eq!(run("<!-- /wp:p {} /-->".as_bytes()), "<!-- wp:p /-->");
    }

    // WordPress 7.2 / PHP 8.5 の wp_kses_data で確認した期待値。
    #[test]
    fn block_attribute_filtering() {
        assert_eq!(
            run("<!-- wp:p {\"<i>x</i>\":1,\"x\":2} /-->".as_bytes()),
            "<!-- wp:p {\"\\u003ci\\u003ex\\u003c/i\\u003e\":1,\"x\":2} /-->"
        );
        assert_eq!(
            run("<!-- wp:p {\"x\":2,\"<i>x</i>\":1} /-->".as_bytes()),
            "<!-- wp:p {\"x\":2,\"\\u003ci\\u003ex\\u003c/i\\u003e\":1} /-->"
        );
        assert_eq!(
            run("<!-- wp:p {\"<i>0</i>\":\"a\",\"0\":\"b\"} /-->".as_bytes()),
            "<!-- wp:p {\"\\u003ci\\u003e0\\u003c/i\\u003e\":\"a\",\"0\":\"b\"} /-->"
        );
        assert_eq!(
            run("<!-- wp:p {\"a\":{},\"b\":[{},[],true,null,1.0]} /-->".as_bytes()),
            "<!-- wp:p {\"a\":[],\"b\":[[],[],true,null,1]} /-->"
        );
        assert_eq!(run("<!-- wp:p {\"a\":\"<a href=\\\"javascript:x\\\">x</a>\",\"b\":\"<!-- wp:core/p -->\"} /-->".as_bytes()), "<!-- wp:p {\"a\":\"&lt;a href=\\\"javascript:x\\\">x&lt;/a>\",\"b\":\"&lt;!-- wp:core/p -->\"} /--&gt;");
        assert_eq!(
            run("<!-- wp:p {\"日本\":\"😀/\\\"\\\\--<>&  \"} /-->".as_bytes()),
            "<!-- wp:p {\"日本\":\"😀/\\u0022\\u005c\\u002d\\u002d\\u0026lt;\\u0026gt;\\u0026amp;\\u2028\\u2029\"} /-->"
        );
        assert_eq!(
            run(
                "<!-- wp:p {\"x\":-0,\"y\":-0.0,\"z\":1e-7,\"n\":9223372036854775808} /-->"
                    .as_bytes()
            ),
            "<!-- wp:p {\"x\":0,\"y\":-0,\"z\":1.0e-7,\"n\":9.223372036854776e+18} /-->"
        );
        assert_eq!(
            run("<!-- wp:p {\"x\":1e400} /-->".as_bytes()),
            "<!-- wp:p  /-->"
        );
        assert_eq!(
            run("<!-- wp:p {\"x\":\"\\ud800\"} /-->".as_bytes()),
            "<!-- wp:p /-->"
        );
    }

    // WordPress 7.2 / PHP 8.5 の wp_kses_data で確認した期待値。
    #[test]
    fn template_part_attributes() {
        assert_eq!(
            run(
                "<!-- wp:template-part {\"tagName\":\"div\",\"nested\":{\"tagName\":\"b\"}} /-->"
                    .as_bytes()
            ),
            "<!-- wp:template-part {\"tagName\":\"\",\"nested\":{\"tagName\":\"b\"}} /-->"
        );
        assert_eq!(
            run("<!-- wp:x/template-part {\"tagName\":\"div\"} /-->".as_bytes()),
            "<!-- wp:x/template-part {\"tagName\":\"div\"} /-->"
        );
        assert_eq!(
            run("<!-- wp:template-part {\"tagName\":\"B\"} /-->".as_bytes()),
            "<!-- wp:template-part {\"tagName\":\"\"} /-->"
        );
        assert_eq!(
            run(
                "<!-- wp:template-part {\"tagName\":[],\"nested\":{\"tagName\":0}} /-->".as_bytes()
            ),
            "<!-- wp:template-part {\"tagName\":[],\"nested\":{\"tagName\":0}} /-->"
        );
        assert!(
            kses_data(
                "<!-- wp:template-part {\"tagName\":[\"b\"]} /-->".as_bytes(),
                UrlFlavor::LATEST
            )
            .is_none()
        );
    }

    #[test]
    fn block_json_depth_and_invalid_utf8() {
        // ルートを含む深さ 511 まで。512 は属性なしとして扱う。
        for (depth, valid) in [(128, true), (510, true), (511, false)] {
            let json = format!("{{\"a\":{}1{}}}", "[".repeat(depth), "]".repeat(depth));
            let input = format!("<!-- wp:p {json} /-->");
            assert_eq!(
                run(input.as_bytes()),
                if valid {
                    input
                } else {
                    "<!-- wp:p /-->".to_string()
                }
            );
        }
        assert_eq!(
            run(b"<!-- wp:p {\"x\":\"\xe2\x82\"} /-->"),
            "<!-- wp:p {\"x\":\"��\"} /-->"
        );
    }
}

/// PHP の WP_Block_Processor との突き合わせ用（cargo test -- --ignored block_delimiter_dump）。
/// BLOCK_CASES の各行（JSON 文字列）を解析し、BLOCK_OUT に結果を 1 行ずつ書く。
#[cfg(test)]
mod block_dump {
    use super::*;

    #[test]
    #[ignore]
    fn block_delimiter_dump() {
        let cases = std::env::var("BLOCK_CASES").unwrap();
        let out = std::env::var("BLOCK_OUT").unwrap();
        let mut w = String::new();
        for line in std::fs::read_to_string(cases).unwrap().lines() {
            let bytes = if let Ok(s) = serde_json::from_str::<String>(line) {
                s.into_bytes()
            } else {
                let arr: Vec<u8> = serde_json::from_str(line).unwrap();
                arr
            };
            match parse_block_delimiter(&bytes) {
                None => w.push_str("NONE\n"),
                Some(d) => {
                    let dtype = match d.delimiter_type {
                        BlockDelimiterType::Opener => "opener",
                        BlockDelimiterType::Closer => "closer",
                        BlockDelimiterType::Void => "void",
                    };
                    let has_close = if d.has_closing_flag { 1 } else { 0 };
                    let opens = if d.opens_block() { 1 } else { 0 };
                    let json_hex = match d.json_span {
                        Some(j) => {
                            let mut h = String::with_capacity(j.len() * 2);
                            for b in j {
                                h.push_str(&format!("{b:02x}"));
                            }
                            h
                        }
                        None => "-".to_string(),
                    };
                    w.push_str(&format!(
                        "{dtype}\t{}\t{}\t{has_close}\t{opens}\t{}\t{json_hex}\n",
                        d.block_type(),
                        d.implicit_block_type(),
                        d.matched_len,
                    ));
                }
            }
        }
        std::fs::write(out, w).unwrap();
    }
}

/// PHP の参照実装との突き合わせ用（cargo test -- --ignored kses_html_api_dump）。
/// KSES_CASES の各行（JSON 文字列）に strip_tags と 7.2 の wp_kses_data をかけ、KSES_OUT に 16 進で書く
/// （None は "ERROR"）。
#[cfg(test)]
mod dump {
    use super::*;

    #[test]
    #[ignore]
    fn kses_html_api_dump() {
        let cases = std::env::var("KSES_CASES").unwrap();
        let out = std::env::var("KSES_OUT").unwrap();
        let mut w = String::new();
        for line in std::fs::read_to_string(cases).unwrap().lines() {
            let bytes = if let Ok(s) = serde_json::from_str::<String>(line) {
                s.into_bytes()
            } else {
                serde_json::from_str::<Vec<u8>>(line).unwrap()
            };
            let text = if std::env::var_os("KSES_RAW").is_some() {
                bytes
            } else {
                crate::html::strip_tags(&bytes)
            };
            match kses_data(&text, UrlFlavor::LATEST) {
                Some(r) => {
                    for b in r {
                        w.push_str(&format!("{b:02x}"));
                    }
                    w.push('\n');
                }
                None => w.push_str("ERROR\n"),
            }
        }
        std::fs::write(out, w).unwrap();
    }
}
