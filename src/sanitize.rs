//! sanitize_option（wp-includes/formatting.php、WordPress 7.2.0）を PHP なしで移したもの。
//!
//! オプションごとの規則と、そこで使う PHP の型変換（(int)、(string)、trim、explode など）を
//! PHP 8 と同じ結果になるように書いている。フィルター（sanitize_option_{$option}）は動かない。
//!
//! PHP が TypeError で止まる入力（配列を explode に渡すなど）は、WP-CLI では PHP の
//! Fatal error になる。wpr では同じ文言の Error にする。

use crate::html;
use crate::options::{Options, at_least, has_backport};
use crate::output;
use crate::serialized::{Key, Value};
use crate::timezones::{TIMEZONES, TIMEZONES_ALL};
use crate::url;
use anyhow::{Result, bail};
use mysql::prelude::Queryable;

// ---------------------------------------------------------------- PHP の型変換

/// PHP の型名（TypeError の文言に使う）
fn type_name(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(_) => "bool".into(),
        Value::Int(_) => "int".into(),
        Value::Float(_) => "float".into(),
        Value::Str(_) => "string".into(),
        Value::Array(_) => "array".into(),
        Value::Object { class, .. } | Value::Custom { class, .. } => {
            String::from_utf8_lossy(class).into_owned()
        }
        Value::Enum(e) => {
            let e = String::from_utf8_lossy(e);
            e.split(':').next().unwrap_or_default().to_string()
        }
        Value::Ref { .. } => "mixed".into(),
    }
}

/// 文字列を受け取る組み込み関数に渡したときの変換（strict_types なし）。
/// null は "" になり（PHP 8.1 からは非推奨の警告つき）、配列とオブジェクトは TypeError。
pub fn string_arg(func: &str, arg: &str, v: &Value) -> Result<Vec<u8>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => {
            Ok(output::plaintext(v))
        }
        other => bail!(
            "Uncaught TypeError: {func}(): {arg} must be of type string, {} given",
            type_name(other)
        ),
    }
}

/// (string) $value。配列は "Array"（警告つき）、オブジェクトは変換できずに Error。
fn to_string(v: &Value) -> Result<Vec<u8>> {
    match v {
        Value::Array(_) => Ok(b"Array".to_vec()),
        Value::Object { class, .. } | Value::Custom { class, .. } => bail!(
            "Uncaught Error: Object of class {} could not be converted to string",
            String::from_utf8_lossy(class)
        ),
        Value::Enum(_) | Value::Ref { .. } => bail!(
            "Uncaught Error: Object of class {} could not be converted to string",
            type_name(v)
        ),
        other => Ok(output::plaintext(other)),
    }
}

/// 小数から整数への (int)（PHP 8 の 64 ビット版）。範囲外は 2^64 で割った余りになる。
fn float_to_int(d: f64) -> i64 {
    if !d.is_finite() {
        return 0;
    }
    // ZEND_DOUBLE_FITS_LONG
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&d) {
        return d as i64;
    }
    let two_pow_64 = 18_446_744_073_709_551_616.0_f64;
    let mut dmod = d % two_pow_64;
    if dmod < 0.0 {
        // -2^63 はそのまま表せる
        if dmod == -9_223_372_036_854_775_808.0 {
            return i64::MIN;
        }
        dmod += two_pow_64;
    }
    if dmod >= 9_223_372_036_854_775_808.0 {
        dmod -= two_pow_64;
    }
    dmod as i64
}

/// 文字列から整数への (int)。先頭の空白を飛ばし、読めるところまで数として読む。
/// 整数の形なら範囲外は端に寄せ、小数や指数の形なら小数として読んでから端に寄せる（無限大は 0）。
fn str_to_int(s: &[u8]) -> i64 {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        i += 1;
    }
    let start = i;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - digits_start;
    let mut is_float = false;
    let mut end = i;
    if i < s.len() && s[i] == b'.' {
        let mut j = i + 1;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        if int_digits > 0 || j > i + 1 {
            is_float = true;
            i = j;
            end = j;
        }
    }
    if int_digits == 0 && !is_float {
        return 0;
    }
    if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        let mut j = i + 1;
        if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            is_float = true;
            end = j;
        }
    }
    let text = std::str::from_utf8(&s[start..end]).unwrap_or("0");
    if !is_float {
        return match text.parse::<i64>() {
            Ok(n) => n,
            Err(_) if text.starts_with('-') => i64::MIN,
            Err(_) => i64::MAX,
        };
    }
    let d: f64 = text.parse().unwrap_or(0.0);
    // zend_dval_to_lval_cap
    if !d.is_finite() {
        0
    } else if d >= 9_223_372_036_854_775_808.0 {
        i64::MAX
    } else if d < -9_223_372_036_854_775_808.0 {
        i64::MIN
    } else {
        d as i64
    }
}

/// (int) $value
fn to_int(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Bool(b) => *b as i64,
        Value::Int(i) => *i,
        Value::Float(f) => float_to_int(*f),
        Value::Str(s) => str_to_int(s),
        Value::Array(a) => !a.is_empty() as i64,
        // オブジェクトは 1（警告つき）
        _ => 1,
    }
}

/// abs() に整数を渡したとき。PHP_INT_MIN だけは小数になる。
fn abs_int(i: i64) -> Value {
    match i.checked_abs() {
        Some(a) => Value::Int(a),
        None => Value::Float(-(i as f64)),
    }
}

/// is_numeric
fn is_numeric(v: &Value) -> bool {
    match v {
        Value::Int(_) | Value::Float(_) => true,
        Value::Str(s) => output::php_numeric(s).is_some(),
        _ => false,
    }
}

/// trim の既定の文字（" \t\n\r\0\x0B"）
fn trim_bytes(s: &[u8]) -> Vec<u8> {
    crate::serialized::php_trim(s).to_vec()
}

/// array_filter( array_map( 'trim', $value ) ) を値だけの並びで返す（キーは使わないので捨てる）。
/// array_filter は "" と "0" を落とす。
fn trim_filter(items: &[(Key, Value)]) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for (_, v) in items {
        let t = trim_bytes(&string_arg("trim", "Argument #1 ($string)", v)?);
        if !(t.is_empty() || t == b"0") {
            out.push(t);
        }
    }
    Ok(out)
}

/// explode( $sep, $value ) を、配列の要素の形で返す。
fn explode(sep: u8, v: &Value) -> Result<Vec<(Key, Value)>> {
    let s = string_arg("explode", "Argument #2 ($string)", v)?;
    Ok(s.split(|&c| c == sep)
        .enumerate()
        .map(|(i, part)| (Key::Int(i as i64), Value::Str(part.to_vec())))
        .collect())
}

