//! WordPress のオプション API（wp-includes/option.php、WordPress 7.2.0）を PHP なしで移したもの。
//!
//! フック（フィルターとアクション）とオブジェクトキャッシュは動かない。それ以外の判断
//! （値の比較、シリアライズ、autoload の決め方、INSERT と UPDATE の使い分け）は WordPress と同じ。
//! バージョンによる違い（4.9 から。autoload は 6.6、古い名前の読み替えは 5.5、
//! is_serialized の "+" は 5.3 と E: は 6.1、maybe_unserialize の trim は 5.5、
//! wp_random_base の末尾の / は 7.2）は、wp-includes/version.php を見て切り替える。

use crate::serialized::{self, Key, Value};
use crate::{config::WpConfig, db, output};
use anyhow::{Result, bail};
use mysql::Conn;
use mysql::prelude::Queryable;

/// wp-includes/version.php の $wp_version（"6.6.2" や "6.6-RC1" を数にしたもの）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WpRelease {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// "-beta1" や "-RC1" などがついた開発版
    pub pre: bool,
}

/// WordPress のバージョン（わからなければ None。そのときは新しいほうに合わせる）。
pub type WpVersion = Option<WpRelease>;

/// WordPress のコードがそのバージョン以降のものか（開発版は、そのバージョンのコードとみなす）
pub fn at_least(version: WpVersion, want: (u32, u32)) -> bool {
    version.is_none_or(|v| (v.major, v.minor) >= want)
}

/// 修正が古いブランチにも入ったとき（セキュリティリリース）に、そのバージョンに入っているか。
/// `fixed` は (メジャー, マイナー, 修正の入ったパッチ番号)、`since` はそれより新しい版。
pub fn has_backport(version: WpVersion, fixed: &[(u32, u32, u32)], since: (u32, u32)) -> bool {
    let Some(v) = version else { return true };
    if (v.major, v.minor) >= since {
        return true;
    }
    fixed
        .iter()
        .any(|&(ma, mi, pa)| (ma, mi) == (v.major, v.minor) && v.patch >= pa)
}

/// WP-CLI の Utils\wp_version_compare( $since, '<' )（PHP の version_compare なので、
/// "6.6-RC1" は 6.6 より前になる）
pub fn wp_cli_before(version: WpVersion, since: (u32, u32)) -> bool {
    version.is_some_and(|v| {
        (v.major, v.minor) < since || ((v.major, v.minor) == since && v.patch == 0 && v.pre)
    })
}

pub struct Options<'a> {
    pub conn: &'a mut Conn,
    pub table: String,
    pub version: WpVersion,
    /// option_value 列の文字コードと長さ（sanitize_option で使う。最初に要ったときに調べる）
    pub column_info: Option<crate::sanitize::ColumnInfo>,
    /// テーブル接頭辞（{prefix}user_roles を読むのに使う）
    pub prefix: String,
    /// wp-config.php の場所（WPLANG で languages フォルダを探すのに使う）
    pub config_path: Option<std::path::PathBuf>,
}

/// PHP の empty()（オプション名に使う。"" と "0" が空）
fn php_empty(s: &str) -> bool {
    s.is_empty() || s == "0"
}

/// untrailingslashit（rtrim( $value, '/\\' )）。文字列でない値は PHP と同じく文字列にしてから
/// 削る（false や null は ""）。配列は TypeError。
pub fn untrailingslashit(v: Value) -> Result<Value> {
    let mut s = crate::sanitize::string_arg("rtrim", "Argument #1 ($string)", &v)?;
    while s.last().is_some_and(|&c| c == b'/' || c == b'\\') {
        s.pop();
    }
    Ok(Value::Str(s))
}

/// maybe_serialize。配列とオブジェクトはシリアライズし、シリアライズ済みに見える文字列は
/// もう一度シリアライズする（二重シリアライズ）。それ以外はそのまま。
pub fn maybe_serialize(v: &Value, flavor: serialized::Flavor) -> Value {
    match v {
        Value::Array(_) | Value::Object { .. } | Value::Custom { .. } | Value::Enum(_) => {
            Value::Str(serialized::serialize(v))
        }
        Value::Str(s) if serialized::is_serialized_as(s, false, flavor) => {
            Value::Str(serialized::serialize(v))
        }
        other => other.clone(),
    }
}

