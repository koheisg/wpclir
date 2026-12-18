//! wpr search-replace
//!
//! WP-CLI（search-replace-command v3.1.0）と同じ手順で置き換え、同じように数える。
//! - 対象は WordPress 本体のテーブル（接頭辞つき）のうち、DB にあるもの。
//! - text / varchar を含む型のカラムだけを見る。user_pass はいつも除く。
//! - 主キーのないテーブルは「skipped」と出す。
//! - カラムのどこかに `^[aiO]:[1-9]` で始まる値があれば、シリアライズ値として 1 行ずつ
//!   置き換え、変わった行を主キーで 1 行ずつ UPDATE する（Type が PHP）。なければ、
//!   SQL の REPLACE() でまとめて UPDATE する（Type が SQL）。`s:` で始まる値しかないカラムも
//!   SQL 扱いになり長さは数え直されないが、これも WP-CLI に合わせている。
//! - --dry-run では書き込まず、PHP は変わる行、SQL は文字列を含む行を数える。
//! - トリガーで他のカラムが変わることがあるので、書き込んだら残りのカラムの集計をやり直す。

use crate::replace::Replacer;
use crate::{config::WpConfig, db};
use anyhow::{Result, bail};
use clap::Args;
use mysql::prelude::Queryable;
use mysql::{Conn, Row};
use std::io::{IsTerminal, Write};
use std::path::Path;

#[derive(Args, Debug)]
pub struct SearchReplaceArgs {
    /// 探す文字列
    old: String,
    /// 置き換える文字列
    new: String,
    /// 置き換えずに、置き換わる件数だけを数える
    #[arg(long)]
    dry_run: bool,
    /// 対象から外すカラム（カンマ区切り。"column" か "table.column"）
    #[arg(long, value_name = "COLUMNS", default_value = "")]
    skip_columns: String,
    /// 対象から外すテーブル（カンマ区切り。* と ? が使える）
    #[arg(long, value_name = "TABLES", default_value = "")]
    skip_tables: String,
    /// シリアライズされたオブジェクトの中を置き換えない
    #[arg(long)]
    no_recurse_objects: bool,
}

/// WordPress 本体のテーブル（シングルサイト）。WP-CLI の既定の対象と同じ。
const CORE_TABLES: &[&str] = &[
    "users",
    "usermeta",
    "posts",
    "comments",
    "links",
    "options",
    "postmeta",
    "terms",
    "term_taxonomy",
    "term_relationships",
    "termmeta",
    "commentmeta",
];

/// `config_path` は object-cache.php の有無を調べるのに使う。
pub fn run(args: &SearchReplaceArgs, cfg: &WpConfig, config_path: &Path) -> Result<()> {
    if args.old.is_empty() {
        bail!("Please provide the <old> argument.");
    }
    if args.old == args.new {
        eprintln!(
            "Warning: Replacement value '{}' is identical to search value '{}'. Skipping operation.",
            args.old, args.new
        );
        return Ok(());
    }
    let mut skip_columns: Vec<&str> = args.skip_columns.split(',').collect();
    // パスワードのハッシュには決して手を付けない
    skip_columns.push("user_pass");
    let skip_tables: Vec<&str> = args.skip_tables.split(',').collect();

    let mut conn = db::connect(cfg)?;
    let replacer = Replacer::new(
        args.old.as_bytes(),
        args.new.as_bytes(),
        !args.no_recurse_objects,
    );
    let old_json = json_strip_quotes(&args.old);
    let ctx = Ctx {
        old: &args.old,
        new: &args.new,
        old_json: &old_json,
        new_json: &json_strip_quotes(&args.new),
        replacer: &replacer,
        dry_run: args.dry_run,
    };

    let mut report: Vec<[String; 4]> = Vec::new();
    let mut total: u64 = 0;

    for table in core_tables(&mut conn, cfg)? {
        // fnmatch は空のパターンには何も一致しない
        if skip_tables.iter().any(|p| glob_match(p, &table)) {
            continue;
        }
        let (primary_keys, columns) = describe(&mut conn, &table)?;
        if primary_keys.is_empty() {
            report.push([
                table.clone(),
                String::new(),
                "skipped".into(),
                String::new(),
            ]);
            continue;
        }
        let columns: Vec<String> = columns
            .into_iter()
            .filter(|c| {
                let qualified = format!("{table}.{c}");
                !skip_columns.iter().any(|s| *s == c || *s == qualified)
            })
            .collect();

        let mut stats = column_stats(&mut conn, &table, &columns, &args.old, &old_json)?;
        let mut first = 0; // stats[0] が columns の何番目か
        for (i, col) in columns.iter().enumerate() {
            let (matches, serialized) = stats[i - first];
            let (count, kind) = if serialized {
                let count = if matches == 0 {
                    0
                } else {
                    php_handle_col(&mut conn, &table, col, &primary_keys, &ctx)?
                };
                (count, "PHP")
            } else if matches == 0 || args.dry_run {
                // dry-run の件数は、文字列を含む行の数（集計済み）
                (matches, "SQL")
            } else {
                (sql_handle_col(&mut conn, &table, col, &ctx)?, "SQL")
            };
            report.push([table.clone(), col.clone(), count.to_string(), kind.into()]);
            total += count;

            // 書き込んだら、トリガーで変わったかもしれない残りのカラムを数え直す
            if count > 0 && !args.dry_run && i + 1 < columns.len() {
                stats = column_stats(&mut conn, &table, &columns[i + 1..], &args.old, &old_json)?;
                first = i + 1;
            }
        }
    }

    let mut out = std::io::stdout().lock();
    if !report.is_empty() {
        let headers = ["Table", "Column", "Replacements", "Type"].map(String::from);
        if out.is_terminal() {
            write_ascii_table(&mut out, &headers, &report)?;
        } else {
            write_tabular(&mut out, &headers, &report)?;
        }
    }
    let msg = match (args.dry_run, total) {
        (true, 1) => "1 replacement to be made.".to_string(),
        (true, n) => format!("{n} replacements to be made."),
        (false, n) => {
            let mut m = if n == 1 {
                "Made 1 replacement.".to_string()
            } else {
                format!("Made {n} replacements.")
            };
            if n > 0 && uses_object_cache(config_path) {
                m.push_str(
                    " Please remember to flush your persistent object cache with `wp cache flush`.",
                );
            }
            m
        }
    };
    if out.is_terminal() {
        writeln!(out, "\x1b[32;1mSuccess:\x1b[0m {msg}")?;
    } else {
        writeln!(out, "Success: {msg}")?;
    }
    Ok(())
}

