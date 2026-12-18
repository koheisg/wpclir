//! WP-CLI の Formatter（v3.0.1）と php-cli-tools の表（v0.13.3）を再現する。
//!
//! 一覧系のコマンド（option list など）の `--format` `--fields` `--field` を受け持つ。
//! - table: 端末なら罫線つきの表（端末の幅に収まるよう折り返す）、パイプならタブ区切り
//! - csv: PHP の fputcsv と同じ。先頭が = + - @ タブ CR の値には ' を付ける
//! - json: 末尾に改行を付けない（WP-CLI と同じ）
//! - count: 件数だけ。これも改行なし
//! - yaml: WP-CLI が使う Spyc（wp-cli/mustangostang-spyc 0.6.7）の YAMLDump($v, 2, 0) と同じ

use crate::output;
use crate::serialized::{Key, Value};
use crate::unicode_tables::{EAW, MARK};
use anyhow::Result;
use std::io::{IsTerminal, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Table,
    Csv,
    Json,
    Count,
    Yaml,
}

/// 一覧の 1 件。フィールド名と値の組を順に持つ。
pub type Item = Vec<(String, Value)>;

pub struct Formatter {
    pub format: Format,
    pub fields: Vec<String>,
    pub field: Option<String>,
}

/// 表やCSVのセルに入れる値の上限（バイト数）。これを超えると切って "..." を付ける。
const MAX_CELL_WIDTH: usize = 2048;

fn get<'a>(item: &'a Item, field: &str) -> Option<&'a Value> {
    item.iter().find(|(k, _)| k == field).map(|(_, v)| v)
}

impl Formatter {
    /// `--fields` はカンマで区切り、前後の空白を取る。
    pub fn new(
        format: Format,
        fields: Option<&str>,
        default_fields: &[&str],
        field: Option<String>,
    ) -> Self {
        let fields = match fields {
            Some(f) => f.split(',').map(|s| s.trim().to_string()).collect(),
            None => default_fields.iter().map(|s| s.to_string()).collect(),
        };
        Self {
            format,
            fields,
            field,
        }
    }

    pub fn display_items(&self, items: &[Item], out: &mut impl Write) -> Result<()> {
        if let Some(field) = &self.field {
            return self.show_single_field(items, field, out);
        }
        if self.format != Format::Count && !items.is_empty() {
            for f in &self.fields {
                if !items.iter().any(|it| get(it, f).is_some()) {
                    eprintln!("Warning: Field not found in any item: {f}.");
                }
            }
        }
        // 同じフィールドを二度指定しても 1 つにまとまる（PHP の連想配列と同じ）
        let mut fields: Vec<&String> = Vec::new();
        for f in &self.fields {
            if !fields.contains(&f) {
                fields.push(f);
            }
        }
        match self.format {
            Format::Count => write!(out, "{}", items.len())?,
            Format::Yaml => out.write_all(&yaml_dump(&picked(items, &fields)))?,
            Format::Json => {
                write!(
                    out,
                    "{}",
                    output::json_encode_partial(&picked(items, &fields))
                )?;
            }
            Format::Table | Format::Csv => {
                let headers: Vec<Vec<u8>> = fields.iter().map(|f| f.as_bytes().to_vec()).collect();
                let rows: Vec<Vec<Vec<u8>>> = items
                    .iter()
                    .map(|it| fields.iter().map(|f| cell(get(it, f))).collect())
                    .collect();
                if self.format == Format::Csv {
                    write_csv(out, &headers, &rows)?;
                } else {
                    write_table(out, &headers, &rows, is_piped(), shell_columns)?;
                }
            }
        }
        Ok(())
    }

