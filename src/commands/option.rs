//! wpr option ...

use crate::formatter::{self, Formatter, Item};
use crate::serialized::Value;
use crate::{config::WpConfig, db, options, output, serialized};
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
    /// オプションの値を更新する（なければ追加する）
    // WP-CLI と同じく "-5" のような負の数は値として受け取る
    #[command(allow_negative_numbers = true)]
    Update {
        /// オプション名
        key: String,
        /// 新しい値（省略すると標準入力から読む）
        value: Option<String>,
        /// on / yes なら自動読み込みにし、off / no ならしない
        #[arg(long, value_name = "AUTOLOAD")]
        autoload: Option<String>,
        /// 値の形式（json なら配列なども渡せる）
        #[arg(long, value_enum, default_value_t = Format::Plaintext)]
        format: Format,
    },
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
    /// 出力形式（total_bytes は当てはまるオプションの合計バイト数）
    #[arg(long, value_enum, default_value_t = ListFormat::Table)]
    format: ListFormat,
    /// シリアライズされた値をほどいて出す
    #[arg(long)]
    unserialize: bool,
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
enum ListFormat {
    Table,
    Json,
    Csv,
    Count,
    Yaml,
    #[value(name = "total_bytes")]
    TotalBytes,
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
        OptionCmd::Update {
            key,
            value,
            autoload,
            format,
        } => update(
            cfg,
            key,
            value.as_deref(),
            autoload.as_deref(),
            *format,
            config_path,
        ),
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
pub fn wp_version(config_path: &Path) -> options::WpVersion {
    let dir = config_path.parent()?;
    let src = std::fs::read_to_string(dir.join("wp-includes/version.php")).ok()?;
    parse_wp_version(&src)
}

fn parse_wp_version(src: &str) -> options::WpVersion {
    let re = regex::Regex::new(
        r#"\$wp_version\s*=\s*['"]([0-9]+)\.([0-9]+)(?:\.([0-9]+))?([^'"]*)['"]"#,
    )
    .ok()?;
    let cap = re.captures(src)?;
    let rest = &cap[4];
    Some(options::WpRelease {
        major: cap[1].parse().ok()?,
        minor: cap[2].parse().ok()?,
        patch: cap.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?,
        // "-src" は開発用のチェックアウトの印で、開発版ではない（WP-CLI も外して比べる）
        pre: !rest.is_empty() && rest != "-src",
    })
}

/// 自動読み込みを表す autoload の値。WordPress 6.6 から auto と auto-on が増えた。
/// バージョンがわからないときは新しいほうに合わせる。
fn autoload_values(config_path: &Path) -> &'static [&'static str] {
    match wp_version(config_path) {
        v if options::wp_cli_before(v, (6, 6)) => &["on", "yes"],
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
    let table = db::table(cfg, "options")?;
    if args.format == ListFormat::TotalBytes {
        // 当てはまる行がなければ NULL になり、WP-CLI と同じく空行を出す
        let sql = format!("SELECT SUM(LENGTH(option_value)) FROM {table} {where_sql}");
        let total: Option<Option<u64>> = conn.exec_first(sql, params)?;
        println!(
            "{}",
            total.flatten().map(|n| n.to_string()).unwrap_or_default()
        );
        return Ok(());
    }
    let sql = format!(
        "SELECT `option_name`,`option_value`,`autoload`,LENGTH(option_value) AS `size_bytes` FROM {table} {where_sql}"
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
            let ord = output::php_compare(&key(a), &key(b));
            if args.order == Order::Asc {
                ord
            } else {
                ord.reverse()
            }
        });
    }

    if args.unserialize {
        for item in &mut items {
            let v = &mut item[1].1;
            // PHP の empty() と同じく、空文字列と "0" はそのまま
            if let Value::Str(s) = v
                && !s.is_empty()
                && s.as_slice() != b"0"
            {
                *v = serialized::resolve_refs(&serialized::maybe_unserialize(s)).0;
            }
        }
    }

    let format = match args.format {
        ListFormat::Table => formatter::Format::Table,
        ListFormat::Json => formatter::Format::Json,
        ListFormat::Csv => formatter::Format::Csv,
        ListFormat::Count => formatter::Format::Count,
        ListFormat::Yaml => formatter::Format::Yaml,
        ListFormat::TotalBytes => unreachable!("上で処理済み"),
    };
    let f = Formatter::new(
        format,
        args.fields.as_deref(),
        &["option_name", "option_value"],
        args.field.clone(),
    );
    let mut out = std::io::stdout().lock();
    f.display_items(&items, &mut out)?;
    Ok(())
}