/// WordPress 本体のテーブルのうち、DB にあるもの（SHOW TABLES の順）。
fn core_tables(conn: &mut Conn, cfg: &WpConfig) -> Result<Vec<String>> {
    // 接頭辞の検査は db::table に任せる
    let wanted: Vec<String> = CORE_TABLES
        .iter()
        .map(|t| db::table(cfg, t).map(|q| q.trim_matches('`').to_string()))
        .collect::<Result<_>>()?;
    let all: Vec<String> = conn.query("SHOW TABLES")?;
    Ok(all.into_iter().filter(|t| wanted.contains(t)).collect())
}

/// 主キーと、文字列のカラム（型名に text か varchar を含むもの）。
fn describe(conn: &mut Conn, table: &str) -> Result<(Vec<String>, Vec<String>)> {
    let rows: Vec<Row> = conn.query(format!("DESCRIBE {}", ident(table)))?;
    let mut primary_keys = Vec::new();
    let mut text_columns = Vec::new();
    for row in rows {
        let field: String = row.get("Field").unwrap_or_default();
        let kind: String = row.get("Type").unwrap_or_default();
        let key: String = row.get("Key").unwrap_or_default();
        if key == "PRI" {
            primary_keys.push(field.clone());
        }
        let kind = kind.to_ascii_lowercase();
        if kind.contains("text") || kind.contains("varchar") {
            text_columns.push(field);
        }
    }
    Ok((primary_keys, text_columns))
}

/// `col LIKE BINARY '%old%'`（JSON の形が違えばそれも OR でつなぐ）と、その値。
fn match_condition(col: &str, old: &str, old_json: &str) -> (String, Vec<String>) {
    let col = ident(col);
    let mut params = vec![format!("%{}%", esc_like(old))];
    if old_json != old {
        params.push(format!("%{}%", esc_like(old_json)));
        (
            format!("({col} LIKE BINARY ? OR {col} LIKE BINARY ?)"),
            params,
        )
    } else {
        (format!("{col} LIKE BINARY ?"), params)
    }
}

/// カラムごとに「old を含む行数」と「シリアライズ値らしい行があるか」を 1 回の走査で数える。
fn column_stats(
    conn: &mut Conn,
    table: &str,
    columns: &[String],
    old: &str,
    old_json: &str,
) -> Result<Vec<(u64, bool)>> {
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    let mut selects = Vec::new();
    let mut params: Vec<String> = Vec::new();
    for col in columns {
        let (cond, p) = match_condition(col, old, old_json);
        selects.push(format!("SUM({cond})"));
        selects.push(format!("MAX({} REGEXP '^[aiO]:[1-9]')", ident(col)));
        params.extend(p);
    }
    let sql = format!("SELECT {} FROM {}", selects.join(", "), ident(table));
    let row: Row = conn
        .exec_first(sql, params)?
        .unwrap_or_else(|| unreachable!("集計は必ず 1 行"));
    let num = |i: usize| -> u64 {
        // 空のテーブルでは SUM / MAX が NULL になる
        row.get_opt::<Option<u64>, _>(i)
            .and_then(|r| r.ok())
            .flatten()
            .unwrap_or(0)
    };
    Ok((0..columns.len())
        .map(|i| (num(2 * i), num(2 * i + 1) != 0))
        .collect())
}

