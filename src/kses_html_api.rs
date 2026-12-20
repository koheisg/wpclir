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
//! ブロックの区切りに見えるコメント（`<!-- wp:... -->`）は、WP_Block_Processor と属性の JSON の
//! 書き直しまで移していないので None を返す。

use crate::html::{normalize_text, read_character_reference};
use crate::kses_legacy::{ALLOWED_TAGS, URI_ATTRIBUTES, decode_attribute};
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

/// WP_Block_Processor がブロックの区切りとして読むかもしれないコメント（"<!--" のあとに空白、
/// "/" があってもよく、"wp:" が続く）。読むときだけ属性の書き直しが要るので、ここでは広めにとる。
fn may_be_block_delimiter(comment: &[u8]) -> bool {
    let rest = &comment[4..];
    let ws = span(rest, 0, is_html_space);
    if ws == 0 {
        return false;
    }
    let mut r = &rest[ws..];
    if r.first() == Some(&b'/') {
        r = &r[1..];
    }
    r.starts_with(b"wp:")
}

/// 許すタグの属性（なければ None）
fn allowed_attributes(tag: &[u8]) -> Option<&'static [&'static str]> {
    ALLOWED_TAGS
        .iter()
        .find(|(name, _)| name.as_bytes() == tag)
        .map(|(_, attrs)| *attrs)
}

/// wp_kses_data( $content ) を 7.2.0 の wp_sanitize_html_kses で（許すタグは $allowedtags）。
/// ブロックの区切りに見えるコメントがあれば None。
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
                        if may_be_block_delimiter(comment) {
                            return None;
                        }
                        output.extend_from_slice(b"<!--");
                        for c in t.comment_text() {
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
        assert!(kses_data(b"<!-- wp:paragraph -->", UrlFlavor::LATEST).is_none());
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
            let s: String = serde_json::from_str(line).unwrap();
            let text = crate::html::strip_tags(s.as_bytes());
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