    fn show_single_field(&self, items: &[Item], field: &str, out: &mut impl Write) -> Result<()> {
        let mut values = Vec::new();
        for item in items {
            let v = get(item, field).cloned().unwrap_or(Value::Null);
            if self.format == Format::Json {
                values.push((Key::Int(values.len() as i64), v));
            } else if self.format == Format::Yaml {
                out.write_all(&yaml_dump(&v))?;
                out.write_all(b"\n")?;
            } else {
                out.write_all(&output::plaintext(&v))?;
                out.write_all(b"\n")?;
            }
        }
        if !items.is_empty() && !items.iter().any(|it| get(it, field).is_some()) {
            eprintln!("Warning: Field not found in any item: {field}.");
        }
        if self.format == Format::Json {
            // ここは JSON_PARTIAL_OUTPUT_ON_ERROR なしの json_encode（失敗すると何も出ない）
            write!(
                out,
                "{}",
                output::json_encode(&Value::Array(values)).unwrap_or_default()
            )?;
        }
        Ok(())
    }
}

/// 各項目から指定のフィールドだけを取り出した、PHP の配列の配列（Utils\pick_fields）。
fn picked(items: &[Item], fields: &[&String]) -> Value {
    Value::Array(
        items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let obj = fields
                    .iter()
                    .map(|f| {
                        let v = get(it, f).cloned().unwrap_or(Value::Null);
                        (Key::Str(f.as_bytes().to_vec()), v)
                    })
                    .collect();
                (Key::Int(i as i64), Value::Array(obj))
            })
            .collect(),
    )
}

/// 表と CSV のセルの文字列。配列やオブジェクトは JSON、真偽値は true / false にする。
fn cell(v: Option<&Value>) -> Vec<u8> {
    let s = match v {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Bool(b)) => {
            return if *b {
                b"true".to_vec()
            } else {
                b"false".to_vec()
            };
        }
        Some(
            v @ (Value::Array(_) | Value::Object { .. } | Value::Custom { .. } | Value::Enum(_)),
        ) => output::json_encode(v).unwrap_or_default().into_bytes(),
        Some(Value::Str(s)) => s.clone(),
        Some(v) => output::plaintext(v),
    };
    // 長すぎる値はバイト単位で切る（PHP の substr と同じく、文字の途中で切れることもある）
    if s.len() > MAX_CELL_WIDTH {
        let mut t = s[..MAX_CELL_WIDTH].to_vec();
        t.extend_from_slice(b"...");
        t
    } else {
        s
    }
}

// ---------------------------------------------------------------- CSV

fn escape_csv_value(v: &[u8]) -> Vec<u8> {
    match v.first() {
        Some(b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r') => {
            let mut s = vec![b'\''];
            s.extend_from_slice(v);
            s
        }
        _ => v.to_vec(),
    }
}

/// PHP の fputcsv($fd, $fields, ',', '"', '\\') と同じ 1 行。
fn csv_line(fields: &[Vec<u8>], out: &mut impl Write) -> std::io::Result<()> {
    let mut line = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            line.push(b',');
        }
        let f = escape_csv_value(f);
        if f.iter().any(|c| b",\"\\\n\r\t ".contains(c)) {
            line.push(b'"');
            let mut escaped = false;
            for &c in &f {
                if c == b'\\' {
                    escaped = true;
                } else if !escaped && c == b'"' {
                    line.push(b'"');
                } else {
                    escaped = false;
                }
                line.push(c);
            }
            line.push(b'"');
        } else {
            line.extend_from_slice(&f);
        }
    }
    line.push(b'\n');
    out.write_all(&line)
}

