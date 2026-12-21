//! search-replace の置き換え本体（WP-CLI の SearchReplacer と同じ規則）。DB には触らない。
//!
//! - シリアライズされた文字列はほどいてから中を置き換え、PHP と同じ形で書き戻す。
//!   中の文字列がさらにシリアライズされていれば、最後までほどく（二重シリアライズ）。
//! - 置き換えるのは値だけで、配列のキーには手を付けない。
//! - オブジェクトは stdClass だけ中を置き換える。WP-CLI は stdClass 以外のクラスを
//!   読み込まずにほどく（allowed_classes）ので、それ以外のクラスは中身ごとそのまま残す。
//! - ほどけない値（シリアライズされていない、または壊れている）はただの文字列として置き換える。
//! - 正規表現は各文字列で limit をリセットし、JSON 用の別形式への置換はしない。
//! - リテラル置換は JSON の中に入っている形（"http:\/\/example.com" や "\u65e5" など）も置き換える。

use crate::serialized::{self, Value};
use crate::{output, regex_replace::RegexReplacer};

enum Mode {
    Literal {
        from: Vec<u8>,
        to: Vec<u8>,
        from_json: Vec<u8>,
        to_json: Vec<u8>,
    },
    Regex(RegexReplacer),
}

pub struct Replacer {
    mode: Mode,
    recurse_objects: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Warning {
    SkippedClass(String),
    RegexError,
}
impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SkippedClass(class) => write!(
                f,
                "Skipping an uninitialized class \"{class}\", replacements might not be complete."
            ),
            // 本家 SearchReplacer は preg_replace の戻り値 null をエラー名のキーにするため、
            // 実際の PCRE エラー種別によらずこの文言になる。
            Self::RegexError => {
                f.write_str("The provided regular expression threw a PCRE error - <unknown error>")
            }
        }
    }
}

impl Replacer {
    pub fn new(from: &[u8], to: &[u8], recurse_objects: bool) -> Self {
        Self {
            mode: Mode::Literal {
                from: from.to_vec(),
                to: to.to_vec(),
                from_json: json_strip_quotes(from),
                to_json: json_strip_quotes(to),
            },
            recurse_objects,
        }
    }

    pub fn regex(regex: RegexReplacer, recurse_objects: bool) -> Self {
        Self {
            mode: Mode::Regex(regex),
            recurse_objects,
        }
    }

    pub fn is_regex(&self) -> bool {
        matches!(self.mode, Mode::Regex(_))
    }

    /// None は PHP の null。呼び出し側は元の文字列と型が違う行を更新・集計しない。
    /// 中の文字列のエラーは Value::Null として保ち、外側の配列などは再シリアライズする。
    pub fn run(&self, data: &[u8], warnings: &mut Vec<Warning>) -> Option<Vec<u8>> {
        // PHP の unserialize('b:0;') は false を返すので、WP-CLI はただの文字列として扱う。
        match serialized::unserialize(data) {
            Ok(mut v) if v != Value::Bool(false) => {
                self.run_value(&mut v, warnings);
                Some(serialized::serialize(&v))
            }
            _ => self.replace_str(data, warnings),
        }
    }

    fn run_value(&self, v: &mut Value, warnings: &mut Vec<Warning>) {
        match v {
            Value::Str(s) => *v = self.run(s, warnings).map(Value::Str).unwrap_or(Value::Null),
            Value::Array(items) => {
                for (_, child) in items {
                    self.run_value(child, warnings);
                }
            }
            Value::Object { class, props } if self.recurse_objects => {
                if class.eq_ignore_ascii_case(b"stdClass") {
                    for (_, child) in props {
                        self.run_value(child, warnings);
                    }
                } else {
                    warnings.push(Warning::SkippedClass(
                        String::from_utf8_lossy(class).into_owned(),
                    ));
                }
            }
            Value::Custom { class, .. } if self.recurse_objects => {
                warnings.push(Warning::SkippedClass(
                    String::from_utf8_lossy(class).into_owned(),
                ));
            }
            _ => {}
        }
    }

