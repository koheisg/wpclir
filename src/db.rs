//! wp-config.php の情報から MySQL / MariaDB に直接つなぐ。

use crate::config::WpConfig;
use anyhow::{Context, Result};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder};
use std::path::Path;

/// DB_HOST の書き方（WordPress と同じ解釈）。
#[derive(Debug, PartialEq, Eq)]
pub enum Endpoint {
    Tcp { host: String, port: u16 },
    Socket(String),
}

/// "localhost" / "127.0.0.1:3307" / "localhost:/path/mysqld.sock" / "[::1]:3306" を解釈する。
/// PHP の mysqli はポートなしの "localhost" をソケット接続として扱うので、それに合わせる。
pub fn parse_host(db_host: &str) -> Endpoint {
    let (host, rest) = if let Some(stripped) = db_host.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((h, r)) => (h.to_string(), r.strip_prefix(':').map(str::to_string)),
            None => (db_host.to_string(), None),
        }
    } else {
        match db_host.split_once(':') {
            Some((h, r)) => (h.to_string(), Some(r.to_string())),
            None => (db_host.to_string(), None),
        }
    };

    match rest {
        Some(r) if r.starts_with('/') => Endpoint::Socket(r),
        Some(r) => match r.parse::<u16>() {
            Ok(port) => Endpoint::Tcp { host, port },
            Err(_) => Endpoint::Tcp { host, port: 3306 },
        },
        None if host == "localhost" => match default_socket() {
            Some(s) => Endpoint::Socket(s),
            None => Endpoint::Tcp { host: "127.0.0.1".into(), port: 3306 },
        },
        None => Endpoint::Tcp { host, port: 3306 },
    }
}

fn default_socket() -> Option<String> {
    [
        "/var/run/mysqld/mysqld.sock",
        "/run/mysqld/mysqld.sock",
        "/tmp/mysql.sock",
        "/var/lib/mysql/mysql.sock",
    ]
    .iter()
    .find(|p| Path::new(p).exists())
    .map(|p| p.to_string())
}

pub fn connect(cfg: &WpConfig) -> Result<Conn> {
    let endpoint = parse_host(&cfg.db_host);
    let mut opts = OptsBuilder::new()
        .user(Some(&cfg.db_user))
        .pass(Some(&cfg.db_password))
        .db_name(Some(&cfg.db_name))
        .init(vec![format!("SET NAMES {}", sanitize_charset(&cfg.db_charset))]);
    opts = match &endpoint {
        Endpoint::Tcp { host, port } => opts.ip_or_hostname(Some(host.clone())).tcp_port(*port),
        Endpoint::Socket(path) => opts.socket(Some(path.clone())),
    };
    let mut conn = Conn::new(opts).with_context(|| format!("データベースに接続できませんでした（{endpoint:?}）"))?;
    set_sql_mode(&mut conn)?;
    Ok(conn)
}

/// WordPress が DB につなぐときと同じく、sql_mode から WordPress と合わないモードを外す
/// （wpdb::set_sql_mode、WordPress 7.2.0）。
fn set_sql_mode(conn: &mut Conn) -> Result<()> {
    const INCOMPATIBLE: &[&str] = &[
        "NO_ZERO_DATE",
        "ONLY_FULL_GROUP_BY",
        "STRICT_TRANS_TABLES",
        "STRICT_ALL_TABLES",
        "TRADITIONAL",
        "ANSI",
        "NO_BACKSLASH_ESCAPES",
    ];
    let modes: Option<Option<String>> = conn.query_first("SELECT @@SESSION.sql_mode")?;
    let Some(modes) = modes.flatten().filter(|m| !m.is_empty()) else {
        return Ok(());
    };
    let kept: Vec<String> = modes
        .split(',')
        .map(|m| m.to_ascii_uppercase())
        // SQL に埋め込むので、モード名に使われる文字だけを通す
        .filter(|m| !INCOMPATIBLE.contains(&m.as_str()) && m.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect();
    conn.query_drop(format!("SET SESSION sql_mode='{}'", kept.join(",")))?;
    Ok(())
}

/// SET NAMES に埋め込むので英数字と _ だけ許す。
fn sanitize_charset(c: &str) -> &str {
    if !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        c
    } else {
        "utf8mb4"
    }
}

/// テーブル接頭辞をクエリに埋め込むため、英数字と _ だけ許す。
pub fn table(cfg: &WpConfig, name: &str) -> Result<String> {
    let p = &cfg.table_prefix;
    anyhow::ensure!(
        p.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
        "テーブル接頭辞に使えない文字があります: {p}"
    );
    Ok(format!("`{p}{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_with_port() {
        assert_eq!(parse_host("db.example.com:3307"), Endpoint::Tcp { host: "db.example.com".into(), port: 3307 });
    }

    #[test]
    fn host_with_socket() {
        assert_eq!(parse_host("localhost:/tmp/my.sock"), Endpoint::Socket("/tmp/my.sock".into()));
    }

    #[test]
    fn ipv6_host() {
        assert_eq!(parse_host("[::1]:3306"), Endpoint::Tcp { host: "::1".into(), port: 3306 });
    }

    #[test]
    fn plain_host() {
        assert_eq!(parse_host("127.0.0.1"), Endpoint::Tcp { host: "127.0.0.1".into(), port: 3306 });
    }
}
