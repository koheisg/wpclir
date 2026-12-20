//! WP-CLI と同じ形で値を出す（PHP の var_export / json_encode / echo を再現する）。
//!
//! WP-CLI の `WP_CLI::print_value()` は、`--format=json` なら json_encode、
//! それ以外は配列・オブジェクトなら var_export、スカラーならそのまま echo する。

use crate::serialized::{Key, Value};

/// plaintext 出力（改行は含まない）。
pub fn plaintext(v: &Value) -> Vec<u8> {
    match v {
        Value::Array(_) | Value::Object { .. } | Value::Custom { .. } | Value::Enum(_) => {
            var_export(v)
        }
        Value::Null | Value::Bool(false) | Value::Ref { .. } => Vec::new(),
        Value::Bool(true) => b"1".to_vec(),
        Value::Int(i) => i.to_string().into_bytes(),
        Value::Float(f) => echo_float(*f).into_bytes(),
        Value::Str(s) => s.clone(),
    }
}

// ---------------------------------------------------------------- var_export

/// PHP の var_export($v, true) と同じ文字列を返す。
pub fn var_export(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    export(v, 1, &mut out);
    out
}

fn spaces(out: &mut Vec<u8>, n: usize) {
    out.extend(std::iter::repeat_n(b' ', n));
}

/// '...' で囲む。' と \ はエスケープし、NUL は ' . "\0" . ' に置き換える。
fn quoted(s: &[u8], out: &mut Vec<u8>) {
    out.push(b'\'');
    for &c in s {
        match c {
            b'\'' | b'\\' => out.extend([b'\\', c]),
            0 => out.extend_from_slice(b"' . \"\\0\" . '"),
            _ => out.push(c),
        }
    }
    out.push(b'\'');
}

