//! WP-CLI search-replace の SQL export 出力。DB 接続や置換処理には触れない。
//!
//! 値は mysqli のテキスト結果と同じくバイト列か SQL NULL として受け取る。
//! 数値を含む非 NULL 値はすべて引用し、接続文字セットの文字境界を保つ。
//! db::connect と同じく NO_BACKSLASH_ESCAPES が無効であることを前提とする。

use crate::sql_charset::Charset;

use std::io::{self, Write};
use std::num::NonZeroUsize;

pub const DEFAULT_INSERT_SIZE: NonZeroUsize = NonZeroUsize::new(50).unwrap();

/// SHOW CREATE TABLE が返す定義をそのまま出す。行がないテーブルも DDL は出力する。
pub fn write_schema(out: &mut impl Write, table: &str, create_sql: &[u8]) -> io::Result<()> {
    writeln!(out, "\nDROP TABLE IF EXISTS {};", identifier(table))?;
    out.write_all(create_sql)?;
    out.write_all(b";\n")
}

/// INSERT を指定行数で分割して出す。ページ間で同じ writer を使い、最後に finish する。
/// 保持するのは INSERT のヘッダと行数だけで、テーブル全体をメモリに溜めない。
pub struct InsertWriter<'a, W: Write> {
    out: &'a mut W,
    prefix: Vec<u8>,
    columns: usize,
    insert_size: NonZeroUsize,
    pending: usize,
    charset: Charset,
}

impl<'a, W: Write> InsertWriter<'a, W> {
    pub fn new(
        out: &'a mut W,
        table: &str,
        columns: &[String],
        insert_size: NonZeroUsize,
    ) -> io::Result<Self> {
        if columns.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "export requires at least one column",
            ));
        }
        let names = columns
            .iter()
            .map(|name| identifier(name))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            out,
            prefix: format!("INSERT INTO {} ({names}) VALUES \n", identifier(table)).into_bytes(),
            columns: columns.len(),
            insert_size,
            pending: 0,
            charset: Charset::default(),
        })
    }

    pub fn with_charset(mut self, charset: Charset) -> Self {
        self.charset = charset;
        self
    }

    /// SQL NULL は None。空文字列や文字列 "NULL" は Some として区別する。
    pub fn write_row(&mut self, values: &[Option<&[u8]>]) -> io::Result<()> {
        if values.len() != self.columns {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "export row has a different column count",
            ));
        }
        if self.pending == 0 {
            self.out.write_all(&self.prefix)?;
        } else {
            self.out.write_all(b",\n")?;
        }
        self.out.write_all(b"(")?;
        for (i, value) in values.iter().enumerate() {
            if i > 0 {
                self.out.write_all(b", ")?;
            }
            match value {
                None => self.out.write_all(b"NULL")?,
                Some(value) => write_quoted(self.out, value, self.charset)?,
            }
        }
        self.out.write_all(b")")?;
        self.pending += 1;
        if self.pending == self.insert_size.get() {
            self.out.write_all(b";\n")?;
            self.pending = 0;
        }
        Ok(())
    }

    pub fn finish(self) -> io::Result<()> {
        if self.pending != 0 {
            self.out.write_all(b";\n")?;
        }
        self.out.flush()
    }
}