fn list(items: Vec<Vec<u8>>) -> Value {
    Value::Array(
        items
            .into_iter()
            .enumerate()
            .map(|(i, s)| (Key::Int(i as i64), Value::Str(s)))
            .collect(),
    )
}

fn join(items: &[Vec<u8>], sep: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.extend_from_slice(s);
    }
    out
}

// ---------------------------------------------------------------- 列の文字コード

/// wpdb::strip_invalid_text の UTF-8 の正規表現と同じ。正しい並びだけを残し、それ以外は 1 バイトずつ捨てる。
/// utf8（utf8mb3）では 4 バイトの文字（絵文字など）も捨てる。
pub fn strip_invalid_utf8(s: &[u8], mb4: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    let cont = |b: Option<&u8>, lo: u8, hi: u8| b.is_some_and(|&b| (lo..=hi).contains(&b));
    while i < s.len() {
        let b = s[i];
        let n = match b {
            0x00..=0x7f => 1,
            0xc2..=0xdf if cont(s.get(i + 1), 0x80, 0xbf) => 2,
            0xe0 if cont(s.get(i + 1), 0xa0, 0xbf) && cont(s.get(i + 2), 0x80, 0xbf) => 3,
            0xe1..=0xec | 0xee | 0xef
                if cont(s.get(i + 1), 0x80, 0xbf) && cont(s.get(i + 2), 0x80, 0xbf) =>
            {
                3
            }
            0xed if cont(s.get(i + 1), 0x80, 0x9f) && cont(s.get(i + 2), 0x80, 0xbf) => 3,
            0xf0 if mb4
                && cont(s.get(i + 1), 0x90, 0xbf)
                && cont(s.get(i + 2), 0x80, 0xbf)
                && cont(s.get(i + 3), 0x80, 0xbf) =>
            {
                4
            }
            0xf1..=0xf3
                if mb4
                    && cont(s.get(i + 1), 0x80, 0xbf)
                    && cont(s.get(i + 2), 0x80, 0xbf)
                    && cont(s.get(i + 3), 0x80, 0xbf) =>
            {
                4
            }
            0xf4 if mb4
                && cont(s.get(i + 1), 0x80, 0x8f)
                && cont(s.get(i + 2), 0x80, 0xbf)
                && cont(s.get(i + 3), 0x80, 0xbf) =>
            {
                4
            }
            _ => 0,
        };
        if n == 0 {
            i += 1;
        } else {
            out.extend_from_slice(&s[i..i + n]);
            i += n;
        }
    }
    out
}

/// 列の長さ（wpdb::get_col_length）。true なら長さはバイト数、false なら文字数。
fn col_length(col_type: &str) -> Option<(bool, u64)> {
    let (ty, rest) = match col_type.split_once('(') {
        Some((t, r)) => (t, Some(r)),
        None => (col_type, None),
    };
    // (int) trim( '191)', ')' )。"10) unsigned" のような形は数字の部分だけ読む
    let len = || {
        rest.map(|r| str_to_int(r.trim_matches(')').as_bytes()).max(0) as u64)
            .unwrap_or(0)
    };
    match ty.to_ascii_lowercase().as_str() {
        "char" | "varchar" => Some((false, len())),
        "binary" | "varbinary" => Some((true, len())),
        "tinyblob" | "tinytext" => Some((true, 255)),
        "blob" | "text" => Some((true, 65_535)),
        "mediumblob" | "mediumtext" => Some((true, 16_777_215)),
        "longblob" | "longtext" => Some((true, 4_294_967_295)),
        _ => None,
    }
}

/// SHOW FULL COLUMNS で調べた options テーブルの情報
#[derive(Clone)]
pub struct ColumnInfo {
    /// option_value の文字コード（文字列の列でなければ None）
    charset: Option<String>,
    length: Option<(bool, u64)>,
}

/// strip_invalid_text_for_column がうまくいかなかったとき（WP_Error）
struct WpError {
    code: &'static str,
    /// WordPress 5.9 より前は文言がない（""）
    message: String,
}

/// WP_Error のオブジェクト（serialize したときの形）。`additional_data` は 5.6 からあるプロパティ。
fn wp_error_object(e: &WpError, additional_data: bool) -> Value {
    let mut props = vec![
        (
            Key::Str(b"errors".to_vec()),
            Value::Array(vec![(
                Key::Str(e.code.as_bytes().to_vec()),
                Value::Array(vec![(
                    Key::Int(0),
                    Value::Str(e.message.clone().into_bytes()),
                )]),
            )]),
        ),
        (Key::Str(b"error_data".to_vec()), Value::Array(vec![])),
    ];
    if additional_data {
        props.push((
            Key::Str(b"\0*\0additional_data".to_vec()),
            Value::Array(vec![]),
        ));
    }
    Value::Object {
        class: b"WP_Error".to_vec(),
        props,
    }
}