fn export(v: &Value, level: usize, out: &mut Vec<u8>) {
    // 入れ子の配列・オブジェクトは改行してから始まる
    let nested_open = |out: &mut Vec<u8>| {
        if level > 1 {
            out.push(b'\n');
            spaces(out, level - 1);
        }
    };
    match v {
        Value::Null | Value::Ref { .. } => out.extend_from_slice(b"NULL"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        // PHP の var_export は最小値を「-9223372036854775807-1」と書く
        Value::Int(i64::MIN) => out.extend_from_slice(b"-9223372036854775807-1"),
        Value::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Value::Float(f) => out.extend_from_slice(export_float(*f).as_bytes()),
        Value::Str(s) => quoted(s, out),
        Value::Array(items) => {
            nested_open(out);
            out.extend_from_slice(b"array (\n");
            for (k, val) in items {
                spaces(out, level + 1);
                match k {
                    Key::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
                    Key::Str(s) => quoted(s, out),
                }
                out.extend_from_slice(b" => ");
                export(val, level + 2, out);
                out.extend_from_slice(b",\n");
            }
            if level > 1 {
                spaces(out, level - 1);
            }
            out.push(b')');
        }
        Value::Object { class, props } => {
            nested_open(out);
            let std_class = class.eq_ignore_ascii_case(b"stdClass");
            if std_class {
                out.extend_from_slice(b"(object) array(\n");
            } else {
                out.push(b'\\');
                out.extend_from_slice(class);
                out.extend_from_slice(b"::__set_state(array(\n");
            }
            for (k, val) in props {
                spaces(out, level + 2);
                match k {
                    Key::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
                    Key::Str(s) => quoted(unmangle(s), out),
                }
                out.extend_from_slice(b" => ");
                export(val, level + 2, out);
                out.extend_from_slice(b",\n");
            }
            if level > 1 {
                spaces(out, level - 1);
            }
            out.extend_from_slice(if std_class { b")" } else { b"))" });
        }
        Value::Custom { class, .. } => {
            // 中身はクラス独自の形式で読めないので、空のオブジェクトとして出す
            nested_open(out);
            out.push(b'\\');
            out.extend_from_slice(class);
            out.extend_from_slice(b"::__set_state(array(\n");
            if level > 1 {
                spaces(out, level - 1);
            }
            out.extend_from_slice(b"))");
        }
        Value::Enum(name) => {
            nested_open(out);
            out.push(b'\\');
            match name.iter().position(|&c| c == b':') {
                Some(i) => {
                    out.extend_from_slice(&name[..i]);
                    out.extend_from_slice(b"::");
                    out.extend_from_slice(&name[i + 1..]);
                }
                None => out.extend_from_slice(name),
            }
        }
    }
}

/// protected（"\0*\0name"）と private（"\0Class\0name"）のプロパティ名から name を取り出す。
fn unmangle(s: &[u8]) -> &[u8] {
    if s.first() == Some(&0)
        && let Some(i) = s[1..].iter().position(|&c| c == 0)
    {
        return &s[i + 2..];
    }
    s
}

// ---------------------------------------------------------------- json_encode

/// PHP の json_encode($v)（フラグなし）と同じ文字列を返す。
/// PHP が false を返す場合（UTF-8 でない文字列、INF・NAN など）は None。
pub fn json_encode(v: &Value) -> Option<String> {
    let mut out = String::new();
    json(v, &mut out, false)?;
    Some(out)
}

/// json_encode($v, JSON_PARTIAL_OUTPUT_ON_ERROR) と同じ。UTF-8 でない文字列は null、
/// INF と NAN は 0 にして、全体としては失敗しない。
pub fn json_encode_partial(v: &Value) -> String {
    let mut out = String::new();
    json(v, &mut out, true).expect("partial モードでは失敗しない");
    out
}

fn json(v: &Value, out: &mut String, partial: bool) -> Option<()> {
    match v {
        Value::Null | Value::Ref { .. } => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Float(f) => match json_float(*f) {
            Some(s) => out.push_str(&s),
            None if partial => out.push('0'),
            None => return None,
        },
        Value::Str(s) => {
            if json_str(s, out).is_none() {
                if !partial {
                    return None;
                }
                out.push_str("null");
            }
        }
        Value::Array(items) => {
            let is_list = items
                .iter()
                .enumerate()
                .all(|(i, (k, _))| *k == Key::Int(i as i64));
            if is_list {
                out.push('[');
                for (i, (_, val)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    json(val, out, partial)?;
                }
                out.push(']');
            } else {
                json_object(items.iter(), out, partial)?;
            }
        }
        // json_encode は public なプロパティだけを出す（名前が NUL で始まるものは除く）
        Value::Object { props, .. } => json_object(
            props
                .iter()
                .filter(|(k, _)| !matches!(k, Key::Str(s) if s.first() == Some(&0))),
            out,
            partial,
        )?,
        Value::Custom { .. } => out.push_str("{}"),
        // backed enum かどうかはデータからはわからないので、PHP の pure enum と同じく失敗にする
        Value::Enum(_) if partial => out.push_str("null"),
        Value::Enum(_) => return None,
    }
    Some(())
}

fn json_object<'a>(
    items: impl Iterator<Item = &'a (Key, Value)>,
    out: &mut String,
    partial: bool,
) -> Option<()> {
    out.push('{');
    for (i, (k, val)) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        match k {
            Key::Int(n) => {
                out.push('"');
                out.push_str(&n.to_string());
                out.push('"');
            }
            Key::Str(s) => {
                if json_str(s, out).is_none() {
                    if !partial {
                        return None;
                    }
                    out.push_str("\"\"");
                }
            }
        }
        out.push(':');
        json(val, out, partial)?;
    }
    out.push('}');
    Some(())
}

/// 日本語などは \uXXXX（BMP 外はサロゲートペア）、/ は \/ にする。
fn json_str(s: &[u8], out: &mut String) -> Option<()> {
    let s = std::str::from_utf8(s).ok()?;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Some(())
}

// ---------------------------------------------------------------- 浮動小数点数