    fn replace_str(&self, s: &[u8], warnings: &mut Vec<Warning>) -> Option<Vec<u8>> {
        match &self.mode {
            Mode::Literal {
                from,
                to,
                from_json,
                to_json,
            } => {
                let out = str_replace(from, to, s);
                Some(if from_json != from {
                    str_replace(from_json, to_json, &out)
                } else {
                    out
                })
            }
            Mode::Regex(regex) => match regex.replace(s) {
                Ok(replaced) => Some(replaced.bytes),
                Err(_) => {
                    warnings.push(Warning::RegexError);
                    None
                }
            },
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
        (
            String::from_utf8(out.unwrap()).unwrap(),
            skipped
                .into_iter()
                .map(|w| match w {
                    Warning::SkippedClass(class) => class,
                    Warning::RegexError => panic!("literal replacement cannot have regex errors"),
                })
                .collect(),
        )
    }

    fn regex(pattern: &str, to: &str, limit: Option<&str>, recurse: bool) -> Replacer {
        Replacer::regex(
            RegexReplacer::new(pattern, to.as_bytes(), "", None, limit).unwrap(),
            recurse,
        )
    }

    #[test]
    fn regex_limit_resets_for_each_leaf_and_keeps_keys() {
        let input = br#"a:2:{s:3:"old";s:7:"old old";i:1;s:7:"old old";}"#;
        let mut warnings = Vec::new();
        assert_eq!(
            regex("old", "日本", Some("1"), true)
                .run(input, &mut warnings)
                .unwrap(),
            "a:2:{s:3:\"old\";s:10:\"日本 old\";i:1;s:10:\"日本 old\";}".as_bytes()
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn regex_double_serialization_recounts_all_lengths() {
        let inner = br#"a:1:{i:0;s:7:"old old";}"#;
        let input = serialized::serialize(&Value::Str(inner.to_vec()));
        let expected_inner = br#"a:1:{i:0;s:6:"XX old";}"#;
        let expected = serialized::serialize(&Value::Str(expected_inner.to_vec()));
        assert_eq!(
            regex("o(ld)", "XX", Some("1"), true).run(&input, &mut Vec::new()),
            Some(expected)
        );
    }

    #[test]
    fn regex_errors_preserve_php_null_at_the_correct_level() {
        let r = Replacer::regex(
            RegexReplacer::new(".", b"x", "u", None, None).unwrap(),
            true,
        );
        let mut warnings = Vec::new();
        assert_eq!(r.run(b"\xff", &mut warnings), None);
        let data = serialized::serialize(&Value::Array(vec![(
            serialized::Key::Int(0),
            Value::Str(vec![255]),
        )]));
        assert_eq!(r.run(&data, &mut warnings).unwrap(), b"a:1:{i:0;N;}");
        let data = serialized::serialize(&Value::Str(vec![255]));
        assert_eq!(r.run(&data, &mut warnings).unwrap(), b"N;");
        assert_eq!(
            warnings,
            [
                Warning::RegexError,
                Warning::RegexError,
                Warning::RegexError
            ]
        );
    }

    #[test]
    fn regex_does_not_replace_json_escaped_alternatives() {
        let input = br#"http://old http:\/\/old"#;
        assert_eq!(
            regex("http://old", "new", None, true)
                .run(input, &mut Vec::new())
                .unwrap(),
            br#"new http:\/\/old"#
        );
    }

    #[test]
    fn regex_object_recursion_and_class_warnings() {
        let data = br#"a:2:{i:0;O:8:"stdClass":1:{s:3:"old";s:3:"old";}i:1;O:3:"Foo":1:{s:1:"p";s:3:"old";}}"#;
        let mut warnings = Vec::new();
        assert_eq!(regex("old", "long", None, true).run(data, &mut warnings).unwrap(),
            br#"a:2:{i:0;O:8:"stdClass":1:{s:3:"old";s:4:"long";}i:1;O:3:"Foo":1:{s:1:"p";s:3:"old";}}"#);
        assert_eq!(warnings, [Warning::SkippedClass("Foo".into())]);
        warnings.clear();
        assert_eq!(
            regex("old", "long", None, false)
                .run(data, &mut warnings)
                .unwrap(),
            data
        );
        assert!(warnings.is_empty());
    }

    /// Actual WP-CLI SearchReplacer comparison: input/output byte arrays preserve invalid UTF-8.
    #[test]
    #[ignore]
    fn serialized_regex_dump() {
        let cases =
            std::fs::read_to_string(std::env::var("SERIALIZED_REGEX_CASES").unwrap()).unwrap();
        let mut out = String::new();
        for line in cases.lines() {
            let c: serde_json::Value = serde_json::from_str(line).unwrap();
            let bytes = |key: &str| {
                c[key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n.as_u64().unwrap() as u8)
                    .collect::<Vec<_>>()
            };
            let r = Replacer::regex(
                RegexReplacer::new(
                    c["pattern"].as_str().unwrap(),
                    &bytes("replacement"),
                    c["flags"].as_str().unwrap(),
                    c["delimiter"].as_str(),
                    c["limit"].as_str(),
                )
                .unwrap(),
                c["recurse"].as_bool().unwrap(),
            );
            let mut warnings = Vec::new();
            let result = r.run(&bytes("subject"), &mut warnings);
            out.push_str(&serde_json::json!({"result": result, "warnings": warnings.iter().map(ToString::to_string).collect::<Vec<_>>()}).to_string());
            out.push('\n');
        }
        std::fs::write(std::env::var("SERIALIZED_REGEX_OUT").unwrap(), out).unwrap();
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
        assert_eq!(r.run(data, &mut skipped).unwrap(), data);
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