fn write_csv(out: &mut impl Write, headers: &[Vec<u8>], rows: &[Vec<Vec<u8>>]) -> Result<()> {
    csv_line(headers, out)?;
    for row in rows {
        csv_line(row, out)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- 表

/// php-cli-tools の Shell::isPiped。SHELL_PIPE があればそれに従う。
pub fn is_piped() -> bool {
    match std::env::var("SHELL_PIPE") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        Err(_) => !std::io::stdout().is_terminal(),
    }
}

/// php-cli-tools の Shell::columns。COLUMNS、stty size、tput cols の順に見て、なければ 80。
pub fn shell_columns() -> usize {
    if let Some(n) = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        && n > 0
    {
        return n;
    }
    let run = |cmd: &str, args: &[&str]| -> Option<String> {
        let out = std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if let Some(size) = run("stty", &["size"])
        && let Some(n) = size
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<usize>().ok())
        && n > 0
    {
        return n;
    }
    if std::env::var_os("TERM").is_some()
        && let Some(n) = run("tput", &["cols"]).and_then(|c| c.parse::<usize>().ok())
        && n > 0
    {
        return n;
    }
    80
}

/// 表を書く。パイプならタブ区切り（罫線なし）、端末なら罫線つき。
pub fn write_table(
    out: &mut impl Write,
    headers: &[Vec<u8>],
    rows: &[Vec<Vec<u8>>],
    piped: bool,
    columns: impl Fn() -> usize,
) -> Result<()> {
    let lines = if piped {
        tabular_lines(headers, rows)
    } else {
        ascii_lines(headers, rows, columns())
    };
    for line in lines {
        out.write_all(&line)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn split_lines(v: &[u8]) -> Vec<Vec<u8>> {
    // preg_split('/\r\n|\n/')
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0;
    while i < v.len() {
        if v[i] == b'\n' {
            out.push(std::mem::take(&mut cur));
        } else if v[i] == b'\r' && v.get(i + 1) == Some(&b'\n') {
            out.push(std::mem::take(&mut cur));
            i += 1;
        } else {
            cur.push(v[i]);
        }
        i += 1;
    }
    out.push(cur);
    out
}

fn replace_tabs(v: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len());
    for &c in v {
        if c == b'\t' {
            out.extend_from_slice(b"    ");
        } else {
            out.push(c);
        }
    }
    out
}

fn tabular_lines(headers: &[Vec<u8>], rows: &[Vec<Vec<u8>>]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    for row in std::iter::once(headers).chain(rows.iter().map(|r| r.as_slice())) {
        // セルの中の改行は、同じ列の次の行に回す
        let split: Vec<Vec<Vec<u8>>> = row.iter().map(|c| split_lines(&replace_tabs(c))).collect();
        let height = split.iter().map(Vec::len).max().unwrap_or(1);
        for n in 0..height {
            let cells: Vec<&[u8]> = split
                .iter()
                .map(|parts| parts.get(n).map(|p| p.as_slice()).unwrap_or(b""))
                .collect();
            lines.push(cells.join(&b'\t'));
        }
    }
    lines
}

/// 列の幅を端末の幅に収める（php-cli-tools の Ascii::setWidths と同じ計算）。
fn constrain_widths(mut widths: Vec<usize>, columns: usize) -> Vec<usize> {
    let n = widths.len();
    if n == 0 {
        return widths;
    }
    // 列の間の罫線 (n-1)、両端の罫線 2、各列の左右の余白 2n
    let max_width = columns as i64 - (n as i64 - 1) - 2 - 2 * n as i64;
    let sum: usize = widths.iter().sum();
    if max_width <= 0 || sum as i64 <= max_width {
        return widths;
    }
    let max_width = max_width as usize;
    let avg = max_width / n;
    let mut resize: Vec<usize> = Vec::new();
    let mut extra = 0;
    for &w in &widths {
        if w > avg {
            resize.push(w);
        } else {
            extra += avg - w;
        }
    }
    if !resize.is_empty() && extra > 0 {
        let avg_extra = extra / resize.len();
        for i in 0..n {
            if resize.contains(&widths[i]) {
                widths[i] = avg + avg_extra;
                resize.remove(0);
                // 最後に縮める列が残りの幅をもらう
                if resize.is_empty() {
                    widths[i] = 0;
                    let rest: usize = widths.iter().sum();
                    widths[i] = max_width.saturating_sub(rest);
                }
            }
        }
    }
    widths
}

fn ascii_lines(headers: &[Vec<u8>], rows: &[Vec<Vec<u8>>], columns: usize) -> Vec<Vec<u8>> {
    let mut widths: Vec<usize> = headers.iter().map(|h| width(h)).collect();
    for row in rows {
        for (w, c) in widths.iter_mut().zip(row) {
            *w = (*w).max(width(c));
        }
    }
    let widths = constrain_widths(widths, columns);
    let mut border = b"+".to_vec();
    for w in &widths {
        border.extend(std::iter::repeat_n(b'-', w + 2));
        border.push(b'+');
    }
    let mut lines = vec![
        border.clone(),
        ascii_row(headers, &widths).concat(),
        border.clone(),
    ];
    for row in rows {
        lines.extend(ascii_row(row, &widths));
    }
    if !rows.is_empty() {
        lines.push(border);
    }
    lines
}

/// 1 行ぶん。セルが列の幅より広いか改行を含むときは、続きを次の行に回す。
fn ascii_row(row: &[Vec<u8>], widths: &[usize]) -> Vec<Vec<u8>> {
    let mut first: Vec<Vec<u8>> = Vec::new();
    let mut extra: Vec<Vec<Vec<u8>>> = Vec::new();
    for (c, &w) in row.iter().zip(widths) {
        if w > 0 && (width(c) > w || c.contains(&b'\n')) {
            let mut wrapped = Vec::new();
            for line in split_lines(c) {
                wrapped.extend(wrap(&line, w));
            }
            let mut it = wrapped.into_iter();
            first.push(it.next().unwrap_or_default());
            extra.push(it.collect());
        } else {
            first.push(c.clone());
            extra.push(Vec::new());
        }
    }
    let render = |cells: &[Vec<u8>]| -> Vec<u8> {
        let mut s = b"|".to_vec();
        for (c, &w) in cells.iter().zip(widths) {
            let c = replace_tabs(c);
            s.push(b' ');
            s.extend_from_slice(&c);
            // 表示幅で揃える（幅を超えるセルには何も足さない）
            s.extend(std::iter::repeat_n(b' ', w.saturating_sub(width(&c))));
            s.extend_from_slice(b" |");
        }
        s
    };
    let mut lines = vec![render(&first)];
    if extra.iter().any(|e| !e.is_empty()) {
        // 列ごとの続きを、どれかの列が尽きるまで（php-cli-tools と同じく 1 列でも残れば）並べる
        loop {
            let mut has_more = false;
            let cells: Vec<Vec<u8>> = extra
                .iter_mut()
                .map(|e| {
                    let v = if e.is_empty() {
                        Vec::new()
                    } else {
                        e.remove(0)
                    };
                    if !e.is_empty() {
                        has_more = true;
                    }
                    v
                })
                .collect();
            lines.push(render(&cells));
            if !has_more {
                break;
            }
        }
    }
    lines
}

// ---------------------------------------------------------------- 表示幅

fn in_table(c: char, table: &[(u32, u32)]) -> bool {
    let c = c as u32;
    table
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// 書記素クラスタに近い区切り（結合文字、ZWJ でつながる絵文字、CRLF をひとまとまりにする）。
fn graphemes(s: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut prev: Option<char> = None;
    for (i, c) in s.char_indices() {
        let joins = prev.is_some()
            && (in_table(c, MARK)
                || c == '\u{200D}'
                || prev == Some('\u{200D}')
                || (prev == Some('\r') && c == '\n')
                || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c));
        if !joins && i > 0 {
            out.push(&s[start..i]);
            start = i;
        }
        prev = Some(c);
    }
    if !s.is_empty() {
        out.push(&s[start..]);
    }
    out
}

/// php-cli-tools の strwidth。書記素の数に、全角の文字の数を足す。
pub fn width(v: &[u8]) -> usize {
    match std::str::from_utf8(v) {
        Ok(s) => graphemes(s).len() + s.chars().filter(|&c| in_table(c, EAW)).count(),
        Err(_) => v.len(),
    }
}

/// php-cli-tools の safe_substr($s, 0, $width, true) で、幅に収まる先頭部分を返す。
fn take_width(s: &str, w: usize) -> &str {
    let gs = graphemes(s);
    let end: usize = gs.iter().take(w).map(|g| g.len()).sum();
    let head = &s[..end];
    let eaw = head.chars().filter(|&c| in_table(c, EAW)).count();
    if eaw == 0 {
        return head;
    }
    let chars: Vec<(usize, char)> = head.char_indices().collect();
    if eaw == w {
        // すべて全角なら文字数を半分に（最低 1）
        let n = (w / 2).max(1);
        return match chars.get(n) {
            Some(&(i, _)) => &head[..i],
            None => head,
        };
    }
    let cnt = chars.len().min(w);
    let mut remaining = w as i64;
    let mut len = 0;
    while len < cnt && remaining > 0 {
        remaining -= if in_table(chars[len].1, EAW) { 2 } else { 1 };
        len += 1;
    }
    if remaining < 0 && len > 1 {
        len -= 1;
    }
    match chars.get(len) {
        Some(&(i, _)) => &head[..i],
        None => head,
    }
}

/// 文字の境目で幅 w ごとに折り返す。
fn wrap(line: &[u8], w: usize) -> Vec<Vec<u8>> {
    let Ok(s) = std::str::from_utf8(line) else {
        return line.chunks(w.max(1)).map(|c| c.to_vec()).collect();
    };
    if width(line) <= w {
        return vec![line.to_vec()];
    }
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let head = take_width(rest, w);
        if head.is_empty() {
            break;
        }
        out.push(head.as_bytes().to_vec());
        rest = &rest[head.len()..];
    }
    out
}

// ---------------------------------------------------------------- YAML（Spyc）

/// Spyc の _dumpNode に渡る値。
enum Node {
    /// 子を持つ配列の見出し（Spyc の REMPTY）
    Parent,
    /// 空の配列
    Empty,
    Scalar(Value),
}

/// Spyc::YAMLDump($v, 2, 0)。インデントは 2、折り返しなし。
pub fn yaml_dump(v: &Value) -> Vec<u8> {
    let mut out = b"---\n".to_vec();
    let skip = matches!(v, Value::Null) || matches!(v, Value::Str(s) if s.is_empty());
    let arr = as_array(v);
    if !skip && !arr.is_empty() {
        yamlize_array(&arr, 0, &mut out);
    }
    out
}

/// PHP の (array) キャスト。スカラーは [値]、オブジェクトはプロパティ（名前は内部表現のまま）。
fn as_array(v: &Value) -> Vec<(Key, Value)> {
    match v {
        Value::Array(items) | Value::Object { props: items, .. } => items.clone(),
        Value::Null => Vec::new(),
        Value::Custom { .. } => Vec::new(),
        Value::Enum(name) => {
            let case = name
                .splitn(2, |&c| c == b':')
                .nth(1)
                .unwrap_or(b"")
                .to_vec();
            vec![(Key::Str(b"name".to_vec()), Value::Str(case))]
        }
        other => vec![(Key::Int(0), other.clone())],
    }
}

fn is_list(items: &[(Key, Value)]) -> bool {
    items
        .iter()
        .enumerate()
        .all(|(i, (k, _))| *k == Key::Int(i as i64))
}

fn yamlize_array(items: &[(Key, Value)], indent: usize, out: &mut Vec<u8>) {
    let seq = is_list(items);
    for (k, v) in items {
        match v {
            Value::Array(_) | Value::Object { .. } | Value::Custom { .. } | Value::Enum(_) => {
                let children = as_array(v);
                if children.is_empty() {
                    dump_node(k, Node::Empty, indent, seq, out);
                } else {
                    dump_node(k, Node::Parent, indent, seq, out);
                    yamlize_array(&children, indent + 2, out);
                }
            }
            other => dump_node(k, Node::Scalar(other.clone()), indent, seq, out),
        }
    }
}

fn contains(h: &[u8], n: &[u8]) -> bool {
    h.windows(n.len()).any(|w| w == n)
}

/// PHP の trim が取る文字
fn is_trim(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b)
}