/// 有効数字の並び（末尾の 0 なし）と、小数点の位置（PHP の decpt）。
fn digits(f: f64, precision: Option<usize>) -> (String, i32) {
    let s = match precision {
        Some(p) => format!("{:.*e}", p - 1, f.abs()),
        None => {
            if f == 0.0 {
                return ("0".to_string(), 1);
            }
            // PHP dtoa と同じく、最短表現が等距離なら末尾の偶数を選ぶ。
            // Rust の LowerExp はこの場合に切り上げるので JSON の最短表現を使う。
            let shortest = serde_json::to_string(&f.abs()).expect("finite float");
            let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
            let dot = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
            let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
            let leading = digits.bytes().take_while(|&c| c == b'0').count();
            digits.drain(..leading);
            while digits.len() > 1 && digits.ends_with('0') {
                digits.pop();
            }
            return (
                digits,
                dot - leading as i32 + exponent.parse::<i32>().expect("float exponent"),
            );
        }
    };
    let (mant, exp) = s.split_once('e').expect("{:e} は必ず e を含む");
    let mut d: String = mant.chars().filter(char::is_ascii_digit).collect();
    while d.len() > 1 && d.ends_with('0') {
        d.pop();
    }
    (d, exp.parse::<i32>().expect("指数は整数") + 1)
}

/// PHP の php_gcvt と同じ並べ方。decpt が max_decpt を超えるか -3 より小さければ指数表記。
fn layout(f: f64, precision: Option<usize>, max_decpt: i32, e: char) -> String {
    let (d, decpt) = digits(f, precision);
    let mut s = String::new();
    if f.is_sign_negative() {
        s.push('-');
    }
    if decpt > max_decpt || decpt < -3 {
        s.push_str(&d[..1]);
        s.push('.');
        s.push_str(if d.len() > 1 { &d[1..] } else { "0" });
        s.push(e);
        s.push(if decpt - 1 < 0 { '-' } else { '+' });
        s.push_str(&(decpt - 1).abs().to_string());
    } else if decpt <= 0 {
        s.push_str("0.");
        s.push_str(&"0".repeat((-decpt) as usize));
        s.push_str(&d);
    } else if decpt as usize >= d.len() {
        s.push_str(&d);
        s.push_str(&"0".repeat(decpt as usize - d.len()));
    } else {
        s.push_str(&d[..decpt as usize]);
        s.push('.');
        s.push_str(&d[decpt as usize..]);
    }
    s
}

fn special(f: f64) -> Option<&'static str> {
    if f.is_nan() {
        Some("NAN")
    } else if f.is_infinite() {
        Some(if f > 0.0 { "INF" } else { "-INF" })
    } else {
        None
    }
}

/// var_export（serialize_precision = -1）。整数に見える値には ".0" を付ける。
fn export_float(f: f64) -> String {
    if let Some(s) = special(f) {
        return s.to_string();
    }
    let mut s = layout(f, None, 17, 'E');
    if !s.contains(['.', 'E']) {
        s.push_str(".0");
    }
    s
}

/// serialize の d:（serialize_precision = -1）。var_export と違い ".0" は付けない。
pub fn serialize_float(f: f64) -> String {
    match special(f) {
        Some(s) => s.to_string(),
        None => layout(f, None, 17, 'E'),
    }
}

/// json_encode（serialize_precision = -1）。INF と NAN は PHP と同じく失敗。
fn json_float(f: f64) -> Option<String> {
    if special(f).is_some() {
        return None;
    }
    Some(layout(f, None, 17, 'e'))
}

/// echo（precision = 14）。
fn echo_float(f: f64) -> String {
    match special(f) {
        Some(s) => s.to_string(),
        None => layout(f, Some(14), 14, 'E'),
    }
}

// ---------------------------------------------------------------- メッセージ

/// WP_CLI::success と同じ。標準出力に "Success: ..." を出す（端末なら Success: を緑にする）。
pub fn success(msg: &str) {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        println!("\x1b[32;1mSuccess:\x1b[0m {msg}");
    } else {
        println!("Success: {msg}");
    }
}