/// 置き換えに使う値をまとめたもの。
struct Ctx<'a> {
    old: &'a str,
    new: &'a str,
    old_json: &'a str,
    new_json: &'a str,
    replacer: &'a Replacer,
    dry_run: bool,
}

/// old を含む行を主キーの順に 1000 行ずつ読み、1 行ずつ置き換えて UPDATE する
/// （dry-run では変わる行を数えるだけ）。WP-CLI の php_handle_col と同じ。
fn php_handle_col(
    conn: &mut Conn,
    table: &str,
    col: &str,
    primary_keys: &[String],
    ctx: &Ctx,
) -> Result<u64> {
    let (cond, cond_params) = match_condition(col, ctx.old, ctx.old_json);
    let keys_sql = primary_keys
        .iter()
        .map(|k| ident(k))
        .collect::<Vec<_>>()
        .join(",");
    let order_sql = primary_keys
        .iter()
        .map(|k| format!("{} ASC", ident(k)))
        .collect::<Vec<_>>()
        .join(",");
    let pk_where = primary_keys
        .iter()
        .map(|k| format!("{} = ?", ident(k)))
        .collect::<Vec<_>>()
        .join(" AND ");

    let mut count = 0;
    let mut skipped = Vec::new();
    let mut update_failed = false;
    // 前のページの最後の行の主キー
    let mut after: Option<Vec<mysql::Value>> = None;
    loop {
        let mut where_sql = cond.clone();
        let mut params: Vec<mysql::Value> = cond_params.iter().map(|p| p.as_str().into()).collect();
        if let Some(last) = &after {
            // (k1 > v1) OR (k1 = v1 AND k2 > v2) ... の形で、続きの行だけを読む
            let mut ors = Vec::new();
            for n in (0..primary_keys.len()).rev() {
                let mut ands = Vec::new();
                for (i, k) in primary_keys.iter().enumerate().take(n + 1) {
                    ands.push(format!("{} {} ?", ident(k), if i < n { "=" } else { ">" }));
                    params.push(last[i].clone());
                }
                ors.push(format!("( {} )", ands.join(" AND ")));
            }
            where_sql = format!("{where_sql} AND ( {} )", ors.join(" OR "));
        }
        let sql = format!(
            "SELECT {keys_sql} FROM {} WHERE {where_sql} ORDER BY {order_sql} LIMIT 1000",
            ident(table)
        );
        let rows: Vec<Row> = conn.exec(sql, params)?;
        let Some(last_row) = rows.last() else { break };
        after = Some(last_row.clone().unwrap());

        for row in rows {
            let keys = row.unwrap();
            let value: Option<Option<Vec<u8>>> = conn.exec_first(
                format!(
                    "SELECT {} FROM {} WHERE {pk_where}",
                    ident(col),
                    ident(table)
                ),
                keys.clone(),
            )?;
            let Some(Some(value)) = value else { continue };
            if value.is_empty() {
                continue;
            }
            let replaced = ctx.replacer.run(&value, &mut skipped);
            if replaced == value {
                continue;
            }
            if ctx.dry_run {
                count += 1;
                continue;
            }
            // 一度失敗したカラムには、それ以上書き込まない
            if update_failed {
                continue;
            }
            let mut params: Vec<mysql::Value> = vec![replaced.into()];
            params.extend(keys);
            let sql = format!(
                "UPDATE {} SET {} = ? WHERE {pk_where}",
                ident(table),
                ident(col)
            );
            match conn.exec_drop(sql, params) {
                Ok(()) => count += 1,
                Err(e) => {
                    update_failed = true;
                    eprintln!("Warning: Error updating column '{col}' in table '{table}': {e}");
                }
            }
        }
    }
    for class in skipped {
        eprintln!(
            "Warning: Skipping an uninitialized class \"{class}\", replacements might not be complete."
        );
    }
    Ok(count)
}