/// DB に書くときの文字列（wpdb は %s で埋める。true は "1"、false は ""、小数は PHP の文字列変換）。
fn db_string(v: &Value) -> Vec<u8> {
    output::plaintext(v)
}

/// PHP の ===。オブジェクトは別のインスタンスなら等しくないので、常に false。
pub fn identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((ka, va), (kb, vb))| ka == kb && identical(va, vb))
        }
        (Value::Enum(x), Value::Enum(y)) => x == y,
        _ => false,
    }
}

impl Options<'_> {
    pub fn new<'a>(conn: &'a mut Conn, cfg: &WpConfig, version: WpVersion) -> Result<Options<'a>> {
        Ok(Options {
            conn,
            table: db::table(cfg, "options")?,
            version,
            column_info: None,
            prefix: cfg.table_prefix.clone(),
            config_path: None,
        })
    }

    /// 名前が変わったオプション。WordPress 5.5 から、古い名前は新しい名前に読み替える。
    fn renamed(&self, option: &str) -> Option<&'static str> {
        if !at_least(self.version, (5, 5)) {
            return None;
        }
        match option {
            "blacklist_keys" => Some("disallowed_keys"),
            "comment_whitelist" => Some("comment_previously_approved"),
            _ => None,
        }
    }

    /// このバージョンの is_serialized と maybe_unserialize の違い
    pub fn flavor(&self) -> serialized::Flavor {
        serialized::Flavor {
            plus: at_least(self.version, (5, 3)),
            enum_token: at_least(self.version, (6, 1)),
            trim: at_least(self.version, (5, 5)),
        }
    }

    /// このバージョンの esc_url と wp_kses_bad_protocol の違い
    pub fn url_flavor(&self) -> crate::url::UrlFlavor {
        crate::url::UrlFlavor {
            ltrim: at_least(self.version, (5, 3)),
            sms: at_least(self.version, (5, 3)),
            irc6_ircs: at_least(self.version, (5, 6)),
            terminate_colon: at_least(self.version, (5, 3)),
            colon_entity: at_least(self.version, (5, 4)),
            http_fast_path: at_least(self.version, (6, 2)),
        }
    }

    fn raw(&mut self, option: &str) -> Result<Option<Vec<u8>>> {
        let sql = format!(
            "SELECT option_value FROM {} WHERE option_name = ? LIMIT 1",
            self.table
        );
        let row: Option<Option<Vec<u8>>> = self.conn.exec_first(sql, (option,))?;
        Ok(row.map(Option::unwrap_or_default))
    }

    /// get_option。ないときは false。
    pub fn get_option(&mut self, option: &str) -> Result<Value> {
        let option = option.trim_matches(|c| " \t\n\r\0\x0b".contains(c));
        if php_empty(option) {
            return Ok(Value::Bool(false));
        }
        if let Some(new) = self.renamed(option) {
            return self.get_option(new);
        }
        let Some(raw) = self.raw(option)? else {
            return Ok(Value::Bool(false));
        };
        if option == "home" && raw.is_empty() {
            return self.get_option("siteurl");
        }
        let mut value = Value::Str(raw);
        let trailing = ["siteurl", "home", "category_base", "tag_base"];
        if trailing.contains(&option)
            || (option == "wp_random_base" && at_least(self.version, (7, 2)))
        {
            value = untrailingslashit(value)?;
        }
        Ok(match value {
            Value::Str(s) => serialized::maybe_unserialize_wp(&s, self.flavor()),
            other => other,
        })
    }

    /// wp_determine_option_autoload_value（6.6 以降）。
    fn determine_autoload(&self, serialized_value: &Value, autoload: Option<&str>) -> &'static str {
        match autoload {
            Some("on" | "yes") => return "on",
            Some("off" | "no") => return "off",
            _ => {}
        }
        // wp_filter_default_autoload_value_via_option_size：150000 バイトを超えたら自動読み込みしない
        let bytes = db_string(serialized_value);
        let size = if bytes.is_empty() || bytes == b"0" {
            0
        } else {
            bytes.len()
        };
        if size > 150_000 { "auto-off" } else { "auto" }
    }

    fn check_name(option: &str) -> Result<Option<String>> {
        let option = option.trim_matches(|c| " \t\n\r\0\x0b".contains(c));
        if php_empty(option) {
            return Ok(None);
        }
        if option == "alloptions" || option == "notoptions" {
            bail!("{option} is a protected WP option and may not be modified");
        }
        Ok(Some(option.to_string()))
    }

    /// update_option。書き込んだら true。
    pub fn update_option(
        &mut self,
        option: &str,
        value: Value,
        autoload: Option<&str>,
    ) -> Result<bool> {
        let Some(option) = Self::check_name(option)? else {
            return Ok(false);
        };
        if let Some(new) = self.renamed(&option) {
            return self.update_option(new, value, autoload);
        }
        let value = self.sanitize_option(&option, value)?;
        let old_value = self.get_option(&option)?;

        if identical(&value, &old_value)
            || identical(
                &maybe_serialize(&value, self.flavor()),
                &maybe_serialize(&old_value, self.flavor()),
            )
        {
            return Ok(false);
        }
        if identical(&Value::Bool(false), &old_value) {
            // WordPress 6.6 より前は、ここで autoload を省くと yes になる
            let autoload = if at_least(self.version, (6, 6)) {
                autoload
            } else {
                autoload.or(Some("yes"))
            };
            return self.add_option(&option, value, autoload);
        }

        let serialized_value = maybe_serialize(&value, self.flavor());
        let mut new_autoload: Option<String> = None;
        if at_least(self.version, (6, 6)) {
            if autoload.is_some() {
                new_autoload = Some(
                    self.determine_autoload(&serialized_value, autoload)
                        .to_string(),
                );
            } else {
                // 自動で決めた値なら、大きさが変わったときに決め直す
                let sql = format!(
                    "SELECT autoload FROM {} WHERE option_name = ? LIMIT 1",
                    self.table
                );
                let raw: Option<String> = self.conn.exec_first(sql, (&option,))?;
                if let Some(raw) =
                    raw.filter(|r| ["auto-on", "auto-off", "auto"].contains(&r.as_str()))
                {
                    let a = self.determine_autoload(&serialized_value, None);
                    if a != raw {
                        new_autoload = Some(a.to_string());
                    }
                }
            }
        } else if let Some(a) = autoload {
            new_autoload = Some(if a == "no" { "no" } else { "yes" }.to_string());
        }

        let bytes = db_string(&serialized_value);
        let (sql, params): (String, Vec<mysql::Value>) = match &new_autoload {
            Some(a) => (
                format!(
                    "UPDATE {} SET `option_value` = ?, `autoload` = ? WHERE `option_name` = ?",
                    self.table
                ),
                vec![bytes.into(), a.as_str().into(), option.as_str().into()],
            ),
            None => (
                format!(
                    "UPDATE {} SET `option_value` = ? WHERE `option_name` = ?",
                    self.table
                ),
                vec![bytes.into(), option.as_str().into()],
            ),
        };
        self.conn.exec_drop(sql, params)?;
        Ok(self.conn.affected_rows() > 0)
    }

    /// add_option。update_option から、オプションがまだないときに呼ばれる。
    fn add_option(&mut self, option: &str, value: Value, autoload: Option<&str>) -> Result<bool> {
        let value = self.sanitize_option(option, value)?;
        let serialized_value = maybe_serialize(&value, self.flavor());
        let autoload = if at_least(self.version, (6, 6)) {
            self.determine_autoload(&serialized_value, autoload)
        } else if autoload == Some("no") {
            "no"
        } else {
            "yes"
        };
        let sql = format!(
            "INSERT INTO {} (`option_name`, `option_value`, `autoload`) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE `option_name` = VALUES(`option_name`), \
             `option_value` = VALUES(`option_value`), `autoload` = VALUES(`autoload`)",
            self.table
        );
        self.conn
            .exec_drop(sql, (option, db_string(&serialized_value), autoload))?;
        Ok(self.conn.affected_rows() > 0)
    }
}

