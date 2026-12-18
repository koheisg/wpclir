//! search-replace の置き換え本体（WP-CLI の SearchReplacer と同じ規則）。DB には触らない。
//!
//! - シリアライズされた文字列はほどいてから中を置き換え、PHP と同じ形で書き戻す。
//!   中の文字列がさらにシリアライズされていれば、最後までほどく（二重シリアライズ）。
//! - 置き換えるのは値だけで、配列のキーには手を付けない。
//! - オブジェクトは stdClass だけ中を置き換える。WP-CLI は stdClass 以外のクラスを
//!   読み込まずにほどく（allowed_classes）ので、それ以外のクラスは中身ごとそのまま残す。
//! - ほどけない値（シリアライズされていない、または壊れている）はただの文字列として置き換える。
//! - JSON の中に入っている形（"http:\/\/example.com" や "\u65e5" など）も置き換える。

use crate::output;
use crate::serialized::{self, Value};

pub struct Replacer {
    from: Vec<u8>,
    to: Vec<u8>,
    /// from / to を json_encode して前後の " を外したもの
    from_json: Vec<u8>,
    to_json: Vec<u8>,
    /// --no-recurse-objects のときは false（オブジェクトの中を置き換えない）
    recurse_objects: bool,
}

impl Replacer {
    pub fn new(from: &[u8], to: &[u8], recurse_objects: bool) -> Self {
        Self {
            from: from.to_vec(),
            to: to.to_vec(),
            from_json: json_strip_quotes(from),
            to_json: json_strip_quotes(to),
            recurse_objects,
        }
    }

    /// 1 つのカラムの値を置き換えた結果を返す。結果が元と同じなら書き込み不要。
    /// 中身を置き換えられなかったクラス名を `skipped` に足す（WP-CLI の警告に使う）。
    pub fn run(&self, data: &[u8], skipped: &mut Vec<String>) -> Vec<u8> {
        // PHP の unserialize('b:0;') は false を返すので、WP-CLI はただの文字列として扱う
        match serialized::unserialize(data) {
            Ok(mut v) if v != Value::Bool(false) => {
                self.run_value(&mut v, skipped);
                serialized::serialize(&v)
            }
            _ => self.replace_str(data),
        }
    }

    fn run_value(&self, v: &mut Value, skipped: &mut Vec<String>) {
        match v {
            Value::Str(s) => *s = self.run(s, skipped),
            Value::Array(items) => {
                for (_, child) in items {
                    self.run_value(child, skipped);
                }
            }
            Value::Object { class, props } if self.recurse_objects => {
                if class.eq_ignore_ascii_case(b"stdClass") {
                    for (_, child) in props {
                        self.run_value(child, skipped);
                    }
                } else {
                    skipped.push(String::from_utf8_lossy(class).into_owned());
                }
            }
            Value::Custom { class, .. } if self.recurse_objects => {
                skipped.push(String::from_utf8_lossy(class).into_owned());
            }
            // 数値・真偽値・null・enum・参照（参照先のほうで置き換わる）はそのまま
            _ => {}
        }
    }

    fn replace_str(&self, s: &[u8]) -> Vec<u8> {
        let out = str_replace(&self.from, &self.to, s);
        if self.from_json != self.from {
            str_replace(&self.from_json, &self.to_json, &out)
        } else {
            out
        }
    }
}

/// PHP の str_replace と同じ。左から順に、重ならないように置き換える。空の from では何もしない。
fn str_replace(from: &[u8], to: &[u8], s: &[u8]) -> Vec<u8> {
    if from.is_empty() || s.len() < from.len() {
        return s.to_vec();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// WP-CLI の json_encode_strip_quotes。json_encode できなければ元のまま。
pub fn json_strip_quotes(s: &[u8]) -> Vec<u8> {
    match output::json_encode(&Value::Str(s.to_vec())) {
        Some(j) => j.as_bytes()[1..j.len() - 1].to_vec(),
        None => s.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(from: &str, to: &str, data: &str) -> (String, Vec<String>) {
        let mut skipped = Vec::new();
        let out =
            Replacer::new(from.as_bytes(), to.as_bytes(), true).run(data.as_bytes(), &mut skipped);
        (String::from_utf8(out).unwrap(), skipped)
    }

    #[test]
    fn plain_string() {
        assert_eq!(
            run("http://a.com", "https://b.jp", "see http://a.com/x").0,
            "see https://b.jp/x"
        );
        assert_eq!(run("aa", "b", "aaa").0, "ba");
        assert_eq!(run("", "x", "abc").0, "abc");
    }

    #[test]
    fn serialized_lengths_are_recounted() {
        assert_eq!(
            run(
                "http://a.com",
                "https://例え.jp",
                "a:1:{s:3:\"url\";s:14:\"http://a.com/x\";}"
            )
            .0,
            "a:1:{s:3:\"url\";s:19:\"https://例え.jp/x\";}"
        );
    }

    #[test]
    fn keys_are_left_alone() {
        assert_eq!(
            run("old", "new", "a:1:{s:3:\"old\";s:3:\"old\";}").0,
            "a:1:{s:3:\"old\";s:3:\"new\";}"
        );
    }

    #[test]
    fn double_serialized() {
        let inner = "a:1:{i:0;s:5:\"old/x\";}";
        let outer = format!("s:{}:\"{inner}\";", inner.len());
        let want_inner = "a:1:{i:0;s:7:\"new-1/x\";}";
        assert_eq!(
            run("old", "new-1", &outer).0,
            format!("s:{}:\"{want_inner}\";", want_inner.len())
        );
    }

    #[test]
    fn std_class_is_replaced_other_classes_are_skipped() {
        let (out, skipped) = run(
            "old",
            "new",
            "a:2:{i:0;O:8:\"stdClass\":1:{s:1:\"p\";s:3:\"old\";}i:1;O:3:\"Foo\":1:{s:1:\"p\";s:3:\"old\";}}",
        );
        assert_eq!(
            out,
            "a:2:{i:0;O:8:\"stdClass\":1:{s:1:\"p\";s:3:\"new\";}i:1;O:3:\"Foo\":1:{s:1:\"p\";s:3:\"old\";}}"
        );
        assert_eq!(skipped, vec!["Foo".to_string()]);
    }

    #[test]
    fn no_recurse_objects() {
        let mut skipped = Vec::new();
        let r = Replacer::new(b"old", b"new", false);
        let data = b"O:8:\"stdClass\":1:{s:1:\"p\";s:3:\"old\";}";
        assert_eq!(r.run(data, &mut skipped), data);
        assert!(skipped.is_empty());
    }

    #[test]
    fn broken_serialized_is_plain_string() {
        // 長さが合わないのでほどけない。ただの文字列として置き換える（WP-CLI と同じ）
        assert_eq!(run("old", "new", "s:9:\"old\";").0, "s:9:\"new\";");
        assert_eq!(run("0", "1", "b:0;").0, "b:1;");
    }

    #[test]
    fn json_escaped_forms() {
        assert_eq!(
            run(
                "http://a.com/日本",
                "https://b.jp",
                "{\"u\":\"http:\\/\\/a.com\\/\\u65e5\\u672c\"}"
            )
            .0,
            "{\"u\":\"https:\\/\\/b.jp\"}"
        );
    }

    #[test]
    fn unchanged_when_no_match() {
        let data = "a:1:{i:0;d:0.5;}";
        assert_eq!(run("zzz", "y", data).0, data);
    }
}