// ---------------------------------------------------------------- 数値文字列

/// PHP 8 の文字列どうしの <=>。どちらも数値として読める文字列なら数値で、それ以外はバイト順で比べる。
pub fn php_compare(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    match (php_numeric(a), php_numeric(b)) {
        (Some(Num::Int(x)), Some(Num::Int(y))) => x.cmp(&y),
        (Some(x), Some(y)) => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => a.cmp(b),
    }
}

#[derive(Clone, Copy)]
pub enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    pub fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }
}

/// PHP の数値文字列（前後の空白を許す。"1e3" や ".5" も数値）。
pub fn php_numeric(s: &[u8]) -> Option<Num> {
    let s = std::str::from_utf8(s).ok()?;
    let t = s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'));
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (int_part, frac) = match mant.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (mant, None),
    };
    let digits = |x: &str| x.bytes().all(|c| c.is_ascii_digit());
    if !digits(int_part)
        || !frac.is_none_or(digits)
        || (int_part.is_empty() && frac.is_none_or(str::is_empty))
    {
        return None;
    }
    if let Some(e) = exp {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        if e.is_empty() || !digits(e) {
            return None;
        }
    }
    if frac.is_none()
        && exp.is_none()
        && let Ok(i) = t.parse::<i64>()
    {
        return Some(Num::Int(i));
    }
    t.parse::<f64>().ok().map(Num::Float)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serialized::unserialize;

    fn export_str(raw: &str) -> String {
        String::from_utf8(var_export(&unserialize(raw.as_bytes()).unwrap())).unwrap()
    }
    fn json_str_of(raw: &str) -> Option<String> {
        json_encode(&unserialize(raw.as_bytes()).unwrap())
    }

    // 期待値はすべて PHP 8.3 で実際に出した結果

    #[test]
    fn floats_like_php() {
        let cases: &[(f64, &str, &str, &str)] = &[
            (1.0, "1.0", "1", "1"),
            (
                0.1 + 0.2,
                "0.30000000000000004",
                "0.30000000000000004",
                "0.3",
            ),
            (1e15, "1000000000000000.0", "1000000000000000", "1.0E+15"),
            (1e16, "10000000000000000.0", "10000000000000000", "1.0E+16"),
            (1e17, "1.0E+17", "1.0e+17", "1.0E+17"),
            (0.0001, "0.0001", "0.0001", "0.0001"),
            (0.00001, "1.0E-5", "1.0e-5", "1.0E-5"),
            (-0.0, "-0.0", "-0", "-0"),
            (1.5e300, "1.5E+300", "1.5e+300", "1.5E+300"),
            (
                123456789012345678.0,
                "1.2345678901234568E+17",
                "1.2345678901234568e+17",
                "1.2345678901235E+17",
            ),
            (
                1.0 / 3.0,
                "0.3333333333333333",
                "0.3333333333333333",
                "0.33333333333333",
            ),
            (100.0, "100.0", "100", "100"),
        ];
        for &(f, exp, js, echo) in cases {
            assert_eq!(export_float(f), exp, "var_export {f}");
            assert_eq!(json_float(f).unwrap(), js, "json {f}");
            assert_eq!(echo_float(f), echo, "echo {f}");
        }
        assert_eq!(json_float(f64::INFINITY), None);
        assert_eq!(export_float(f64::NEG_INFINITY), "-INF");
    }

    #[test]
    fn var_export_nested() {
        let raw = "a:6:{s:1:\"a\";a:2:{s:1:\"b\";i:1;s:1:\"c\";a:0:{}}i:0;s:7:\"x'y\\z\0w\";s:1:\"k\";b:1;s:1:\"n\";N;s:1:\"o\";O:8:\"stdClass\":1:{s:1:\"p\";i:1;}s:1:\"q\";O:8:\"stdClass\":1:{s:1:\"a\";a:0:{}}}";
        assert_eq!(
            export_str(raw),
            "array (\n  'a' => \n  array (\n    'b' => 1,\n    'c' => \n    array (\n    ),\n  ),\n  0 => 'x\\'y\\\\z' . \"\\0\" . 'w',\n  'k' => true,\n  'n' => NULL,\n  'o' => \n  (object) array(\n     'p' => 1,\n  ),\n  'q' => \n  (object) array(\n     'a' => \n    array (\n    ),\n  ),\n)"
        );
    }

    #[test]
    fn var_export_class_and_private_props() {
        let raw = "O:3:\"Foo\":3:{s:1:\"a\";i:1;s:4:\"\0*\0b\";i:2;s:6:\"\0Foo\0c\";i:3;}";
        assert_eq!(
            export_str(raw),
            "\\Foo::__set_state(array(\n   'a' => 1,\n   'b' => 2,\n   'c' => 3,\n))"
        );
        assert_eq!(json_str_of(raw).unwrap(), "{\"a\":1}");
    }

    #[test]
    fn var_export_int_min() {
        assert_eq!(var_export(&Value::Int(i64::MIN)), b"-9223372036854775807-1");
    }

    #[test]
    fn var_export_enum() {
        assert_eq!(
            export_str("a:1:{s:1:\"s\";E:11:\"Suit:Hearts\";}"),
            "array (\n  's' => \n  \\Suit::Hearts,\n)"
        );
    }

    #[test]
    fn active_plugins_both_formats() {
        let raw = "a:2:{i:0;s:19:\"akismet/akismet.php\";i:1;s:9:\"hello.php\";}";
        assert_eq!(
            export_str(raw),
            "array (\n  0 => 'akismet/akismet.php',\n  1 => 'hello.php',\n)"
        );
        assert_eq!(
            json_str_of(raw).unwrap(),
            "[\"akismet\\/akismet.php\",\"hello.php\"]"
        );
    }

    #[test]
    fn shortest_float_ties_round_to_even_like_php() {
        assert_eq!(
            json_encode(&Value::Float(1052822594663809.25)).unwrap(),
            "1052822594663809.2"
        );
        assert_eq!(serialize_float(1052822594663809.25), "1052822594663809.2");
        assert_eq!(json_encode(&Value::Float(-0.0)).unwrap(), "-0");
    }

    #[test]
    fn json_escapes_like_php() {
        let v = Value::Array(vec![
            (Key::Int(0), Value::Str("日本語/テスト".as_bytes().to_vec())),
            (Key::Int(1), Value::Str(b"\x01\t\"".to_vec())),
            (Key::Int(2), Value::Str("😀".as_bytes().to_vec())),
            (Key::Int(3), Value::Str(b"\x7f".to_vec())),
        ]);
        assert_eq!(
            json_encode(&v).unwrap(),
            "[\"\\u65e5\\u672c\\u8a9e\\/\\u30c6\\u30b9\\u30c8\",\"\\u0001\\t\\\"\",\"\\ud83d\\ude00\",\"\x7f\"]"
        );
        assert_eq!(json_encode(&Value::Str(b"\xff".to_vec())), None);
    }

    #[test]
    fn json_list_or_object() {
        assert_eq!(
            json_str_of("a:2:{i:1;s:1:\"a\";i:2;s:1:\"b\";}").unwrap(),
            "{\"1\":\"a\",\"2\":\"b\"}"
        );
        assert_eq!(json_str_of("a:0:{}").unwrap(), "[]");
        assert_eq!(json_str_of("O:8:\"stdClass\":0:{}").unwrap(), "{}");
    }

    #[test]
    fn plaintext_scalars() {
        assert_eq!(plaintext(&Value::Bool(true)), b"1");
        assert_eq!(plaintext(&Value::Bool(false)), b"");
        assert_eq!(plaintext(&Value::Null), b"");
        assert_eq!(plaintext(&Value::Float(0.1 + 0.2)), b"0.3");
        assert_eq!(plaintext(&Value::Str(b"x".to_vec())), b"x");
    }
}