/// PHP の json_decode($s, true)。失敗したら None（PHP の null と同じ扱い）。
/// オブジェクトは連想配列になり、数字のキーは整数キーになる。
pub fn json_decode(s: &[u8]) -> Option<Value> {
    let s = std::str::from_utf8(s).ok()?;
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    Some(from_json(v))
}

fn from_json(v: serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            // 整数に収まらない数や小数は float（PHP と同じ）
            None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        J::String(s) => Value::Str(s.into_bytes()),
        J::Array(items) => Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(i, v)| (Key::Int(i as i64), from_json(v)))
                .collect(),
        ),
        J::Object(map) => {
            let mut items: Vec<(Key, Value)> = Vec::new();
            for (k, v) in map {
                let key = match serialized::numeric_key(k.as_bytes()) {
                    Some(i) => Key::Int(i),
                    None => Key::Str(k.into_bytes()),
                };
                // "1" と 1 のように同じキーになったら、後の値で上書きする
                match items.iter_mut().find(|(ek, _)| *ek == key) {
                    Some(slot) => slot.1 = from_json(v),
                    None => items.push((key, from_json(v))),
                }
            }
            Value::Array(items)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: serialized::Flavor = serialized::Flavor::LATEST;

    fn s(v: &str) -> Value {
        Value::Str(v.as_bytes().to_vec())
    }

    #[test]
    fn maybe_serialize_like_wordpress() {
        assert_eq!(maybe_serialize(&s("hello"), L), s("hello"));
        // シリアライズ済みに見える文字列は二重にする
        assert_eq!(maybe_serialize(&s("i:5;"), L), s("s:4:\"i:5;\";"));
        assert_eq!(
            maybe_serialize(&Value::Array(vec![(Key::Int(0), s("a"))]), L),
            s("a:1:{i:0;s:1:\"a\";}")
        );
        assert_eq!(maybe_serialize(&Value::Int(5), L), Value::Int(5));
        // WordPress 5.3 より前は "+" つきの数をシリアライズ済みとみなさない
        let old = serialized::Flavor {
            plus: false,
            enum_token: false,
            trim: false,
        };
        assert_eq!(maybe_serialize(&s("i:+5;"), old), s("i:+5;"));
        assert_eq!(maybe_serialize(&s("i:+5;"), L), s("s:5:\"i:+5;\";"));
    }

    #[test]
    fn version_gates() {
        let v = |major, minor, patch, pre| {
            Some(WpRelease {
                major,
                minor,
                patch,
                pre,
            })
        };
        assert!(wp_cli_before(v(6, 6, 0, true), (6, 6)));
        assert!(!wp_cli_before(v(6, 6, 0, false), (6, 6)));
        assert!(wp_cli_before(v(6, 5, 9, false), (6, 6)));
        assert!(!wp_cli_before(None, (6, 6)));
        let fixed = [(7, 1, 5), (4, 9, 36)];
        assert!(has_backport(v(7, 1, 5, false), &fixed, (7, 2)));
        assert!(!has_backport(v(7, 1, 4, false), &fixed, (7, 2)));
        assert!(has_backport(v(7, 2, 0, false), &fixed, (7, 2)));
        assert!(!has_backport(v(4, 9, 35, false), &fixed, (7, 2)));
        assert!(!has_backport(v(4, 6, 99, false), &fixed, (7, 2)));
        assert!(has_backport(None, &fixed, (7, 2)));
    }

    #[test]
    fn json_decode_like_php() {
        assert_eq!(
            json_decode(br#"{"a":1,"5":"x","b":[true,null,1.5]}"#),
            Some(Value::Array(vec![
                (Key::Str(b"a".to_vec()), Value::Int(1)),
                (Key::Int(5), s("x")),
                (
                    Key::Str(b"b".to_vec()),
                    Value::Array(vec![
                        (Key::Int(0), Value::Bool(true)),
                        (Key::Int(1), Value::Null),
                        (Key::Int(2), Value::Float(1.5)),
                    ])
                ),
            ]))
        );
        assert_eq!(
            json_decode(b"99999999999999999999"),
            Some(Value::Float(1e20))
        );
        assert_eq!(json_decode(b"{bad"), None);
        assert_eq!(json_decode(b""), None);
    }

    #[test]
    fn identical_is_strict() {
        assert!(identical(&s("5"), &s("5")));
        assert!(!identical(&s("5"), &Value::Int(5)));
        let a = Value::Array(vec![(Key::Int(0), s("a")), (Key::Int(1), s("b"))]);
        let b = Value::Array(vec![(Key::Int(1), s("b")), (Key::Int(0), s("a"))]);
        assert!(!identical(&a, &b));
    }

    #[test]
    fn untrailingslash() {
        assert_eq!(
            untrailingslashit(s("http://a.test///")).unwrap(),
            s("http://a.test")
        );
        assert_eq!(untrailingslashit(s("C:\\x\\")).unwrap(), s("C:\\x"));
        assert_eq!(untrailingslashit(Value::Bool(false)).unwrap(), s(""));
    }
}