fn trim(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|&c| !is_trim(c)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&c| !is_trim(c))
        .map_or(start, |i| i + 1);
    &s[start..end.max(start)]
}

/// Spyc の _doLiteralBlock
fn literal_block(v: &[u8], indent: usize) -> Vec<u8> {
    if v == b"\n" {
        return b"\\n".to_vec();
    }
    if !v.contains(&b'\n') && !v.contains(&b'\'') {
        return [b"'", v, b"'"].concat();
    }
    if !v.contains(&b'\n') && !v.contains(&b'"') {
        return [b"\"", v, b"\""].concat();
    }
    let mut lines: Vec<&[u8]> = v.split(|&c| c == b'\n').collect();
    let mut out = b"|".to_vec();
    if matches!(lines[0], b"|" | b"|-" | b">") {
        out = lines[0].to_vec();
        lines.remove(0);
    }
    let spaces = vec![b' '; indent + 2];
    for line in lines {
        let mut line = trim(line);
        let quoted = |q: u8| !line.is_empty() && line[0] == q && line[line.len() - 1] == q;
        if quoted(b'"') || quoted(b'\'') {
            // PHP の substr($line, 1, -1)。1 文字だけのときは空になる
            line = if line.len() >= 2 {
                &line[1..line.len() - 1]
            } else {
                b""
            };
        }
        out.push(b'\n');
        out.extend_from_slice(&spaces);
        out.extend_from_slice(line);
    }
    out
}

