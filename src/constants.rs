//! wp-config.php の define() を PHP なしで読む（DB 以外の定数用）。
//!
//! 値として読めるのは、文字列、true / false / null、整数と、それらを "." でつないだもの。
//! __DIR__、dirname( __FILE__ )、すでに定義した定数（ABSPATH など）も使える。
//! それ以外の式（getenv() など）は Unknown にして、使う側で扱いを決める。

use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Str(String),
    Bool(bool),
    Int(i64),
    Null,
    /// 読めなかった式（そのままの文字列）
    Unknown(String),
}

impl Const {
    /// 文字列としての値（PHP の文字列変換）。読めなかった式は None。
    pub fn as_php_string(&self) -> Option<String> {
        match self {
            Const::Str(s) => Some(s.clone()),
            Const::Bool(true) => Some("1".into()),
            Const::Bool(false) | Const::Null => Some(String::new()),
            Const::Int(i) => Some(i.to_string()),
            Const::Unknown(_) => None,
        }
    }
}

/// wp-config.php の定数。ABSPATH は WordPress の場所（wp-config.php のあるフォルダ）にしておく。
pub struct Constants {
    pub values: HashMap<String, Const>,
}

impl Constants {
    pub fn load(config_path: &Path) -> Constants {
        let src = std::fs::read_to_string(config_path).unwrap_or_default();
        let dir = config_path
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        Constants::parse(&src, &dir)
    }

    pub fn parse(src: &str, dir: &str) -> Constants {
        let mut values = HashMap::new();
        // wp-load.php が先に ABSPATH を決める（wp-config.php の define は無視される）
        values.insert("ABSPATH".to_string(), Const::Str(format!("{dir}/")));
        let src = strip_comments(src);
        let bytes = src.as_bytes();
        let mut i = 0;
        while let Some(off) = find_define(&bytes[i..]) {
            let start = i + off;
            let Some((args, end)) = split_args(bytes, start) else {
                break;
            };
            i = end;
            if args.len() < 2 {
                continue;
            }
            let Some(Const::Str(name)) = eval(&args[0], dir, &values) else {
                continue;
            };
            let value = eval(&args[1], dir, &values)
                .unwrap_or_else(|| Const::Unknown(args[1].trim().to_string()));
            // PHP の define は 2 回目を無視する
            values.entry(name).or_insert(value);
        }
        Constants { values }
    }

    pub fn get(&self, name: &str) -> Option<&Const> {
        self.values.get(name)
    }
}

