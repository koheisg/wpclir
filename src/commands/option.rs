//! wpr option ...

use crate::formatter::{self, Formatter, Item};
use crate::serialized::Value;
use crate::{config::WpConfig, db, output, serialized};
use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use mysql::prelude::Queryable;
use std::io::Write;
use std::path::Path;

#[derive(Subcommand, Debug)]
pub enum OptionCmd {
    /// オプションの値を取得する
    Get {
        /// オプション名
        key: String,
        /// 出力形式
        #[arg(long, value_enum, default_value_t = Format::Plaintext)]
        format: Format,
    },
    /// オプションを一覧する（既定では transient を除く）
    List(ListArgs),
}

#[derive(clap::Args, Debug)]
pub struct ListArgs {
    /// オプション名で絞り込む（* と ? が使える）
    #[arg(long, value_name = "PATTERN")]
    search: Option<String>,
    /// 除くオプション名（* と ? が使える）
    #[arg(long, value_name = "PATTERN")]
    exclude: Option<String>,
    /// on（yes）なら自動読み込みのものだけ、off（no）ならそれ以外だけ
    #[arg(long, value_name = "VALUE")]
    autoload: Option<String>,
    /// transient だけを一覧する
    #[arg(long, overrides_with = "no_transients")]
    transients: bool,
    /// transient を除く（既定）
    #[arg(long)]
    no_transients: bool,
    /// 1 つのフィールドの値だけを出す
    #[arg(long, value_name = "FIELD")]
    field: Option<String>,
    /// 出すフィールド（カンマ区切り。option_name, option_value, autoload, size_bytes）
    #[arg(long, value_name = "FIELDS")]
    fields: Option<String>,
    /// 出力形式
    #[arg(long, value_enum, default_value_t = formatter::Format::Table)]
    format: formatter::Format,
    /// 並べ替えるフィールド
    #[arg(long, value_enum, default_value_t = OrderBy::OptionId)]
    orderby: OrderBy,
    /// 昇順か降順か
    #[arg(long, value_enum, default_value_t = Order::Asc)]
    order: Order,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // WP-CLI の値（option_id など）に合わせる
enum OrderBy {
    #[value(name = "option_id")]
    OptionId,
    #[value(name = "option_name")]
    OptionName,
    #[value(name = "option_value")]
    OptionValue,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    Asc,
    Desc,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Format {
    Plaintext,
    Json,
}

/// `config_path` は WordPress のバージョン（wp-includes/version.php）を調べるのに使う。
pub fn run(cmd: &OptionCmd, cfg: &WpConfig, config_path: &Path) -> Result<()> {
    match cmd {
        OptionCmd::Get { key, format } => get(cfg, key, *format),
        OptionCmd::List(args) => list(cfg, args, config_path),
    }
}

fn get(cfg: &WpConfig, key: &str, format: Format) -> Result<()> {
    let mut conn = db::connect(cfg)?;
    let sql = format!(
        "SELECT option_value FROM {} WHERE option_name = ? LIMIT 1",
        db::table(cfg, "options")?
    );
    let value: Option<Vec<u8>> = conn.exec_first(sql, (key,))?;
    let Some(bytes) = value else {
        // WP-CLI と同じ文言
        bail!("Could not get '{key}' option. Does it exist?");
    };
    // WordPress の get_option() と同じく、シリアライズされた値は配列などに戻す
    let (value, cyclic) = serialized::resolve_refs(&serialized::maybe_unserialize(&bytes));
    let mut line = match format {
        Format::Plaintext => output::plaintext(&value),
        // PHP の json_encode が失敗する値（循環参照、UTF-8 でない文字列など）は、WP-CLI と同じく空行になる
        Format::Json if cyclic => Vec::new(),
        Format::Json => output::json_encode(&value).unwrap_or_default().into_bytes(),
    };
    line.push(b'\n');
    std::io::stdout().lock().write_all(&line)?;
    Ok(())
}

/// WP-CLI の esc_like のあと、* を %、? を _ にする。
fn like_pattern(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for c in p.chars() {
        match c {
            '\\' | '_' | '%' => {
                out.push('\\');
                out.push(c);
            }
            '*' => out.push('%'),
            '?' => out.push('_'),
            c => out.push(c),
        }
    }
    out
}

/// wp-includes/version.php の $wp_version をテキストとして読む。読めなければ None。
pub fn wp_version(config_path: &Path) -> Option<(u32, u32)> {
    let dir = config_path.parent()?;
    let src = std::fs::read_to_string(dir.join("wp-includes/version.php")).ok()?;
    let re = regex::Regex::new(r#"\$wp_version\s*=\s*['"]([0-9]+)\.([0-9]+)"#).ok()?;
    let cap = re.captures(&src)?;
    Some((cap[1].parse().ok()?, cap[2].parse().ok()?))
}

/// 自動読み込みを表す autoload の値。WordPress 6.6 から auto と auto-on が増えた。
/// バージョンがわからないときは新しいほうに合わせる。
fn autoload_values(config_path: &Path) -> &'static [&'static str] {
    match wp_version(config_path) {
        Some(v) if v < (6, 6) => &["on", "yes"],
        _ => &["yes", "on", "auto-on", "auto"],
    }
}

fn list(cfg: &WpConfig, args: &ListArgs, config_path: &Path) -> Result<()> {
    let mut where_sql = String::from("WHERE `option_name` LIKE ?");
    let mut params: Vec<String> = vec![
        args.search
            .as_deref()
            .map(like_pattern)
            .unwrap_or_else(|| "%".into()),
    ];
    if let Some(ex) = &args.exclude {
        let ex = like_pattern(ex);
        if !ex.is_empty() {
            where_sql.push_str(" AND `option_name` NOT LIKE ?");
            params.push(ex);
        }
    }
    if let Some(a) = &args.autoload {
        let values = autoload_values(config_path);
        let marks = vec!["?"; values.len()].join(", ");
        match a.as_str() {
            "on" | "yes" => where_sql.push_str(&format!(" AND autoload IN ({marks})")),
            "off" | "no" => where_sql.push_str(&format!(" AND autoload NOT IN ({marks})")),
            _ => bail!("Value of '--autoload' should be 'on', 'off', 'yes', or 'no'."),
        }
        params.extend(values.iter().map(|s| s.to_string()));
    }
    if args.transients {
        where_sql.push_str(
            r" AND (option_name LIKE '\_transient\_%' OR option_name LIKE '\_site\_transient\_%')",
        );
    } else {
        where_sql.push_str(
            r" AND (option_name NOT LIKE '\_transient\_%' AND option_name NOT LIKE '\_site\_transient\_%')",
        );
    }

    let mut conn = db::connect(cfg)?;
    let sql = format!(
        "SELECT `option_name`,`option_value`,`autoload`,LENGTH(option_value) AS `size_bytes` FROM {} {where_sql}",
        db::table(cfg, "options")?
    );
    type Row = (Vec<u8>, Vec<u8>, Vec<u8>, Option<u64>);
    let rows: Vec<Row> = conn.exec(sql, params)?;
    let mut items: Vec<Item> = rows
        .into_iter()
        .map(|(name, value, autoload, size)| {
            vec![
                ("option_name".to_string(), Value::Str(name)),
                ("option_value".to_string(), Value::Str(value)),
                ("autoload".to_string(), Value::Str(autoload)),
                (
                    "size_bytes".to_string(),
                    // wpdb はどの値も文字列で返すので、JSON でも "5" のように文字列になる
                    size.map(|n| Value::Str(n.to_string().into_bytes()))
                        .unwrap_or(Value::Null),
                ),
            ]
        })
        .collect();

    if args.orderby == OrderBy::OptionId {
        // 既定は DB が返した順。desc なら逆にする
        if args.order == Order::Desc {
            items.reverse();
        }
    } else {
        let idx = if args.orderby == OrderBy::OptionName {
            0
        } else {
            1
        };
        let key = |it: &Item| match &it[idx].1 {
            Value::Str(s) => s.clone(),
            _ => Vec::new(),
        };
        items.sort_by(|a, b| {
            let ord = php_compare(&key(a), &key(b));
            if args.order == Order::Asc {
                ord
            } else {
                ord.reverse()
            }
        });
    }

    let f = Formatter::new(
        args.format,
        args.fields.as_deref(),
        &["option_name", "option_value"],
        args.field.clone(),
    );
    let mut out = std::io::stdout().lock();
    f.display_items(&items, &mut out)?;
    Ok(())
}

/// PHP 8 の文字列どうしの <=>。どちらも数値として読める文字列なら数値で、それ以外はバイト順で比べる。
fn php_compare(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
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
enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }
}

/// PHP の数値文字列（前後の空白を許す。"1e3" や ".5" も数値）。
fn php_numeric(s: &[u8]) -> Option<Num> {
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
    use std::cmp::Ordering::*;

    #[test]
    fn like_patterns() {
        assert_eq!(like_pattern("i2f_*"), "i2f\\_%");
        assert_eq!(like_pattern("a?c%"), "a_c\\%");
    }

    #[test]
    fn php8_string_compare() {
        assert_eq!(php_compare(b"10", b"9"), Greater);
        assert_eq!(php_compare(b"1e3", b"999"), Greater);
        assert_eq!(php_compare(b" 5", b"5"), Equal);
        assert_eq!(php_compare(b"abc", b"abd"), Less);
        assert_eq!(php_compare(b"10", b"9a"), Less);
    }
}