impl Options<'_> {
    /// wpdb::get_col_charset と get_col_length を options.option_value について調べる。
    fn option_value_column(&mut self) -> Result<Result<ColumnInfo, WpError>> {
        if let Some(info) = &self.column_info {
            return Ok(Ok(info.clone()));
        }
        let rows: Vec<mysql::Row> = match self
            .conn
            .query(format!("SHOW FULL COLUMNS FROM {}", self.table))
        {
            Ok(rows) if !rows.is_empty() => rows,
            _ => {
                return Ok(Err(self.wp_error(
                    "wpdb_get_table_charset_failure",
                    "Could not retrieve table charset.",
                )));
            }
        };
        let text = |row: &mysql::Row, name: &str| -> Option<String> {
            row.get_opt::<Option<String>, _>(name)
                .and_then(|r| r.ok())
                .flatten()
        };
        let mut charsets: Vec<String> = Vec::new();
        let mut binary = false;
        let mut column: Option<(Option<String>, String)> = None;
        for row in &rows {
            let field = text(row, "Field").unwrap_or_default();
            let collation = text(row, "Collation").filter(|c| !c.is_empty());
            let ty = text(row, "Type").unwrap_or_default();
            if let Some(c) = &collation {
                let cs = c.split('_').next().unwrap_or_default().to_ascii_lowercase();
                if !charsets.contains(&cs) {
                    charsets.push(cs);
                }
            }
            let base = ty
                .split('(')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            if [
                "BINARY",
                "VARBINARY",
                "TINYBLOB",
                "MEDIUMBLOB",
                "BLOB",
                "LONGBLOB",
            ]
            .contains(&base.as_str())
            {
                binary = true;
            }
            if field.eq_ignore_ascii_case("option_value") {
                column = Some((collation, ty));
            }
        }
        // テーブルの文字コード（列がないときに使う）
        let table_charset = if binary {
            Some("binary".to_string())
        } else {
            table_charset(charsets)
        };
        let info = match column {
            None => ColumnInfo {
                charset: table_charset,
                length: None,
            },
            Some((collation, ty)) => ColumnInfo {
                charset: collation.map(|c| c.split('_').next().unwrap_or_default().to_string()),
                length: col_length(&ty),
            },
        };
        self.column_info = Some(info.clone());
        Ok(Ok(info))
    }

    /// new WP_Error( $code, __( $message ) )。WordPress 5.9 より前は文言なし。
    fn wp_error(&self, code: &'static str, message: &str) -> WpError {
        WpError {
            code,
            message: if at_least(self.version, (5, 9)) {
                message.into()
            } else {
                String::new()
            },
        }
    }

    /// wpdb::strip_invalid_text_for_column( $wpdb->options, 'option_value', $value )
    fn strip_invalid_text(&mut self, value: Value) -> Result<Result<Value, WpError>> {
        // 前の sanitize_option が返した WP_Error（5.9 より前）は、そのまま is_wp_error が真になる
        if let Value::Object { class, props } = &value
            && class == b"WP_Error"
        {
            let mut code: &'static str = "wpdb_strip_invalid_text_failure";
            if let Some((_, Value::Array(errors))) = props.first()
                && let Some((Key::Str(c), _)) = errors.first()
                && c == b"wpdb_get_table_charset_failure"
            {
                code = "wpdb_get_table_charset_failure";
            }
            return Ok(Err(WpError {
                code,
                message: String::new(),
            }));
        }
        let Value::Str(s) = value else {
            return Ok(Ok(value));
        };
        let info = match self.option_value_column()? {
            Ok(info) => info,
            Err(e) => return Ok(Err(e)),
        };
        let Some(charset) = info.charset else {
            return Ok(Ok(Value::Str(s)));
        };
        let mut s = s;
        let (by_byte, length) = match info.length {
            Some((by_byte, len)) => (by_byte, Some(len)),
            None => (false, None),
        };
        let ascii = s.is_ascii();
        if charset == "latin1" || ascii || by_byte {
            if let Some(len) = length
                && s.len() as u64 > len
            {
                s.truncate(len as usize);
            }
            if charset == "latin1" || ascii {
                return Ok(Ok(Value::Str(s)));
            }
        }
        if ["utf8", "utf8mb3", "utf8mb4"].contains(&charset.as_str()) {
            let mut s = strip_invalid_utf8(&s, charset == "utf8mb4");
            if let Some(len) = length {
                // mb_strlen / mb_substr（ここでは正しい UTF-8 なので文字の数で数える）
                let text = String::from_utf8_lossy(&s).into_owned();
                if text.chars().count() as u64 > len {
                    s = text
                        .chars()
                        .take(len as usize)
                        .collect::<String>()
                        .into_bytes();
                }
            }
            return Ok(Ok(Value::Str(s)));
        }
        // ほかの文字コードは DB に変換させる
        if !charset
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Ok(Err(self.wp_error(
                "wpdb_strip_invalid_text_failure",
                "Could not strip invalid text.",
            )));
        }
        let conn_charset: Option<String> =
            self.conn.query_first("SELECT @@character_set_connection")?;
        let conn_charset = conn_charset
            .filter(|c| c.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or_else(|| "utf8mb4".into());
        let convert_as = if by_byte { "binary" } else { charset.as_str() };
        let sql = match length {
            Some(len) => format!(
                "SELECT CONVERT( LEFT( CONVERT( ? USING {convert_as} ), {len} ) USING {conn_charset} ) AS x_option_value"
            ),
            None if convert_as != "binary" => format!(
                "SELECT CONVERT( CONVERT( ? USING {convert_as} ) USING {conn_charset} ) AS x_option_value"
            ),
            // 何も問い合わせずに "SELECT " だけを送って失敗する（WordPress と同じ）
            None => {
                return Ok(Err(self.wp_error(
                    "wpdb_strip_invalid_text_failure",
                    "Could not strip invalid text.",
                )));
            }
        };
        let row: Option<Option<Vec<u8>>> = match self.conn.exec_first(sql, (s.clone(),)) {
            Ok(row) => row,
            Err(_) => {
                return Ok(Err(self.wp_error(
                    "wpdb_strip_invalid_text_failure",
                    "Could not strip invalid text.",
                )));
            }
        };
        Ok(match row {
            Some(Some(v)) => Ok(Value::Str(v)),
            // 結果が NULL のときは元の値のまま（isset が false）
            Some(None) => Ok(Value::Str(s)),
            None => Err(self.wp_error(
                "wpdb_strip_invalid_text_failure",
                "Could not strip invalid text.",
            )),
        })
    }

    /// esc_html が使う文字コード（htmlspecialchars に渡すもの, wp_check_invalid_utf8 が UTF-8 とみなすか）。
    /// 6.6 からは _canonical_charset と is_utf8_charset。それより前は、htmlspecialchars には
    /// 自動読み込みのオプション（wp_load_alloptions）の生の値を、UTF-8 の判定には get_option を使う。
    fn esc_html_charset(&mut self) -> Result<(String, bool)> {
        if at_least(self.version, (6, 6)) {
            let charset = self.blog_charset()?;
            let is_utf8 = charset == "UTF-8";
            return Ok((charset, is_utf8));
        }
        let sql = format!(
            "SELECT option_value FROM {} WHERE option_name = 'blog_charset' AND autoload = 'yes' LIMIT 1",
            self.table
        );
        let raw: Option<Option<Vec<u8>>> = self.conn.query_first(sql)?;
        let raw = String::from_utf8_lossy(&raw.flatten().unwrap_or_default()).into_owned();
        let charset = if ["utf8", "utf-8", "UTF8"].contains(&raw.as_str()) {
            "UTF-8".to_string()
        } else {
            raw
        };
        let value = self.get_option("blog_charset")?;
        let list: [&[u8]; 4] = [b"utf8", b"utf-8", b"UTF8", b"UTF-8"];
        let is_utf8 = if at_least(self.version, (5, 5)) {
            matches!(&value, Value::Str(s) if list.contains(&s.as_slice()))
        } else {
            list.iter().any(|c| loose_eq_str(c, &value))
        };
        Ok((charset, is_utf8))
    }

    /// _wp_emoji_list( 'partials' ) のこの項目が、このバージョンにあるか
    fn has_emoji(&self, partial: &str) -> bool {
        match crate::html_tables::EMOJI_ADDED
            .iter()
            .find(|(e, _, _)| *e == partial)
        {
            None => true,
            Some((_, since, backport)) => has_backport(self.version, backport.as_slice(), *since),
        }
    }

    /// get_option( 'blog_charset' ) を option_blog_charset のフィルター（_canonical_charset）に通したもの
    fn blog_charset(&mut self) -> Result<String> {
        let v = self.get_option("blog_charset")?;
        let s = match &v {
            Value::Array(_) => "Array".to_string(),
            other => String::from_utf8_lossy(&output::plaintext(other)).into_owned(),
        };
        Ok(html::canonical_charset(&s))
    }

    /// get_available_languages() と、wp-config.php の WPLANG（マルチサイトでなく、'' と en_US 以外のとき）
    fn allowed_languages(&mut self) -> Result<Vec<Vec<u8>>> {
        use crate::constants::{Const, Constants};
        let Some(path) = self.config_path.clone() else {
            return Ok(Vec::new());
        };
        let consts = Constants::load(&path);
        let string_const = |name: &str| -> Result<Option<String>> {
            match consts.get(name) {
                None => Ok(None),
                Some(c) => match c.as_php_string() {
                    Some(s) => Ok(Some(s)),
                    None => bail!(
                        "wp-config.php の {name} を読めません（{c:?}）。文字列で書いてください"
                    ),
                },
            }
        };
        let abspath = string_const("ABSPATH")?.unwrap_or_default();
        let lang_dir = match string_const("WP_LANG_DIR")? {
            Some(d) => d,
            None => {
                // wp_set_lang_dir
                let content = string_const("WP_CONTENT_DIR")?
                    .unwrap_or_else(|| format!("{abspath}wp-content"));
                let content_langs = format!("{content}/languages");
                let core_langs = format!("{abspath}wp-includes/languages");
                if std::path::Path::new(&content_langs).is_dir()
                    || !std::path::Path::new(&core_langs).is_dir()
                {
                    content_langs
                } else {
                    core_langs
                }
            }
        };
        let mut langs = available_languages(&lang_dir, at_least(self.version, (6, 5)));
        // is_multisite()
        let multisite = match consts.get("MULTISITE") {
            Some(c) => !matches!(c.as_php_string().as_deref(), Some("" | "0")),
            None => ["SUBDOMAIN_INSTALL", "VHOST", "SUNRISE"]
                .iter()
                .any(|n| consts.get(n).is_some()),
        };
        // '' !== WPLANG && 'en_US' !== WPLANG は型も比べるので、文字列でない WPLANG も足される。
        // ただし in_array( ..., true ) で文字列の値と同じになることはないので、文字列だけ見ればよい
        if !multisite
            && let Some(Const::Str(w)) = consts.get("WPLANG")
            && !w.is_empty()
            && w != "en_US"
        {
            langs.push(w.clone().into_bytes());
        }
        Ok(langs)
    }

    /// sanitize_option( $option, $value )
    pub fn sanitize_option(&mut self, option: &str, value: Value) -> Result<Value> {
        let mut error: Option<String> = None;
        let mut wp_error: Option<WpError> = None;
        let ver = self.version;
        // WordPress 5.5 で blacklist_keys から名前が変わった
        let keys_option = if at_least(ver, (5, 5)) {
            "disallowed_keys"
        } else {
            "blacklist_keys"
        };
        let value = match option {
            // まだ分岐がなかったバージョン
            "fileupload_maxk" if !at_least(ver, (6, 1)) => value,
            "wp_random_base" if !at_least(ver, (7, 2)) => value,
            "show_on_front" if !has_backport(ver, SHOW_ON_FRONT_FIXED, (7, 2)) => value,

            "thumbnail_size_w"
            | "thumbnail_size_h"
            | "medium_size_w"
            | "medium_size_h"
            | "medium_large_size_w"
            | "medium_large_size_h"
            | "large_size_w"
            | "large_size_h"
            | "mailserver_port"
            | "comment_max_links"
            | "page_on_front"
            | "page_for_posts"
            | "rss_excerpt_length"
            | "default_category"
            | "default_email_category"
            | "default_link_category"
            | "close_comments_days_old"
            | "comments_per_page"
            | "thread_comments_depth"
            | "users_can_register"
            | "start_of_week"
            | "site_icon"
            | "fileupload_maxk" => abs_int(to_int(&value)),

            "posts_per_page" | "posts_per_rss" => match to_int(&value) {
                0 => Value::Int(1),
                n if n < -1 => abs_int(n),
                n => Value::Int(n),
            },

            "default_ping_status" | "default_comment_status" => {
                let empty = Value::Str(Vec::new());
                let close = if at_least(ver, (6, 4)) {
                    // '0' === (string) $value || '' === $value
                    to_string(&value)? == b"0" || value == empty
                } else if at_least(ver, (5, 5)) {
                    // '0' == $value || '' === $value
                    loose_eq_str(b"0", &value) || value == empty
                } else {
                    // '0' == $value || '' == $value
                    loose_eq_str(b"0", &value) || loose_eq_str(b"", &value)
                };
                if close {
                    Value::Str(b"closed".to_vec())
                } else {
                    value
                }
            }

            "blogdescription" | "blogname" => {
                let original = value.clone();
                let mut stripped = self.strip_invalid_text(value)?;
                let changed = match &stripped {
                    Ok(v) => !crate::options::identical(v, &original),
                    Err(_) => true,
                };
                if changed {
                    // 列に入らない文字があったら、絵文字を文字参照にしてからもう一度
                    let encoded = match &original {
                        Value::Str(s) => match html::encode_emoji(s, &|p| self.has_emoji(p)) {
                            Some(e) => Value::Str(e),
                            None => Value::Null,
                        },
                        other => other.clone(),
                    };
                    stripped = self.strip_invalid_text(encoded)?;
                }
                match stripped {
                    Err(e) => {
                        error = Some(e.message.clone());
                        wp_error = Some(e);
                        Value::Null
                    }
                    Ok(v) => {
                        let (charset, is_utf8) = self.esc_html_charset()?;
                        // 6.2〜6.8 の wp_check_invalid_utf8 は (string) にせず strlen に渡す
                        let text = if at_least(ver, (6, 2)) && !at_least(ver, (6, 9)) {
                            string_arg("strlen", "Argument #1 ($string)", &v)?
                        } else {
                            to_string(&v)?
                        };
                        let flavor = html::NormFlavor {
                            numeric_first: at_least(ver, (6, 9)),
                            nonzero_digit: at_least(ver, (7, 0)),
                        };
                        Value::Str(html::esc_html(&text, &charset, is_utf8, flavor))
                    }
                }
            }

            "date_format" | "time_format" | "mailserver_url" | "mailserver_login"
            | "mailserver_pass" | "upload_path" => match self.strip_invalid_text(value)? {
                Err(e) => {
                    error = Some(e.message.clone());
                    wp_error = Some(e);
                    Value::Null
                }
                Ok(v) => {
                    let text =
                        html::strip_tags(&string_arg("strip_tags", "Argument #1 ($string)", &v)?);
                    if !at_least(ver, (7, 2)) {
                        // 7.2 より前は正規表現で読む古い wp_kses
                        let (charset, is_utf8) = self.esc_html_charset()?;
                        let norm = html::NormFlavor {
                            numeric_first: at_least(ver, (6, 9)),
                            nonzero_digit: at_least(ver, (7, 0)),
                        };
                        let esc = |t: &[u8]| html::esc_html(t, &charset, is_utf8, norm);
                        let legacy = crate::kses_legacy::Legacy {
                            url: self.url_flavor(),
                            norm,
                            attr_name_55: at_least(ver, (5, 5)),
                            split_66: at_least(ver, (6, 6)),
                            hair_html_api: at_least(ver, (7, 0)),
                            hair_newlines_71: at_least(ver, (7, 1)),
                            esc_html: &esc,
                        };
                        Value::Str(legacy.kses(&text)?)
                    } else {
                        match crate::kses_html_api::kses_data(&text, self.url_flavor()) {
                            Some(t) => Value::Str(t),
                            None => bail!(
                                "wpr はまだこの値を WordPress と同じに整えられません（ブロックの区切りに見えるコメントがあります）"
                            ),
                        }
                    }
                }
            },

            "admin_email" | "new_admin_email" => match self.strip_invalid_text(value)? {
                Err(e) => {
                    error = Some(e.message.clone());
                    wp_error = Some(e);
                    Value::Null
                }
                Ok(v) => {
                    let email = sanitize_email(&string_arg("strlen", "Argument #1 ($string)", &v)?);
                    if !is_email(&email) {
                        error = Some("The email address entered did not appear to be a valid email address. Please enter a valid email address.".into());
                    }
                    Value::Str(email)
                }
            },

            "ping_sites" => {
                let mut sites = Vec::new();
                for site in trim_filter(&explode(b'\n', &value)?)? {
                    let url = url::sanitize_url(&site, self.url_flavor());
                    if !(url.is_empty() || url == b"0") {
                        sites.push(url);
                    }
                }
                Value::Str(join(&sites, b'\n'))
            }

            "siteurl" | "home" => match self.strip_invalid_text(value)? {
                Err(e) => {
                    error = Some(e.message.clone());
                    wp_error = Some(e);
                    Value::Null
                }
                Ok(v) => {
                    let s = string_arg("preg_match", "Argument #2 ($subject)", &v)?;
                    if has_http_url(&s) {
                        Value::Str(url::sanitize_url(
                            &string_arg("ltrim", "Argument #1 ($string)", &v)?,
                            self.url_flavor(),
                        ))
                    } else {
                        error = Some(if option == "siteurl" {
                            "The WordPress address you entered did not appear to be a valid URL. Please enter a valid URL."
                        } else {
                            "The Site address you entered did not appear to be a valid URL. Please enter a valid URL."
                        }.into());
                        Value::Null
                    }
                }
            },

            "permalink_structure" | "category_base" | "tag_base" | "wp_random_base" => {
                let v = match self.strip_invalid_text(value)? {
                    Err(e) => {
                        error = Some(e.message.clone());
                        wp_error = Some(e);
                        Value::Null
                    }
                    Ok(v) => {
                        let u = url::sanitize_url(
                            &string_arg("ltrim", "Argument #1 ($string)", &v)?,
                            self.url_flavor(),
                        );
                        Value::Str(replace_all(&u, b"http://", b""))
                    }
                };
                if option == "permalink_structure" && error.is_some() && !at_least(ver, (5, 9)) {
                    // WordPress 5.9 より前は、WP_Error のまま preg_match に渡してしまう
                    bail!(
                        "Uncaught TypeError: preg_match(): Argument #2 ($subject) must be of type string, WP_Error given"
                    );
                }
                if option == "permalink_structure"
                    && error.is_none()
                    && let Value::Str(s) = &v
                    && !s.is_empty()
                    && !has_structure_tag(s)
                {
                    error =
                        Some("A structure tag is required when using custom permalinks.".into());
                }
                v
            }

            "WPLANG" => {
                let allowed = self.allowed_languages()?;
                let ok = if at_least(ver, (5, 5)) {
                    matches!(&value, Value::Str(s) if allowed.iter().any(|a| a == s))
                } else {
                    // in_array の緩い比較（true はどの言語とも等しくなる）
                    allowed.iter().any(|a| loose_eq_str(a, &value))
                };
                if !ok && !php_empty_value(&value) {
                    // 入っていない言語なら、いまの値のまま
                    self.get_option(option)?
                } else {
                    value
                }
            }

            "timezone_string" => {
                // WordPress 6.1 から、古い名前（後方互換のリンク）も認める
                let zones = if at_least(ver, (6, 1)) {
                    TIMEZONES
                } else {
                    TIMEZONES_ALL
                };
                let ok = if at_least(ver, (5, 5)) {
                    matches!(&value, Value::Str(s) if zones.iter().any(|t| t.as_bytes() == s))
                } else {
                    zones.iter().any(|t| loose_eq_str(t.as_bytes(), &value))
                };
                if !ok && !php_empty_value(&value) {
                    error = Some("The timezone you have entered is not valid. Please select a valid timezone.".into());
                }
                value
            }

            "default_role" => {
                let roles_key = format!("{}user_roles", self.prefix);
                let roles = self.get_option(&roles_key)?;
                // 7.0 から get_role は ?? で引くので、TypeError の文言が変わる
                let on_array = at_least(ver, (7, 0));
                if !has_role(&roles, &value, on_array)?
                    && has_role(&roles, &Value::Str(b"subscriber".to_vec()), on_array)?
                {
                    Value::Str(b"subscriber".to_vec())
                } else {
                    value
                }
            }

            // WordPress 6.3 より前は型を確かめずに preg_replace に渡す
            "blog_charset" if !at_least(ver, (6, 3)) => preg_keep(value, |c| {
                c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
            })?,
            "gmt_offset" if !at_least(ver, (6, 3)) => preg_keep(value, |c| {
                c.is_ascii_digit() || matches!(c, b':' | b'.' | b'-')
            })?,

            "blog_charset" => match value {
                Value::Str(s) => Value::Str(
                    s.into_iter()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
                        .collect(),
                ),
                _ => Value::Str(Vec::new()),
            },

            "blog_public" => match value {
                Value::Null => Value::Int(1),
                v => Value::Int(to_int(&v)),
            },

            "gmt_offset" => {
                if is_numeric(&value) {
                    Value::Str(
                        to_string(&value)?
                            .into_iter()
                            .filter(|c| c.is_ascii_digit() || matches!(c, b':' | b'.' | b'-'))
                            .collect(),
                    )
                } else {
                    Value::Str(Vec::new())
                }
            }

            "illegal_names" => match self.strip_invalid_text(value)? {
                Err(e) => {
                    error = Some(e.message.clone());
                    wp_error = Some(e);
                    Value::Null
                }
                Ok(v) => {
                    let items = match v {
                        Value::Array(items) => items,
                        other => explode(b' ', &other)?,
                    };
                    let names = trim_filter(&items)?;
                    if names.is_empty() {
                        Value::Str(Vec::new())
                    } else {
                        list(names)
                    }
                }
            },

            "limited_email_domains" | "banned_email_domains" => {
                match self.strip_invalid_text(value)? {
                    Err(e) => {
                        error = Some(e.message.clone());
                        wp_error = Some(e);
                        Value::Null
                    }
                    Ok(v) => {
                        let items = match v {
                            Value::Array(items) => items,
                            other => explode(b'\n', &other)?,
                        };
                        let domains: Vec<Vec<u8>> = trim_filter(&items)?
                            .into_iter()
                            .filter(|d| valid_domain(d))
                            .collect();
                        if domains.is_empty() {
                            Value::Str(Vec::new())
                        } else {
                            list(domains)
                        }
                    }
                }
            }

            "show_on_front" => {
                if value == Value::Str(b"page".to_vec()) {
                    value
                } else {
                    Value::Str(b"posts".to_vec())
                }
            }

            o if o == "moderation_keys" || o == keys_option => {
                match self.strip_invalid_text(value)? {
                    Err(e) => {
                        error = Some(e.message.clone());
                        wp_error = Some(e);
                        Value::Null
                    }
                    Ok(v) => {
                        let mut keys: Vec<Vec<u8>> = Vec::new();
                        for k in trim_filter(&explode(b'\n', &v)?)? {
                            // array_unique（最初に出たものを残す）
                            if !keys.contains(&k) {
                                keys.push(k);
                            }
                        }
                        Value::Str(join(&keys, b'\n'))
                    }
                }
            }

            _ => value,
        };

        if let Some(message) = error {
            // WordPress 5.9 より前は strip_invalid_text の WP_Error に文言がなく、
            // ! empty( $error ) が偽になるので、WP_Error のオブジェクトがそのまま値になる
            if message.is_empty()
                && let Some(e) = &wp_error
            {
                return Ok(wp_error_object(e, at_least(ver, (5, 6))));
            }
            // うまくいかなければ、いま入っている値に戻す
            return self.get_option(option);
        }
        Ok(value)
    }
}