/// WP-CLI の option update（entity-command v3.0.6）と同じ流れ。
fn update(
    cfg: &WpConfig,
    key: &str,
    value: Option<&str>,
    autoload: Option<&str>,
    format: Format,
    config_path: &Path,
) -> Result<()> {
    use crate::options::{self, Options};
    use std::io::Read;

    let raw: Vec<u8> = match value {
        Some(v) => v.as_bytes().to_vec(),
        None => {
            let mut buf = Vec::new();
            std::io::stdin().read_to_end(&mut buf)?;
            buf
        }
    };
    let mut value = match format {
        Format::Json => match options::json_decode(&raw) {
            Some(v) if v != Value::Null => v,
            _ => bail!("Invalid JSON: {}", String::from_utf8_lossy(&raw)),
        },
        Format::Plaintext => Value::Str(raw),
    };
    // on / off / yes / no 以外は指定なしと同じ
    let autoload = autoload.filter(|a| ["on", "off", "yes", "no"].contains(a));

    let version = wp_version(config_path);
    let mut conn = db::connect(cfg)?;
    let mut opts = Options::new(&mut conn, cfg, version)?;
    opts.config_path = Some(config_path.to_path_buf());

    value = opts.sanitize_option(key, value)?;
    if ["siteurl", "home", "category_base", "tag_base"].contains(&key) {
        value = options::untrailingslashit(value)?;
    }
    let old_value = opts.get_option(key)?;
    let old_value = opts.sanitize_option(key, old_value)?;

    if options::identical(&value, &old_value) {
        match autoload {
            None => output::success(&format!("Value passed for '{key}' option is unchanged.")),
            Some(a) => {
                let on = a == "on" || a == "yes";
                let a = match (options::wp_cli_before(version, (6, 6)), on) {
                    (true, true) => "yes",
                    (true, false) => "no",
                    (false, true) => "on",
                    (false, false) => "off",
                };
                set_autoload(&mut opts, key, a)?;
            }
        }
        return Ok(());
    }
    if opts.update_option(key, value, autoload)? {
        output::success(&format!("Updated '{key}' option."));
        Ok(())
    } else {
        bail!("Could not update option '{key}'.")
    }
}

/// WP-CLI の Option_Command::set_autoload と同じ。
fn set_autoload(opts: &mut crate::options::Options, key: &str, autoload: &str) -> Result<()> {
    let sql = format!("SELECT autoload FROM {} WHERE option_name = ?", opts.table);
    let previous: Option<String> = opts.conn.exec_first(sql, (key,))?;
    let Some(previous) = previous else {
        bail!("Could not get '{key}' option. Does it exist?");
    };
    if previous == autoload {
        output::success(&format!(
            "Autoload value passed for '{key}' option is unchanged."
        ));
        return Ok(());
    }
    let sql = format!(
        "UPDATE {} SET `autoload` = ? WHERE `option_name` = ?",
        opts.table
    );
    if opts.conn.exec_drop(sql, (autoload, key)).is_err() {
        bail!("Could not update autoload value for '{key}' option.");
    }
    output::success(&format!("Updated autoload value for '{key}' option."));
    Ok(())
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
        assert_eq!(output::php_compare(b"10", b"9"), Greater);
        assert_eq!(output::php_compare(b"1e3", b"999"), Greater);
        assert_eq!(output::php_compare(b" 5", b"5"), Equal);
        assert_eq!(output::php_compare(b"abc", b"abd"), Less);
        assert_eq!(output::php_compare(b"10", b"9a"), Less);
    }
}