fn identifier(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// 文字セットの有効な多バイト列は丸ごと保存し、単一バイトと不正な先頭を逃がす。
fn write_quoted(out: &mut impl Write, value: &[u8], charset: Charset) -> io::Result<()> {
    out.write_all(b"'")?;
    let (mut start, mut at) = (0, 0);
    while at < value.len() {
        let n = charset.valid_len(&value[at..]);
        if n > 0 {
            at += n;
            continue;
        }
        let byte = value[at];
        let escaped = if charset.escape_invalid_head(byte) {
            Some(byte)
        } else {
            match byte {
                0 => Some(b'0'),
                b'\n' => Some(b'n'),
                b'\r' => Some(b'r'),
                0x1a => Some(b'Z'),
                b'\\' | b'\'' | b'"' => Some(byte),
                _ => None,
            }
        };
        if let Some(escaped) = escaped {
            out.write_all(&value[start..at])?;
            out.write_all(&[b'\\', escaped])?;
            start = at + 1;
        }
        at += 1;
    }
    out.write_all(&value[start..])?;
    out.write_all(b"'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibyte_backslash_tails_and_invalid_leads() {
        for name in ["big5", "sjis", "cp932", "gbk", "gb18030"] {
            let mut out = Vec::new();
            write_quoted(&mut out, b"\x81\\'", Charset::from_name(name).unwrap()).unwrap();
            if name == "big5" {
                assert_eq!(out, b"'\x81\\\\\\''");
            } else {
                assert_eq!(out, b"'\x81\\\\''");
            }
        }
        let mut out = Vec::new();
        write_quoted(&mut out, b"\xbf'", Charset::Gbk).unwrap();
        assert_eq!(out, b"'\\\xbf\\''");
        assert_eq!(Charset::Gb18030.valid_len(b"\x81\x30\x81\x30"), 4);
        assert_eq!(Charset::Gb18030.valid_len(b"\x81\x30\x81"), 0);
        assert_eq!(Charset::EucJp.valid_len(b"\x8f\xa1\xa1"), 3);
    }

    #[test]
    fn gb18030_invalid_leads_follow_fixed_mysqlnd() {
        let mut out = Vec::new();
        write_quoted(&mut out, b"\xbf'", Charset::Gb18030).unwrap();
        assert_eq!(out, b"'\\\xbf\\''");
        let mut out = Vec::new();
        write_quoted(&mut out, b"\x81\x30\x81", Charset::Gb18030).unwrap();
        assert_eq!(out, b"'\\\x81\x30\\\x81'");
    }

    #[test]
    fn sql_null_numeric_strings_and_binary_stay_distinct() {
        let mut out = Vec::new();
        let mut writer = InsertWriter::new(
            &mut out,
            "wp_`table",
            &["a`b".into(), "n".into()],
            DEFAULT_INSERT_SIZE,
        )
        .unwrap();
        writer.write_row(&[Some(b"0"), None]).unwrap();
        writer.write_row(&[Some(b""), Some(b"NULL")]).unwrap();
        writer
            .write_row(&[Some(b"\0\n\r\x1a\\'\"\xff"), Some("日本😀%s".as_bytes())])
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(out, [b"INSERT INTO `wp_``table` (`a``b`, `n`) VALUES \n('0', NULL),\n('', 'NULL'),\n('\\0\\n\\r\\Z\\\\\\'\\\"\xff', '".as_slice(), "日本😀%s".as_bytes(), b"');\n"].concat());
    }

    #[test]
    fn batching_spans_input_pages_and_finishes_without_an_empty_insert() {
        let mut out = Vec::new();
        let mut writer =
            InsertWriter::new(&mut out, "t", &["v".into()], NonZeroUsize::new(3).unwrap()).unwrap();
        for page in [2, 2, 2] {
            for _ in 0..page {
                writer.write_row(&[Some(b"x")]).unwrap();
            }
        }
        writer.finish().unwrap();
        let statement = "INSERT INTO `t` (`v`) VALUES \n('x'),\n('x'),\n('x');\n";
        assert_eq!(out, statement.repeat(2).as_bytes());
    }

    #[test]
    fn empty_table_emits_only_schema() {
        let mut out = Vec::new();
        write_schema(&mut out, "empty", b"CREATE TABLE `empty` (\n  `id` int\n)").unwrap();
        InsertWriter::new(&mut out, "empty", &["id".into()], DEFAULT_INSERT_SIZE)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(
            out,
            b"\nDROP TABLE IF EXISTS `empty`;\nCREATE TABLE `empty` (\n  `id` int\n);\n"
        );
    }

    #[test]
    fn row_shape_errors_do_not_start_a_statement() {
        let mut out = Vec::new();
        assert!(InsertWriter::new(&mut out, "t", &[], DEFAULT_INSERT_SIZE).is_err());
        let mut writer =
            InsertWriter::new(&mut out, "t", &["v".into()], DEFAULT_INSERT_SIZE).unwrap();
        assert_eq!(
            writer.write_row(&[]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        writer.finish().unwrap();
        assert!(out.is_empty());
    }

    struct FailingWriter {
        remaining: usize,
    }
    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("disk full"));
            }
            let n = self.remaining.min(buf.len());
            self.remaining -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }

    #[test]
    fn write_and_flush_errors_are_returned() {
        assert!(
            write_schema(
                &mut FailingWriter { remaining: 5 },
                "t",
                b"CREATE TABLE t (x int)"
            )
            .is_err()
        );
        let mut out = FailingWriter { remaining: 10 };
        let mut writer =
            InsertWriter::new(&mut out, "t", &["v".into()], DEFAULT_INSERT_SIZE).unwrap();
        assert!(writer.write_row(&[Some(b"x")]).is_err());
        let mut out = FailingWriter { remaining: 100 };
        let mut writer =
            InsertWriter::new(&mut out, "t", &["v".into()], DEFAULT_INSERT_SIZE).unwrap();
        writer.write_row(&[Some(b"x")]).unwrap();
        assert_eq!(writer.finish().unwrap_err().to_string(), "flush failed");
    }

    /// 本家 write_sql_row_fields との比較。PHP 側で取得した行をそのまま入力する。
    #[test]
    #[ignore]
    fn sql_export_dump() {
        let input = std::fs::read_to_string(std::env::var("SQL_EXPORT_CASES").unwrap()).unwrap();
        let mut results = String::new();
        for line in input.lines() {
            let c: serde_json::Value = serde_json::from_str(line).unwrap();
            let mut out = Vec::new();
            let table = c["table"].as_str().unwrap();
            if let Some(ddl) = c["ddl"].as_str() {
                write_schema(&mut out, table, ddl.as_bytes()).unwrap();
            }
            let columns: Vec<String> = serde_json::from_value(c["columns"].clone()).unwrap();
            let rows: Vec<Vec<Option<Vec<u8>>>> =
                serde_json::from_value(c["rows"].clone()).unwrap();
            let limit = c["limit"]
                .as_u64()
                .map(|n| NonZeroUsize::new(n as usize).unwrap())
                .unwrap_or(DEFAULT_INSERT_SIZE);
            let charset = Charset::from_name(c["charset"].as_str().unwrap_or("utf8mb4")).unwrap();
            let mut writer = InsertWriter::new(&mut out, table, &columns, limit)
                .unwrap()
                .with_charset(charset);
            for row in &rows {
                writer
                    .write_row(&row.iter().map(|v| v.as_deref()).collect::<Vec<_>>())
                    .unwrap();
            }
            writer.finish().unwrap();
            results.push_str(&serde_json::to_string(&out).unwrap());
            results.push('\n');
        }
        std::fs::write(std::env::var("SQL_EXPORT_OUT").unwrap(), results).unwrap();
    }
}