/// get_available_languages( $dir )：*.mo と *.l10n.php の名前から、continents-cities、ms-、admin- で
/// 始まるものを除く。glob の "*" は "." で始まる名前に合わない。
/// `l10n_php` が偽（6.5 より前）なら *.mo だけを見る。
fn available_languages(dir: &str, l10n_php: bool) -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let dir = format!("{}/", dir.trim_end_matches('/'));
    let mut names: Vec<Vec<u8>> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().as_bytes().to_vec())
            .filter(|n| !n.starts_with(b"."))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    let mut files: Vec<Vec<u8>> = names
        .iter()
        .filter(|n| n.ends_with(b".mo"))
        .cloned()
        .collect();
    if l10n_php {
        files.extend(names.iter().filter(|n| n.ends_with(b".l10n.php")).cloned());
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    for f in files {
        // basename( $f, '.mo' ) のあと basename( $f, '.l10n.php' )。名前全体が接尾辞なら削らない
        let strip = |s: Vec<u8>, suffix: &[u8]| -> Vec<u8> {
            if s.len() > suffix.len() && s.ends_with(suffix) {
                s[..s.len() - suffix.len()].to_vec()
            } else {
                s
            }
        };
        let name = strip(f, b".mo");
        let name = if l10n_php {
            strip(name, b".l10n.php")
        } else {
            name
        };
        if name.starts_with(b"continents-cities")
            || name.starts_with(b"ms-")
            || name.starts_with(b"admin-")
        {
            continue;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// show_on_front の分岐が入ったバージョン（7.1.5 と、古いブランチへのセキュリティリリース）
const SHOW_ON_FRONT_FIXED: &[(u32, u32, u32)] = &[
    (4, 7, 40),
    (4, 8, 35),
    (4, 9, 36),
    (5, 0, 32),
    (5, 1, 29),
    (5, 2, 31),
    (5, 3, 28),
    (5, 4, 26),
    (5, 5, 25),
    (5, 6, 24),
    (5, 7, 22),
    (5, 8, 20),
    (5, 9, 21),
    (6, 0, 19),
    (6, 1, 17),
    (6, 2, 16),
    (6, 3, 15),
    (6, 4, 15),
    (6, 5, 15),
    (6, 6, 12),
    (6, 7, 12),
    (6, 8, 13),
    (6, 9, 12),
    (7, 0, 9),
    (7, 1, 5),
];

fn num_f64(n: &output::Num) -> f64 {
    match n {
        output::Num::Int(i) => *i as f64,
        output::Num::Float(f) => *f,
    }
}

/// 数どうしの == （どちらも整数なら整数で、そうでなければ小数で比べる）
fn num_eq(a: &output::Num, b: &output::Num) -> bool {
    match (a, b) {
        (output::Num::Int(x), output::Num::Int(y)) => x == y,
        _ => num_f64(a) == num_f64(b),
    }
}

/// PHP 8 の `$lit == $value`（$lit は文字列）。
fn loose_eq_str(lit: &[u8], v: &Value) -> bool {
    let lit_num = output::php_numeric(lit);
    match v {
        Value::Null => lit.is_empty(),
        Value::Bool(b) => !(lit.is_empty() || lit == b"0") == *b,
        Value::Int(i) => match &lit_num {
            Some(n) => num_eq(n, &output::Num::Int(*i)),
            None => lit == output::plaintext(v).as_slice(),
        },
        Value::Float(f) => match &lit_num {
            Some(n) => num_f64(n) == *f,
            None => lit == output::plaintext(v).as_slice(),
        },
        Value::Str(s) => match (&lit_num, output::php_numeric(s)) {
            (Some(a), Some(b)) => num_eq(a, &b),
            _ => lit == s.as_slice(),
        },
        _ => false,
    }
}

/// preg_replace( '/[^...]/', '', $value ) で、`keep` に合う文字だけを残す。
/// 配列なら要素ごとに（キーはそのまま）、要素の配列は "Array" になる。
fn preg_keep(value: Value, keep: fn(u8) -> bool) -> Result<Value> {
    let filter = |v: &Value| -> Result<Value> {
        let s = match v {
            Value::Array(_) => b"Array".to_vec(),
            other => to_string(other)?,
        };
        Ok(Value::Str(s.into_iter().filter(|&c| keep(c)).collect()))
    };
    match value {
        Value::Array(items) => Ok(Value::Array(
            items
                .into_iter()
                .map(|(k, v)| Ok((k, filter(&v)?)))
                .collect::<Result<_>>()?,
        )),
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => {
            filter(&value)
        }
        other => bail!(
            "Uncaught TypeError: preg_replace(): Argument #3 ($subject) must be of type array|string, {} given",
            type_name(&other)
        ),
    }
}

/// PHP の empty()
fn php_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Int(i) => *i == 0,
        Value::Float(f) => *f == 0.0,
        Value::Str(s) => s.is_empty() || s == b"0",
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// get_role( $role ) があるか。$wp_roles->role_objects[ $role ] と同じくキーの型をそろえて探す。
/// `on_array` が真（7.0 から）なら、使えないキーの TypeError は "... on array"、偽なら "... in isset or empty"。
fn has_role(roles: &Value, role: &Value, on_array: bool) -> Result<bool> {
    let key = match role {
        Value::Str(s) => match crate::serialized::numeric_key(s) {
            Some(i) => Key::Int(i),
            None => Key::Str(s.clone()),
        },
        Value::Int(i) => Key::Int(*i),
        Value::Bool(b) => Key::Int(*b as i64),
        Value::Float(f) => Key::Int(float_to_int(*f)),
        Value::Null => Key::Str(Vec::new()),
        other => bail!(
            "Uncaught TypeError: Cannot access offset of type {} {}",
            type_name(other),
            if on_array {
                "on array"
            } else {
                "in isset or empty"
            }
        ),
    };
    // ロールがない（role_objects が空の配列）ときも、キーの型は先に確かめられる
    let Value::Array(items) = roles else {
        return Ok(false);
    };
    Ok(items.iter().any(|(k, _)| *k == key))
}

/// str_replace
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

/// preg_match( '#http(s?)://(.+)#i', $value )
fn has_http_url(s: &[u8]) -> bool {
    (0..s.len()).any(|i| {
        let rest = &s[i..];
        if rest.len() < 4 || !rest[..4].eq_ignore_ascii_case(b"http") {
            return false;
        }
        let try_from =
            |j: usize| rest.len() > j + 3 && &rest[j..j + 3] == b"://" && rest[j + 3] != b'\n';
        // (s?) は付くほうから試し、だめなら付かないほうも試す
        (rest.get(4).is_some_and(|c| c.eq_ignore_ascii_case(&b's')) && try_from(5)) || try_from(4)
    })
}

/// preg_match( '/%[^\/%]+%/', $value )
fn has_structure_tag(s: &[u8]) -> bool {
    (0..s.len()).any(|i| {
        s[i] == b'%' && {
            let n = s[i + 1..]
                .iter()
                .take_while(|&&c| c != b'/' && c != b'%')
                .count();
            n > 0 && s.get(i + 1 + n) == Some(&b'%')
        }
    })
}

/// 正規表現の /^[...]+$/（$ は末尾の改行 1 つの前でも合う）
fn all_match_dollar(s: &[u8], ok: impl Fn(u8) -> bool) -> bool {
    let body = s
        .strip_suffix(b"\n")
        .filter(|b| !b.is_empty() && b.iter().all(|&c| ok(c)));
    (!s.is_empty() && s.iter().all(|&c| ok(c))) || body.is_some()
}

fn email_local_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~.-".contains(&c)
}

fn trim_chars<'a>(s: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let start = s.iter().position(|c| !chars.contains(c)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|c| !chars.contains(c))
        .map_or(start, |e| e + 1);
    &s[start..end]
}

/// sanitize_email
fn sanitize_email(email: &[u8]) -> Vec<u8> {
    if email.len() < 6 || !email[1..].contains(&b'@') {
        return Vec::new();
    }
    let at = 1 + email[1..].iter().position(|&c| c == b'@').unwrap_or(0);
    let (local, domain) = (&email[..at], &email[at + 1..]);
    let local: Vec<u8> = local
        .iter()
        .copied()
        .filter(|&c| email_local_char(c))
        .collect();
    if local.is_empty() {
        return Vec::new();
    }
    // /\.{2,}/ を消す
    let mut d = Vec::with_capacity(domain.len());
    let mut i = 0;
    while i < domain.len() {
        if domain[i] == b'.' {
            let n = domain[i..].iter().take_while(|&&c| c == b'.').count();
            if n == 1 {
                d.push(b'.');
            }
            i += n;
        } else {
            d.push(domain[i]);
            i += 1;
        }
    }
    let domain = trim_chars(&d, b" \t\n\r\0\x0b.");
    if domain.is_empty() {
        return Vec::new();
    }
    let subs: Vec<&[u8]> = domain.split(|&c| c == b'.').collect();
    if subs.len() < 2 {
        return Vec::new();
    }
    let new_subs: Vec<Vec<u8>> = subs
        .iter()
        .map(|sub| {
            trim_chars(sub, b" \t\n\r\0\x0b-")
                .iter()
                .copied()
                .filter(|c| c.is_ascii_alphanumeric() || *c == b'-')
                .collect::<Vec<u8>>()
        })
        .filter(|sub| !sub.is_empty())
        .collect();
    if new_subs.len() < 2 {
        return Vec::new();
    }
    [local, b"@".to_vec(), join(&new_subs, b'.')].concat()
}

/// is_email
fn is_email(email: &[u8]) -> bool {
    if email.len() < 6 || !email[1..].contains(&b'@') {
        return false;
    }
    let at = 1 + email[1..].iter().position(|&c| c == b'@').unwrap_or(0);
    let (local, domain) = (&email[..at], &email[at + 1..]);
    if !all_match_dollar(local, email_local_char) {
        return false;
    }
    if domain.windows(2).any(|w| w == b"..") {
        return false;
    }
    if trim_chars(domain, b" \t\n\r\0\x0b.") != domain {
        return false;
    }
    let subs: Vec<&[u8]> = domain.split(|&c| c == b'.').collect();
    if subs.len() < 2 {
        return false;
    }
    subs.iter().all(|sub| {
        trim_chars(sub, b" \t\n\r\0\x0b-") == *sub
            && all_match_dollar(sub, |c| c.is_ascii_alphanumeric() || c == b'-')
    })
}

/// limited_email_domains / banned_email_domains に残すドメイン
fn valid_domain(d: &[u8]) -> bool {
    let has = |pat: &[u8]| d.windows(2).any(|w| w == pat);
    !has(b"--")
        && !has(b"..")
        && !d.is_empty()
        && d.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'.')
}