/// Spyc が true / false / null と読んでしまう語（ucfirst・大文字・小文字）
fn is_translation_word(s: &[u8]) -> bool {
    [
        "true", "on", "yes", "y", "false", "off", "no", "n", "null", "~",
    ]
    .iter()
    .any(|w| {
        let lower = w.as_bytes().to_vec();
        let upper = w.to_ascii_uppercase().into_bytes();
        let mut first = lower.clone();
        first[0] = first[0].to_ascii_uppercase();
        s == lower || s == upper || s == first
    })
}

fn dump_node(key: &Key, node: Node, indent: usize, seq: bool, out: &mut Vec<u8>) {
    // None は PHP の null（"key:" のように値なしで出る）
    let value: Option<Vec<u8>> = match node {
        Node::Parent => None,
        Node::Empty => Some(b"[ ]".to_vec()),
        Node::Scalar(Value::Null) => Some(b"null".to_vec()),
        Node::Scalar(Value::Bool(b)) => Some(if b {
            b"true".to_vec()
        } else {
            b"false".to_vec()
        }),
        Node::Scalar(Value::Str(s)) => {
            let special = [
                &b"\n"[..],
                b": ",
                b"- ",
                b"*",
                b"#",
                b"<",
                b">",
                b"%",
                b"  ",
                b"[",
                b"]",
                b"{",
                b"}",
                b"&",
                b"'",
            ]
            .iter()
            .any(|n| contains(&s, n))
                || s.first() == Some(&b'!')
                || s.last() == Some(&b':');
            let mut v = if special {
                literal_block(&s, indent)
            } else if output::php_numeric(&s).is_some() {
                [b"\"", s.as_slice(), b"\""].concat()
            } else {
                s
            };
            if v.is_empty() {
                v = b"\"\"".to_vec();
            }
            if is_translation_word(&v) {
                v = literal_block(&v, indent);
            }
            if trim(&v) != v.as_slice() {
                v = literal_block(&v, indent);
            }
            Some(v)
        }
        // 数値はそのまま文字列にする（小数は PHP の echo と同じ）
        Node::Scalar(other) => Some(output::plaintext(&other)),
    };
    let spaces = vec![b' '; indent];
    let mut line = spaces;
    if seq {
        line.extend_from_slice(b"- ");
        line.extend_from_slice(value.as_deref().unwrap_or(b""));
    } else {
        let k = match key {
            Key::Int(i) => i.to_string().into_bytes(),
            Key::Str(s) => s.clone(),
        };
        if k.contains(&b':') || k.contains(&b'#') {
            line.push(b'"');
            line.extend_from_slice(&k);
            line.push(b'"');
        } else {
            line.extend_from_slice(&k);
        }
        line.extend_from_slice(b": ");
        line.extend_from_slice(value.as_deref().unwrap_or(b""));
        // PHP の rtrim
        while line.last().is_some_and(|&c| is_trim(c)) {
            line.pop();
        }
    }
    line.push(b'\n');
    out.extend_from_slice(&line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(rows: &[&[&str]]) -> Vec<Vec<Vec<u8>>> {
        rows.iter()
            .map(|r| r.iter().map(|c| c.as_bytes().to_vec()).collect())
            .collect()
    }

    fn table(headers: &[&str], rows: &[&[&str]], piped: bool, columns: usize) -> String {
        let headers: Vec<Vec<u8>> = headers.iter().map(|h| h.as_bytes().to_vec()).collect();
        let mut out = Vec::new();
        write_table(&mut out, &headers, &b(rows), piped, || columns).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn widths() {
        assert_eq!(width(b"abc"), 3);
        assert_eq!(width("日本語".as_bytes()), 6);
        assert_eq!(width("e\u{301}".as_bytes()), 1);
    }

    #[test]
    fn ascii_basic_and_empty() {
        assert_eq!(
            table(
                &["option_name", "option_value"],
                &[&["blogname", "日本語"]],
                false,
                80
            ),
            "+-------------+--------------+\n\
             | option_name | option_value |\n\
             +-------------+--------------+\n\
             | blogname    | 日本語       |\n\
             +-------------+--------------+\n"
        );
        assert_eq!(table(&["a"], &[], false, 80), "+---+\n| a |\n+---+\n");
    }

    #[test]
    fn tabular_splits_newlines() {
        assert_eq!(
            table(&["a", "b"], &[&["x\ny", "z\tw"]], true, 80),
            "a\tb\nx\tz    w\ny\t\n"
        );
    }

    #[test]
    fn csv_like_fputcsv() {
        let mut out = Vec::new();
        write_csv(
            &mut out,
            &[b"a".to_vec(), b"b".to_vec()],
            &b(&[&["has space", "say \"hi\""], &["=SUM(1)", "back\\\"slash"]]),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "a,b\n\"has space\",\"say \"\"hi\"\"\"\n'=SUM(1),\"back\\\"slash\"\n"
        );
    }

    fn yaml(v: Value) -> String {
        String::from_utf8(yaml_dump(&v)).unwrap()
    }
    fn s(v: &str) -> Value {
        Value::Str(v.as_bytes().to_vec())
    }
    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Array(
            pairs
                .iter()
                .map(|(k, v)| (Key::Str(k.as_bytes().to_vec()), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn yaml_items() {
        let items = Value::Array(vec![
            (
                Key::Int(0),
                map(&[
                    ("option_name", s("siteurl")),
                    ("option_value", s("http://example.com")),
                ]),
            ),
            (
                Key::Int(1),
                map(&[("option_name", s("num")), ("option_value", s("10"))]),
            ),
        ]);
        assert_eq!(
            yaml(items),
            "---\n- \n  option_name: siteurl\n  option_value: http://example.com\n- \n  option_name: num\n  option_value: \"10\"\n"
        );
    }

    #[test]
    fn yaml_quoting_rules() {
        let v = map(&[
            ("a", s("yes")),
            ("b", s("")),
            ("c", s("x: y")),
            ("d", s("it's")),
            ("e", s(" x")),
            ("f", s("l1\nl2")),
            ("g", Value::Array(vec![])),
            ("h", Value::Bool(true)),
            ("i", Value::Null),
            ("j:k", s("v")),
            ("l", Value::Float(0.1 + 0.2)),
        ]);
        assert_eq!(
            yaml(v),
            "---\na: 'yes'\nb: \"\"\nc: 'x: y'\nd: \"it's\"\ne: ' x'\nf: |\n  l1\n  l2\ng: [ ]\nh: true\ni: null\n\"j:k\": v\nl: 0.3\n"
        );
    }

    #[test]
    fn yaml_scalar_and_empty() {
        assert_eq!(yaml(s("x")), "---\n- x\n");
        assert_eq!(yaml(s("")), "---\n");
        assert_eq!(yaml(Value::Null), "---\n");
    }
}
