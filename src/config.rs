//! wp-config.php を PHP を使わずにテキストとして読み、DB 接続情報を取り出す。

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WpConfig {
    pub db_name: String,
    pub db_user: String,
    pub db_password: String,
    pub db_host: String,
    pub db_charset: String,
    pub table_prefix: String,
}

impl WpConfig {
    /// ファイルを読んでパースする。
    pub fn load(path: &Path) -> Result<Self> {
        let src = std::fs::read_to_string(path)
            .with_context(|| format!("{} を読めませんでした", path.display()))?;
        Self::parse(&src).with_context(|| format!("{} の解析に失敗しました", path.display()))
    }

    pub fn parse(src: &str) -> Result<Self> {
        let src = strip_comments(src);

        let define_re = Regex::new(
            r#"(?s)define\s*\(\s*(['"])(DB_[A-Z_]+)['"]\s*,\s*(?:'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|([^)]*?))\s*\)"#,
        )
        .unwrap();

        let mut db_name = None;
        let mut db_user = None;
        let mut db_password = None;
        let mut db_host = None;
        let mut db_charset = None;

        for cap in define_re.captures_iter(&src) {
            let key = &cap[2];
            let value = if let Some(v) = cap.get(3) {
                Ok(unescape_single(v.as_str()))
            } else if let Some(v) = cap.get(4) {
                Ok(unescape_double(v.as_str()))
            } else {
                // getenv(...) など、文字列リテラル以外で書かれている
                Err(cap.get(5).map(|m| m.as_str().trim().to_string()).unwrap_or_default())
            };
            let slot = match key {
                "DB_NAME" => &mut db_name,
                "DB_USER" => &mut db_user,
                "DB_PASSWORD" => &mut db_password,
                "DB_HOST" => &mut db_host,
                "DB_CHARSET" => &mut db_charset,
                _ => continue,
            };
            // 最初の定義を採用する（PHP の define も 2 回目は無視される）
            if slot.is_none() {
                *slot = Some((key.to_string(), value));
            }
        }

        let take = |slot: Option<(String, std::result::Result<String, String>)>, key: &str| -> Result<Option<String>> {
            match slot {
                None => Ok(None),
                Some((_, Ok(v))) => Ok(Some(v)),
                Some((_, Err(expr))) => bail!(
                    "{key} が文字列リテラルではありません（{expr}）。--config で値を直接書いたファイルを渡してください"
                ),
            }
        };

        let prefix_re =
            Regex::new(r#"\$table_prefix\s*=\s*(?:'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)")\s*;"#)
                .unwrap();
        let table_prefix = prefix_re
            .captures(&src)
            .map(|c| {
                c.get(1)
                    .map(|m| unescape_single(m.as_str()))
                    .or_else(|| c.get(2).map(|m| unescape_double(m.as_str())))
                    .unwrap_or_default()
            })
            .unwrap_or_else(|| "wp_".to_string());

        Ok(Self {
            db_name: take(db_name, "DB_NAME")?.ok_or_else(|| anyhow!("DB_NAME が見つかりません"))?,
            db_user: take(db_user, "DB_USER")?.ok_or_else(|| anyhow!("DB_USER が見つかりません"))?,
            db_password: take(db_password, "DB_PASSWORD")?.unwrap_or_default(),
            db_host: take(db_host, "DB_HOST")?.unwrap_or_else(|| "localhost".to_string()),
            db_charset: take(db_charset, "DB_CHARSET")?.unwrap_or_else(|| "utf8mb4".to_string()),
            table_prefix,
        })
    }
}

/// --config が無いとき、カレントディレクトリから親へ向かって wp-config.php を探す。
pub fn find_default(start: &Path) -> Result<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let candidate = d.join("wp-config.php");
        if candidate.is_file() {
            return Ok(candidate);
        }
        dir = d.parent();
    }
    bail!(
        "wp-config.php が見つかりません（{} から上へ探しました）。--config でパスを指定してください",
        start.display()
    )
}

/// /* */ ブロックコメントと、行頭の // や # のコメント行を取り除く。
fn strip_comments(src: &str) -> String {
    let block = Regex::new(r"(?s)/\*.*?\*/").unwrap();
    let without_block = block.replace_all(src, "");
    without_block
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !(t.starts_with("//") || t.starts_with('#'))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn unescape_single(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('\'') | Some('\\') => out.push(chars.next().unwrap()),
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('"') | Some('\\') | Some('$') => out.push(chars.next().unwrap()),
                Some('n') => { chars.next(); out.push('\n') }
                Some('t') => { chars.next(); out.push('\t') }
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?php
// ** Database settings ** //
define( 'DB_NAME', 'wordpress' );
define( 'DB_USER', "wp_user" );
define( 'DB_PASSWORD', 'p@ss\'word' );
define( 'DB_HOST', 'localhost:3307' );
define( 'DB_CHARSET', 'utf8mb4' );
// define( 'DB_NAME', 'old_db' );
/* define( 'DB_USER', 'old_user' ); */
$table_prefix = 'wpx_';
"#;

    #[test]
    fn parses_standard_config() {
        let c = WpConfig::parse(SAMPLE).unwrap();
        assert_eq!(c.db_name, "wordpress");
        assert_eq!(c.db_user, "wp_user");
        assert_eq!(c.db_password, "p@ss'word");
        assert_eq!(c.db_host, "localhost:3307");
        assert_eq!(c.db_charset, "utf8mb4");
        assert_eq!(c.table_prefix, "wpx_");
    }

    #[test]
    fn defaults_when_missing() {
        let c = WpConfig::parse("<?php define('DB_NAME','a'); define('DB_USER','b');").unwrap();
        assert_eq!(c.db_password, "");
        assert_eq!(c.db_host, "localhost");
        assert_eq!(c.table_prefix, "wp_");
    }

    #[test]
    fn rejects_non_literal() {
        let err = WpConfig::parse("<?php define('DB_NAME', getenv('DB_NAME')); define('DB_USER','b');")
            .unwrap_err();
        assert!(format!("{err:#}").contains("DB_NAME が文字列リテラルではありません"));
    }

    #[test]
    fn missing_db_name_is_error() {
        assert!(WpConfig::parse("<?php define('DB_USER','b');").is_err());
    }
}