/// get_table_charset の、列の文字コードをまとめるところ
fn table_charset(mut charsets: Vec<String>) -> Option<String> {
    // utf8mb3 は utf8 の別名
    if let Some(i) = charsets.iter().position(|c| c == "utf8mb3") {
        charsets.remove(i);
        if !charsets.iter().any(|c| c == "utf8") {
            charsets.push("utf8".into());
        }
    }
    match charsets.len() {
        0 => None,
        1 => charsets.pop(),
        _ => {
            charsets.retain(|c| c != "latin1");
            if charsets.len() == 1 {
                charsets.pop()
            } else if charsets.len() == 2
                && charsets.iter().any(|c| c == "utf8")
                && charsets.iter().any(|c| c == "utf8mb4")
            {
                Some("utf8".into())
            } else {
                Some("ascii".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_languages_by_version() {
        let dir = std::env::temp_dir().join(format!("wpr-langs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "ja.mo",
            "de_DE.l10n.php",
            "admin-ja.mo",
            "ms-ja.mo",
            "ja.l10n.php",
        ] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let d = dir.to_str().unwrap();
        // 6.5 から *.l10n.php も見る（同じ名前は 1 つにまとめる）
        assert_eq!(
            available_languages(d, true),
            vec![b"ja".to_vec(), b"de_DE".to_vec()]
        );
        assert_eq!(available_languages(d, false), vec![b"ja".to_vec()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wp_error_serializes_like_php() {
        // php -r の serialize( $e ) と同じ
        let e = WpError {
            code: "wpdb_strip_invalid_text_failure",
            message: String::new(),
        };
        assert_eq!(
            crate::serialized::serialize(&wp_error_object(&e, true)),
            b"O:8:\"WP_Error\":3:{s:6:\"errors\";a:1:{s:31:\"wpdb_strip_invalid_text_failure\";a:1:{i:0;s:0:\"\";}}s:10:\"error_data\";a:0:{}s:18:\"\0*\0additional_data\";a:0:{}}"
        );
        let e = WpError {
            code: "wpdb_get_table_charset_failure",
            message: String::new(),
        };
        assert_eq!(
            crate::serialized::serialize(&wp_error_object(&e, false)),
            b"O:8:\"WP_Error\":2:{s:6:\"errors\";a:1:{s:30:\"wpdb_get_table_charset_failure\";a:1:{i:0;s:0:\"\";}}s:10:\"error_data\";a:0:{}}"
        );
    }

    #[test]
    fn loose_eq_str_like_php8() {
        // php -r の結果（$lit == $v）
        let st = |x: &str| Value::Str(x.as_bytes().to_vec());
        let vals = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(0),
            Value::Int(1),
            Value::Float(0.0),
            Value::Float(-0.0),
            st("0"),
            st(""),
            st("0.0"),
            st(" 0"),
            st("0 "),
            st("00"),
            st("0e5"),
            st("a"),
            Value::Array(vec![]),
            st("Array"),
            st("1e0"),
            st("1"),
            Value::Float(1.0),
            st("+0"),
        ];
        for (lit, want) in [
            ("0", "FFTTFTTTFTTTTTFFFFFFT"),
            ("", "TFTFFFFFTFFFFFFFFFFFF"),
            ("1", "FTFFTFFFFFFFFFFFFTTTF"),
            ("en_US", "FTFFFFFFFFFFFFFFFFFFF"),
        ] {
            let got: String = vals
                .iter()
                .map(|v| {
                    if loose_eq_str(lit.as_bytes(), v) {
                        'T'
                    } else {
                        'F'
                    }
                })
                .collect();
            assert_eq!(got, want, "{lit:?}");
        }
    }

    // 期待値は PHP 8.3 で出した結果
    #[test]
    fn int_cast_like_php() {
        let cases: &[(&str, i64)] = &[
            ("1e3", 1000),
            (" 12abc", 12),
            ("9999999999999999999", i64::MAX),
            ("1e100", i64::MAX),
            ("-1e100", i64::MIN),
            ("1e1000", 0),
            ("0x1A", 0),
            ("12 ", 12),
            ("\n12", 12),
            ("abc", 0),
            (".5", 0),
            ("-0", 0),
        ];
        for (s, want) in cases {
            assert_eq!(str_to_int(s.as_bytes()), *want, "{s:?}");
        }
        assert_eq!(float_to_int(1e19), -8446744073709551616);
        assert_eq!(float_to_int(-1e19), 8446744073709551616);
        assert_eq!(float_to_int(1.8e19), -446744073709551616);
        assert_eq!(float_to_int(-9.3e18), 9146744073709551616);
        assert_eq!(float_to_int(f64::NAN), 0);
    }

    #[test]
    fn strips_invalid_utf8() {
        assert_eq!(
            strip_invalid_utf8(b"a\xc3b\xe3\x81\x82", true),
            b"ab\xe3\x81\x82"
        );
        assert_eq!(strip_invalid_utf8("x😀y".as_bytes(), false), b"xy");
        assert_eq!(
            strip_invalid_utf8("x😀y".as_bytes(), true),
            "x😀y".as_bytes()
        );
        assert_eq!(strip_invalid_utf8(b"\xed\xa0\x80z", true), b"z");
    }
}