/// SQL の REPLACE() でカラム全体を置き換え、変わった行数を返す。WP-CLI の sql_handle_col と同じ。
fn sql_handle_col(conn: &mut Conn, table: &str, col: &str, ctx: &Ctx) -> Result<u64> {
    let c = ident(col);
    let (sql, params) = if ctx.old_json != ctx.old {
        (
            format!(
                "UPDATE {} SET {c} = REPLACE(REPLACE({c}, ?, ?), ?, ?)",
                ident(table)
            ),
            vec![ctx.old, ctx.new, ctx.old_json, ctx.new_json],
        )
    } else {
        (
            format!("UPDATE {} SET {c} = REPLACE({c}, ?, ?)", ident(table)),
            vec![ctx.old, ctx.new],
        )
    };
    match conn.exec_drop(sql, params) {
        Ok(()) => Ok(conn.affected_rows()),
        Err(e) => {
            eprintln!("Warning: Error updating column '{col}' in table '{table}': {e}");
            Ok(0)
        }
    }
}

/// 永続オブジェクトキャッシュ（wp-content/object-cache.php）を使っているか。
fn uses_object_cache(config_path: &Path) -> bool {
    config_path
        .parent()
        .map(|dir| dir.join("wp-content/object-cache.php").exists())
        .unwrap_or(false)
}

/// テーブル名・カラム名を ` で囲む（中の ` は二重にする）。
fn ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// LIKE の特殊文字（\ _ %）をエスケープする。
fn esc_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '_' | '%') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn json_strip_quotes(s: &str) -> String {
    String::from_utf8_lossy(&crate::replace::json_strip_quotes(s.as_bytes())).into_owned()
}

/// fnmatch の * と ? だけを扱う簡易版。
fn glob_match(pattern: &str, s: &str) -> bool {
    fn rec(p: &[char], s: &[char]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some('*'), _) => rec(&p[1..], s) || (!s.is_empty() && rec(p, &s[1..])),
            (Some('?'), Some(_)) => rec(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = s.chars().collect();
    rec(&p, &s)
}

/// 端末に出すときの表（WP-CLI の Ascii 表と同じ形）。
fn write_ascii_table(
    out: &mut impl Write,
    headers: &[String; 4],
    rows: &[[String; 4]],
) -> Result<()> {
    let width = |s: &str| unicode_width(s);
    let mut widths = headers.clone().map(|h| width(&h));
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(width(cell));
        }
    }
    let border: String = widths.iter().fold("+".to_string(), |mut b, w| {
        b.push_str(&"-".repeat(w + 2));
        b.push('+');
        b
    });
    let line = |row: &[String; 4]| -> String {
        let mut s = String::from("|");
        for (cell, w) in row.iter().zip(&widths) {
            s.push(' ');
            s.push_str(cell);
            s.push_str(&" ".repeat(w - width(cell)));
            s.push_str(" |");
        }
        s
    };
    writeln!(out, "{border}")?;
    writeln!(out, "{}", line(headers))?;
    writeln!(out, "{border}")?;
    for row in rows {
        writeln!(out, "{}", line(row))?;
    }
    writeln!(out, "{border}")?;
    Ok(())
}

/// パイプに出すときの表（WP-CLI の Tabular と同じく、タブ区切りで罫線なし）。
fn write_tabular(out: &mut impl Write, headers: &[String; 4], rows: &[[String; 4]]) -> Result<()> {
    writeln!(out, "{}", headers.join("\t"))?;
    for row in rows {
        writeln!(out, "{}", row.join("\t"))?;
    }
    Ok(())
}

/// 表示幅。テーブル名とカラム名は ASCII がほとんどなので、全角は 2 として数える程度にする。
fn unicode_width(s: &str) -> usize {
    s.chars()
        .map(|c| if (c as u32) < 0x1100 { 1 } else { 2 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob() {
        assert!(glob_match("wp_*", "wp_posts"));
        assert!(glob_match("wp_?osts", "wp_posts"));
        assert!(glob_match("wp_posts", "wp_posts"));
        assert!(!glob_match("wp_post", "wp_posts"));
        assert!(!glob_match("", "wp_posts"));
    }

    #[test]
    fn like_escape() {
        assert_eq!(esc_like("50%_off\\"), "50\\%\\_off\\\\");
    }

    #[test]
    fn ascii_table_layout() {
        let headers = ["Table", "Column", "Replacements", "Type"].map(String::from);
        let rows = [["wp_options", "option_value", "1", "PHP"].map(String::from)];
        let mut out = Vec::new();
        write_ascii_table(&mut out, &headers, &rows).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "+------------+--------------+--------------+------+\n\
             | Table      | Column       | Replacements | Type |\n\
             +------------+--------------+--------------+------+\n\
             | wp_options | option_value | 1            | PHP  |\n\
             +------------+--------------+--------------+------+\n"
        );
    }
}