/// "define" のあとに "(" が続く位置（識別子の途中は除く）
fn find_define(s: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 6 <= s.len() {
        if s[i..i + 6].eq_ignore_ascii_case(b"define")
            && (i == 0 || !(s[i - 1].is_ascii_alphanumeric() || s[i - 1] == b'_'))
        {
            let mut j = i + 6;
            while j < s.len() && s[j].is_ascii_whitespace() {
                j += 1;
            }
            if s.get(j) == Some(&b'(') {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// define( ... ) の引数を、文字列と括弧を考えて "," で分ける。終わりの位置も返す。
fn split_args(s: &[u8], start: usize) -> Option<(Vec<String>, usize)> {
    let mut i = start + s[start..].iter().position(|&c| c == b'(')? + 1;
    let mut depth = 0;
    let mut args = Vec::new();
    let mut cur = Vec::new();
    while i < s.len() {
        let c = s[i];
        match c {
            b'\'' | b'"' => {
                let q = c;
                cur.push(c);
                i += 1;
                while i < s.len() && s[i] != q {
                    if s[i] == b'\\' && i + 1 < s.len() {
                        cur.push(s[i]);
                        i += 1;
                    }
                    cur.push(s[i]);
                    i += 1;
                }
                cur.push(q);
            }
            b'(' => {
                depth += 1;
                cur.push(c);
            }
            b')' if depth == 0 => {
                args.push(String::from_utf8_lossy(&cur).into_owned());
                return Some((args, i + 1));
            }
            b')' => {
                depth -= 1;
                cur.push(c);
            }
            b',' if depth == 0 => {
                args.push(String::from_utf8_lossy(&cur).into_owned());
                cur.clear();
            }
            _ => cur.push(c),
        }
        i += 1;
    }
    None
}

/// 式を読む。"." でつないだ文字列も読む。
fn eval(expr: &str, dir: &str, known: &HashMap<String, Const>) -> Option<Const> {
    let parts = split_concat(expr.trim())?;
    if parts.len() == 1 {
        return term(parts[0].trim(), dir, known);
    }
    let mut out = String::new();
    for p in parts {
        out.push_str(&term(p.trim(), dir, known)?.as_php_string()?);
    }
    Some(Const::Str(out))
}

/// 文字列の外にある "." で分ける
fn split_concat(expr: &str) -> Option<Vec<&str>> {
    let b = expr.as_bytes();
    let mut parts = Vec::new();
    let mut last = 0;
    let mut i = 0;
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            // 数の小数点は数字にはさまれる
            b'.' if depth == 0
                && !(i > 0
                    && b[i - 1].is_ascii_digit()
                    && b.get(i + 1).is_some_and(u8::is_ascii_digit)) =>
            {
                parts.push(&expr[last..i]);
                last = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&expr[last..]);
    Some(parts)
}

fn term(t: &str, dir: &str, known: &HashMap<String, Const>) -> Option<Const> {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(body) = t.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return Some(Const::Str(unescape_single(body)));
    }
    if let Some(body) = t.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        if body.contains('$') && !body.contains("\\$") {
            return None;
        }
        return Some(Const::Str(unescape_double(body)));
    }
    match compact.to_ascii_lowercase().as_str() {
        "true" => return Some(Const::Bool(true)),
        "false" => return Some(Const::Bool(false)),
        "null" => return Some(Const::Null),
        _ => {}
    }
    if compact == "__DIR__" || compact == "dirname(__FILE__)" {
        return Some(Const::Str(dir.to_string()));
    }
    if let Ok(i) = compact.parse::<i64>() {
        return Some(Const::Int(i));
    }
    if compact
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return known.get(&compact).cloned();
    }
    None
}

fn unescape_single(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && matches!(it.peek(), Some('\'' | '\\')) {
            out.push(it.next().unwrap_or('\\'));
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_double(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('"' | '\\' | '$') => out.push(it.next().unwrap_or('\\')),
            Some('n') => {
                it.next();
                out.push('\n');
            }
            Some('t') => {
                it.next();
                out.push('\t');
            }
            _ => out.push(c),
        }
    }
    out
}

/// /* */ と、// や # のコメントを消す（文字列の中は残す）
fn strip_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                out.push(q);
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' && i + 1 < b.len() {
                        out.push(b[i]);
                        i += 1;
                    }
                    out.push(b[i]);
                    i += 1;
                }
                if i < b.len() {
                    out.push(q);
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_constants() {
        let src = r#"<?php
define( 'WPLANG', 'ja' );
// define( 'WPLANG', 'de_DE' );
define( 'WP_CONTENT_DIR', __DIR__ . '/content' );
define('WP_LANG_DIR', dirname( __FILE__ ) . "/lang");
define( 'MULTISITE', true );
define( 'X', getenv( 'X' ) );
if ( ! defined( 'ABSPATH' ) ) { define( 'ABSPATH', __DIR__ . '/wp/' ); }
"#;
        let c = Constants::parse(src, "/srv/site");
        assert_eq!(c.get("WPLANG"), Some(&Const::Str("ja".into())));
        assert_eq!(
            c.get("WP_CONTENT_DIR"),
            Some(&Const::Str("/srv/site/content".into()))
        );
        assert_eq!(
            c.get("WP_LANG_DIR"),
            Some(&Const::Str("/srv/site/lang".into()))
        );
        assert_eq!(c.get("MULTISITE"), Some(&Const::Bool(true)));
        assert!(matches!(c.get("X"), Some(Const::Unknown(_))));
        assert_eq!(c.get("ABSPATH"), Some(&Const::Str("/srv/site/".into())));
    }
}
