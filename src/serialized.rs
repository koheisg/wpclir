//! PHP の serialize() 形式を PHP なしで読む（unserialize の自前実装）。
//!
//! - 文字列は PHP と同じくバイト列として扱う（`s:` の長さはバイト数）。
//! - 配列・オブジェクトのキー順はそのまま保つ。
//! - 壊れたデータは `Err` を返す。呼び出し側はその値に手を付けずに元の文字列のまま扱う。
//! - `serialize` で PHP の serialize() と同じバイト列に書き戻せる。
//! - 二重シリアライズは 1 段だけほどく（PHP の unserialize と同じ）。中の文字列を
//!   さらにほどくかどうかは呼び出し側が決める（search-replace では再帰的にほどく）。

use std::collections::HashMap;
use std::fmt;

/// PHP の値。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// バイト列。UTF-8 とは限らない。
    Str(Vec<u8>),
    Array(Vec<(Key, Value)>),
    Object {
        class: Vec<u8>,
        /// protected / private のプロパティ名は PHP の内部表現（"\0*\0name" など）のまま持つ。
        props: Vec<(Key, Value)>,
    },
    /// `C:` 形式（Serializable を実装したクラス）。中身はクラス独自の形式なのでそのまま持つ。
    Custom {
        class: Vec<u8>,
        data: Vec<u8>,
    },
    /// `E:` 形式（PHP 8.1 の enum）。"Suit:Hearts" のような文字列。
    Enum(Vec<u8>),
    /// `r:n;`（オブジェクトの参照）と `R:n;`（変数の参照）。番号は PHP と同じく 1 始まり。
    Ref {
        kind: RefKind,
        index: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// `r:` オブジェクトの参照
    Object,
    /// `R:` 変数の参照
    Variable,
}

/// 配列のキー。PHP と同じく、整数として読める文字列キー（"1" など）は整数キーになる。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Int(i64),
    Str(Vec<u8>),
}

/// 壊れたデータを読んだときのエラー。`pos` は読めなかったバイト位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub pos: usize,
    pub msg: &'static str,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "シリアライズ値を読めません（{} バイト目）: {}",
            self.pos, self.msg
        )
    }
}

impl std::error::Error for Error {}

/// 入れ子の上限。PHP の既定（4096）よりずっと浅くして、再帰でスタックを使い切らないようにする
/// （WordPress のデータはせいぜい十数段）。これより深い値は壊れたデータと同じ扱い（手を付けない）になる。
const MAX_DEPTH: usize = 128;

/// シリアライズされたバイト列を読む。末尾に余分なデータがあれば壊れているとみなす
/// （書き換え時に余分な部分を失わないよう、PHP より厳しくしている）。
pub fn unserialize(input: &[u8]) -> Result<Value, Error> {
    let mut p = Parser {
        buf: input,
        pos: 0,
        slots: 0,
    };
    let v = p.value(0)?;
    if p.pos != input.len() {
        return Err(p.err("値のあとに余分なデータがあります"));
    }
    Ok(v)
}

/// PHP の trim() が取り除く文字（空白、タブ、改行、CR、NUL、垂直タブ）で前後を削る。
pub fn php_trim(s: &[u8]) -> &[u8] {
    let is_ws = |c: &u8| matches!(*c, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b);
    let start = s.iter().position(|c| !is_ws(c)).unwrap_or(s.len());
    let end = s.iter().rposition(|c| !is_ws(c)).map_or(start, |i| i + 1);
    &s[start..end]
}

/// WordPress の is_serialized() をそのまま移したもの。`strict` が false なら、
/// 末尾が ; や } でなくてもよい（maybe_serialize が使う）。
pub fn is_serialized(data: &[u8], strict: bool) -> bool {
    is_serialized_as(data, strict, Flavor::LATEST)
}

/// WordPress のバージョンによる is_serialized() の違い
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Flavor {
    /// 数の形に "+" を許す（WordPress 5.3 から）
    pub plus: bool,
    /// E:（enum）を認める（WordPress 6.1 から）
    pub enum_token: bool,
    /// maybe_unserialize で前後の空白を削ってから unserialize する（WordPress 5.5 から）
    pub trim: bool,
}

impl Flavor {
    pub const LATEST: Flavor = Flavor {
        plus: true,
        enum_token: true,
        trim: true,
    };
}

/// 指定したバージョンの is_serialized()
pub fn is_serialized_as(data: &[u8], strict: bool, flavor: Flavor) -> bool {
    let data = php_trim(data);
    if data == b"N;" {
        return true;
    }
    if data.len() < 4 || data[1] != b':' {
        return false;
    }
    if strict {
        let last = data[data.len() - 1];
        if last != b';' && last != b'}' {
            return false;
        }
    } else {
        let semicolon = data.iter().position(|&c| c == b';');
        let brace = data.iter().position(|&c| c == b'}');
        if semicolon.is_none() && brace.is_none() {
            return false;
        }
        if semicolon.is_some_and(|p| p < 3) || brace.is_some_and(|p| p < 4) {
            return false;
        }
    }
    // "^{token}:[0-9]+:" と "^{token}:[0-9.E+-]+;" の判定
    let digits_then = |allowed: &dyn Fn(u8) -> bool, end: u8| -> bool {
        let rest = &data[2..];
        let n = rest.iter().take_while(|&&c| allowed(c)).count();
        n > 0 && rest.get(n) == Some(&end)
    };
    match data[0] {
        b's' | b'a' | b'O' => {
            if data[0] == b's' {
                if strict {
                    if data[data.len() - 2] != b'"' {
                        return false;
                    }
                } else if !data.contains(&b'"') {
                    return false;
                }
            }
            digits_then(&|c| c.is_ascii_digit(), b':')
        }
        b'E' if flavor.enum_token => digits_then(&|c| c.is_ascii_digit(), b':'),
        b'b' | b'i' | b'd' => {
            let num =
                |c: u8| c.is_ascii_digit() || b".E-".contains(&c) || (flavor.plus && c == b'+');
            let ok = digits_then(&num, b';');
            if !ok {
                return false;
            }
            if strict {
                // 最初の ; で終わっていること（正規表現の $ は末尾の改行 1 つも許す）
                let n = data[2..].iter().take_while(|&&c| num(c)).count();
                let end = 2 + n + 1;
                end == data.len()
            } else {
                true
            }
        }
        _ => false,
    }
}

/// WordPress の is_serialized()（strict）と同じ判定。
pub fn looks_serialized(input: &[u8]) -> bool {
    is_serialized(input, true)
}

/// PHP の serialize() と同じバイト列を返す。unserialize した値をそのまま渡せば、
/// PHP が書いたデータと同じバイト列に戻る（参照の番号も、構造を変えなければそのまま使える）。
pub fn serialize(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_value(v, &mut out);
    out
}

fn write_sized(s: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(s.len().to_string().as_bytes());
    out.extend_from_slice(b":\"");
    out.extend_from_slice(s);
    out.push(b'"');
}

fn write_entries(items: &[(Key, Value)], out: &mut Vec<u8>) {
    out.extend_from_slice(items.len().to_string().as_bytes());
    out.extend_from_slice(b":{");
    for (k, v) in items {
        match k {
            Key::Int(i) => {
                out.extend_from_slice(b"i:");
                out.extend_from_slice(i.to_string().as_bytes());
                out.push(b';');
            }
            Key::Str(s) => {
                out.extend_from_slice(b"s:");
                write_sized(s, out);
                out.push(b';');
            }
        }
        write_value(v, out);
    }
    out.push(b'}');
}

fn write_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.extend_from_slice(b"N;"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"b:1;" } else { b"b:0;" }),
        Value::Int(i) => {
            out.extend_from_slice(b"i:");
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b';');
        }
        Value::Float(f) => {
            out.extend_from_slice(b"d:");
            out.extend_from_slice(crate::output::serialize_float(*f).as_bytes());
            out.push(b';');
        }
        Value::Str(s) => {
            out.extend_from_slice(b"s:");
            write_sized(s, out);
            out.push(b';');
        }
        Value::Array(items) => {
            out.extend_from_slice(b"a:");
            write_entries(items, out);
        }
        Value::Object { class, props } => {
            out.extend_from_slice(b"O:");
            write_sized(class, out);
            out.push(b':');
            write_entries(props, out);
        }
        Value::Custom { class, data } => {
            out.extend_from_slice(b"C:");
            write_sized(class, out);
            out.push(b':');
            out.extend_from_slice(data.len().to_string().as_bytes());
            out.extend_from_slice(b":{");
            out.extend_from_slice(data);
            out.push(b'}');
        }
        Value::Enum(name) => {
            out.extend_from_slice(b"E:");
            write_sized(name, out);
            out.push(b';');
        }
        Value::Ref { kind, index } => {
            out.extend_from_slice(match kind {
                RefKind::Object => b"r:",
                RefKind::Variable => b"R:",
            });
            out.extend_from_slice(index.to_string().as_bytes());
            out.push(b';');
        }
    }
}

/// WordPress の maybe_unserialize() に相当する。シリアライズされていない値と、
/// シリアライズされているように見えても壊れている値は、元の文字列のまま返す
/// （WordPress は壊れた値を false にするが、ここではデータを失わないようにする）。
pub fn maybe_unserialize(input: &[u8]) -> Value {
    if looks_serialized(input)
        && let Ok(v) = unserialize(php_trim(input))
    {
        return v;
    }
    Value::Str(input.to_vec())
}

/// WordPress の maybe_unserialize() と同じ。壊れた値は PHP の unserialize と同じく false になる。
/// get_option など、WordPress と同じ判断をしたいところで使う。
/// PHP の unserialize は値のあとに余分なデータがあっても、読めた値を返す（PHP 8.3 からは警告つき）。
pub fn maybe_unserialize_wp(input: &[u8], flavor: Flavor) -> Value {
    if is_serialized_as(input, true, flavor) {
        let data = if flavor.trim { php_trim(input) } else { input };
        return unserialize_prefix(data)
            .map(|v| resolve_refs(&v).0)
            .unwrap_or(Value::Bool(false));
    }
    Value::Str(input.to_vec())
}

/// 先頭の値だけを読む（後ろに余分なデータがあってもよい）。
pub fn unserialize_prefix(input: &[u8]) -> Result<Value, Error> {
    let mut p = Parser {
        buf: input,
        pos: 0,
        slots: 0,
    };
    p.value(0)
}

/// 表示用に `r:` / `R:` を参照先の値で置き換えた木を返す。
/// 自分自身を含む循環参照は、PHP の var_export と同じく NULL にする。
/// 循環があったかどうかも返す（PHP の json_encode は循環があると失敗するため）。
pub fn resolve_refs(v: &Value) -> (Value, bool) {
    let mut slots = Vec::new();
    collect_slots(v, &mut slots);
    let mut counter = 0;
    let mut cyclic = false;
    let resolved = resolve(v, &slots, &mut counter, &mut Vec::new(), &mut cyclic);
    (resolved, cyclic)
}

/// パーサと同じ順番（キー以外の値を前から順に、参照は数えない）で値を並べる。
fn collect_slots<'a>(v: &'a Value, slots: &mut Vec<&'a Value>) {
    if matches!(v, Value::Ref { .. }) {
        return;
    }
    slots.push(v);
    if let Value::Array(items) | Value::Object { props: items, .. } = v {
        for (_, child) in items {
            collect_slots(child, slots);
        }
    }
}

fn resolve(
    v: &Value,
    slots: &[&Value],
    counter: &mut usize,
    open: &mut Vec<usize>,
    cyclic: &mut bool,
) -> Value {
    match v {
        Value::Ref { index, .. } => {
            // 展開中の値（祖先）を指していたら循環。展開の連鎖が深すぎる場合も打ち切る。
            if open.contains(index) || open.len() > MAX_DEPTH {
                *cyclic = true;
                return Value::Null;
            }
            let Some(target) = slots.get(index - 1) else {
                return Value::Null;
            };
            // 参照先の部分木は番号が連続しているので、参照先の番号から数え直す
            let mut c = index - 1;
            resolve(target, slots, &mut c, open, cyclic)
        }
        Value::Array(items) | Value::Object { props: items, .. } => {
            *counter += 1;
            open.push(*counter);
            let resolved = items
                .iter()
                .map(|(k, child)| (k.clone(), resolve(child, slots, counter, open, cyclic)))
                .collect();
            open.pop();
            match v {
                Value::Object { class, .. } => Value::Object {
                    class: class.clone(),
                    props: resolved,
                },
                _ => Value::Array(resolved),
            }
        }
        _ => {
            *counter += 1;
            v.clone()
        }
    }
}

struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
    /// r: / R: が指す番号を数えるためのカウンタ（キー以外の値ごとに 1 増える）
    slots: usize,
}

impl Parser<'_> {
    fn err(&self, msg: &'static str) -> Error {
        Error { pos: self.pos, msg }
    }

    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn expect(&mut self, b: u8) -> Result<(), Error> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err(match b {
                b':' => "':' がありません",
                b';' => "';' がありません",
                b'"' => "'\"' がありません",
                b'{' => "'{' がありません",
                b'}' => "'}' がありません",
                _ => "想定外の文字です",
            }))
        }
    }

    /// 終端文字 `end` までを取り出す（終端は読み飛ばす）。
    fn until(&mut self, end: u8) -> Result<&[u8], Error> {
        let start = self.pos;
        let len = self.buf[start..]
            .iter()
            .position(|&c| c == end)
            .ok_or_else(|| self.err("区切り文字が見つかりません"))?;
        self.pos = start + len + 1;
        Ok(&self.buf[start..start + len])
    }

    fn int_until(&mut self, end: u8) -> Result<i64, Error> {
        let start = self.pos;
        let raw = self.until(end)?;
        parse_int(raw).ok_or(Error {
            pos: start,
            msg: "整数として読めません",
        })
    }

    fn len_until(&mut self, end: u8) -> Result<usize, Error> {
        let start = self.pos;
        let raw = self.until(end)?;
        if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
            return Err(Error {
                pos: start,
                msg: "長さとして読めません",
            });
        }
        std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Error {
                pos: start,
                msg: "長さとして読めません",
            })
    }

    /// `len:"..."` の形のバイト列を読む（長さはバイト数）。
    fn sized_bytes(&mut self) -> Result<Vec<u8>, Error> {
        let len = self.len_until(b':')?;
        self.expect(b'"')?;
        let end = self.pos.checked_add(len).filter(|&e| e <= self.buf.len());
        let Some(end) = end else {
            return Err(self.err("文字列の長さがデータより長いです"));
        };
        let bytes = self.buf[self.pos..end].to_vec();
        self.pos = end;
        self.expect(b'"')?;
        Ok(bytes)
    }

    fn value(&mut self, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(self.err("入れ子が深すぎます"));
        }
        let tag = self
            .peek()
            .ok_or_else(|| self.err("データが途中で終わっています"))?;
        self.pos += 1;

        // 参照は番号を消費しない。それ以外は値ごとに番号が 1 つ進む。
        if tag != b'r' && tag != b'R' {
            self.slots += 1;
        }

        match tag {
            b'N' => {
                self.expect(b';')?;
                Ok(Value::Null)
            }
            b'b' => {
                self.expect(b':')?;
                match self.until(b';')? {
                    b"0" => Ok(Value::Bool(false)),
                    b"1" => Ok(Value::Bool(true)),
                    _ => Err(self.err("真偽値は 0 か 1 です")),
                }
            }
            b'i' => {
                self.expect(b':')?;
                Ok(Value::Int(self.int_until(b';')?))
            }
            b'd' => {
                self.expect(b':')?;
                let start = self.pos;
                let raw = self.until(b';')?;
                parse_float(raw).map(Value::Float).ok_or(Error {
                    pos: start,
                    msg: "浮動小数点数として読めません",
                })
            }
            b's' => {
                self.expect(b':')?;
                let s = self.sized_bytes()?;
                self.expect(b';')?;
                Ok(Value::Str(s))
            }
            b'a' => {
                self.expect(b':')?;
                let n = self.len_until(b':')?;
                self.expect(b'{')?;
                let items = self.entries(n, depth)?;
                self.expect(b'}')?;
                Ok(Value::Array(items))
            }
            b'O' => {
                self.expect(b':')?;
                let class = self.sized_bytes()?;
                self.expect(b':')?;
                let n = self.len_until(b':')?;
                self.expect(b'{')?;
                let props = self.entries(n, depth)?;
                self.expect(b'}')?;
                Ok(Value::Object { class, props })
            }
            b'C' => {
                self.expect(b':')?;
                let class = self.sized_bytes()?;
                self.expect(b':')?;
                let len = self.len_until(b':')?;
                self.expect(b'{')?;
                let end = self.pos.checked_add(len).filter(|&e| e <= self.buf.len());
                let Some(end) = end else {
                    return Err(self.err("データの長さが足りません"));
                };
                let data = self.buf[self.pos..end].to_vec();
                self.pos = end;
                self.expect(b'}')?;
                Ok(Value::Custom { class, data })
            }
            b'E' => {
                self.expect(b':')?;
                let s = self.sized_bytes()?;
                self.expect(b';')?;
                if !s.contains(&b':') {
                    return Err(self.err("enum の値は Class:Case の形です"));
                }
                Ok(Value::Enum(s))
            }
            b'r' | b'R' => {
                self.expect(b':')?;
                let start = self.pos;
                let n = self.len_until(b';')?;
                // まだ出てきていない値は指せない
                if n == 0 || n > self.slots {
                    return Err(Error {
                        pos: start,
                        msg: "参照先がありません",
                    });
                }
                let kind = if tag == b'r' {
                    RefKind::Object
                } else {
                    RefKind::Variable
                };
                Ok(Value::Ref { kind, index: n })
            }
            _ => {
                self.pos -= 1;
                Err(self.err("知らない型です"))
            }
        }
    }

    /// 配列・オブジェクトの中身（キーと値の組を n 個）を読む。
    /// 同じキーが二度出てきたら、PHP と同じく最初の位置のまま値を上書きする。
    fn entries(&mut self, n: usize, depth: usize) -> Result<Vec<(Key, Value)>, Error> {
        // 壊れた件数で巨大な領域を確保しないよう、残りバイト数で上限をかける（1 組は最低 4 バイト）
        let cap = n.min((self.buf.len() - self.pos) / 4);
        let mut items: Vec<(Key, Value)> = Vec::with_capacity(cap);
        let mut index: HashMap<Key, usize> = HashMap::with_capacity(cap);
        for _ in 0..n {
            let key = self.key()?;
            let value = self.value(depth + 1)?;
            match index.get(&key) {
                Some(&i) => items[i].1 = value,
                None => {
                    index.insert(key.clone(), items.len());
                    items.push((key, value));
                }
            }
        }
        Ok(items)
    }

    fn key(&mut self) -> Result<Key, Error> {
        let start = self.pos;
        match self.peek() {
            Some(b'i') => {
                self.pos += 1;
                self.expect(b':')?;
                Ok(Key::Int(self.int_until(b';')?))
            }
            Some(b's') => {
                self.pos += 1;
                self.expect(b':')?;
                let s = self.sized_bytes()?;
                self.expect(b';')?;
                Ok(match numeric_key(&s) {
                    Some(i) => Key::Int(i),
                    None => Key::Str(s),
                })
            }
            _ => Err(Error {
                pos: start,
                msg: "キーは整数か文字列です",
            }),
        }
    }
}

/// PHP の i: に書ける整数（先頭の + と - を許す）。範囲外は壊れたデータとして扱う。
fn parse_int(raw: &[u8]) -> Option<i64> {
    let digits = raw
        .strip_prefix(b"-")
        .or_else(|| raw.strip_prefix(b"+"))
        .unwrap_or(raw);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw)
        .ok()?
        .trim_start_matches('+')
        .parse()
        .ok()
}

fn parse_float(raw: &[u8]) -> Option<f64> {
    match raw {
        b"INF" => return Some(f64::INFINITY),
        b"-INF" => return Some(f64::NEG_INFINITY),
        b"NAN" => return Some(f64::NAN),
        _ => {}
    }
    // Rust の parse は "inf" や "nan" も受け付けるので、数字と記号だけに絞る
    if raw.is_empty()
        || !raw
            .iter()
            .all(|c| c.is_ascii_digit() || b"+-.eE".contains(c))
    {
        return None;
    }
    std::str::from_utf8(raw).ok()?.parse().ok()
}

/// PHP が配列キーで整数に変換する文字列（"0"、"-5"、"42" など。"05" や "-0" は文字列のまま）。
pub fn numeric_key(s: &[u8]) -> Option<i64> {
    let digits = s.strip_prefix(b"-").unwrap_or(s);
    let ok = match digits {
        [] => false,
        [b'0'] => digits.len() == s.len(),
        [first, rest @ ..] => (b'1'..=b'9').contains(first) && rest.iter().all(u8::is_ascii_digit),
    };
    if !ok {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_serialized_by_version() {
        let old = Flavor {
            plus: false,
            enum_token: false,
            trim: false,
        };
        assert!(is_serialized(b"i:+5;", true));
        assert!(!is_serialized_as(b"i:+5;", true, old));
        assert!(is_serialized(b"E:7:\"Foo:Bar\";", true));
        assert!(!is_serialized_as(b"E:7:\"Foo:Bar\";", true, old));
        // trim なし（5.5 より前）は前に空白があると unserialize が失敗して false
        assert_eq!(maybe_unserialize_wp(b" i:5;", old), Value::Bool(false));
        assert_eq!(
            maybe_unserialize_wp(b" i:5;", Flavor::LATEST),
            Value::Int(5)
        );
        // 後ろに余分なデータがあっても読めた値を返す（PHP の unserialize と同じ）
        assert_eq!(
            maybe_unserialize_wp(b"a:0:{}i:6;", Flavor::LATEST),
            Value::Array(vec![])
        );
    }

    fn s(v: &str) -> Value {
        Value::Str(v.as_bytes().to_vec())
    }
    fn ks(v: &str) -> Key {
        Key::Str(v.as_bytes().to_vec())
    }

    #[test]
    fn scalars() {
        assert_eq!(unserialize(b"N;"), Ok(Value::Null));
        assert_eq!(unserialize(b"b:1;"), Ok(Value::Bool(true)));
        assert_eq!(unserialize(b"b:0;"), Ok(Value::Bool(false)));
        assert_eq!(unserialize(b"i:-42;"), Ok(Value::Int(-42)));
        assert_eq!(unserialize(b"d:0.5;"), Ok(Value::Float(0.5)));
        assert_eq!(unserialize(b"d:1.0E+25;"), Ok(Value::Float(1.0e25)));
        assert_eq!(unserialize(b"d:-INF;"), Ok(Value::Float(f64::NEG_INFINITY)));
        assert!(matches!(unserialize(b"d:NAN;"), Ok(Value::Float(f)) if f.is_nan()));
        assert_eq!(unserialize(b"s:5:\"hello\";"), Ok(s("hello")));
        assert_eq!(unserialize(b"s:0:\"\";"), Ok(s("")));
    }

    #[test]
    fn string_length_is_bytes() {
        // 「日本語」は UTF-8 で 9 バイト
        assert_eq!(unserialize("s:9:\"日本語\";".as_bytes()), Ok(s("日本語")));
        // 文字数（3）で書かれていたら壊れている
        assert!(unserialize("s:3:\"日本語\";".as_bytes()).is_err());
        // 中に " や ; があっても長さで読む
        assert_eq!(unserialize(b"s:4:\"a\";b\";"), Ok(s("a\";b")));
    }

    #[test]
    fn active_plugins() {
        let raw = b"a:2:{i:0;s:19:\"akismet/akismet.php\";i:1;s:9:\"hello.php\";}";
        assert_eq!(
            unserialize(raw),
            Ok(Value::Array(vec![
                (Key::Int(0), s("akismet/akismet.php")),
                (Key::Int(1), s("hello.php")),
            ]))
        );
    }

    #[test]
    fn nested_arrays_keep_order() {
        let raw = b"a:2:{s:1:\"z\";a:1:{s:3:\"url\";s:3:\"x/y\";}s:1:\"a\";b:0;}";
        assert_eq!(
            unserialize(raw),
            Ok(Value::Array(vec![
                (ks("z"), Value::Array(vec![(ks("url"), s("x/y"))])),
                (ks("a"), Value::Bool(false)),
            ]))
        );
    }

    #[test]
    fn numeric_string_keys_become_ints() {
        let raw = b"a:3:{s:1:\"5\";i:1;s:2:\"05\";i:2;s:2:\"-0\";i:3;}";
        let Ok(Value::Array(items)) = unserialize(raw) else {
            panic!()
        };
        let keys: Vec<_> = items.into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec![Key::Int(5), ks("05"), ks("-0")]);
    }

    #[test]
    fn duplicate_keys_overwrite_in_place() {
        let raw = b"a:3:{i:0;s:1:\"a\";i:1;s:1:\"b\";i:0;s:1:\"c\";}";
        assert_eq!(
            unserialize(raw),
            Ok(Value::Array(vec![
                (Key::Int(0), s("c")),
                (Key::Int(1), s("b"))
            ]))
        );
    }

    #[test]
    fn double_serialized_unwraps_one_level() {
        // serialize(serialize(['a'])) — 1 回目は内側のシリアライズ文字列が返る
        let inner = b"a:1:{i:0;s:1:\"a\";}";
        let outer = format!(
            "s:{}:\"{}\";",
            inner.len(),
            std::str::from_utf8(inner).unwrap()
        );
        let Ok(Value::Str(got)) = unserialize(outer.as_bytes()) else {
            panic!()
        };
        assert_eq!(got, inner);
        assert_eq!(
            unserialize(&got),
            Ok(Value::Array(vec![(Key::Int(0), s("a"))]))
        );
    }

    #[test]
    fn objects_and_private_props() {
        let raw = b"O:3:\"Foo\":2:{s:3:\"pub\";i:1;s:6:\"\0*\0pro\";N;}";
        assert_eq!(
            unserialize(raw),
            Ok(Value::Object {
                class: b"Foo".to_vec(),
                props: vec![(ks("pub"), Value::Int(1)), (ks("\0*\0pro"), Value::Null)],
            })
        );
    }

    #[test]
    fn custom_enum_and_refs() {
        assert_eq!(
            unserialize(b"C:11:\"ArrayObject\":4:{x:i0}"),
            Ok(Value::Custom {
                class: b"ArrayObject".to_vec(),
                data: b"x:i0".to_vec()
            })
        );
        assert_eq!(
            unserialize(b"E:11:\"Suit:Hearts\";"),
            Ok(Value::Enum(b"Suit:Hearts".to_vec()))
        );
        // $a = [1]; $a[] = &$a[0]; の形
        assert_eq!(
            unserialize(b"a:2:{i:0;i:1;i:1;R:2;}"),
            Ok(Value::Array(vec![
                (Key::Int(0), Value::Int(1)),
                (
                    Key::Int(1),
                    Value::Ref {
                        kind: RefKind::Variable,
                        index: 2
                    }
                ),
            ]))
        );
        // まだ無い番号は指せない
        assert!(unserialize(b"a:1:{i:0;R:5;}").is_err());
    }

    #[test]
    fn broken_data_is_error() {
        for raw in [
            &b""[..],
            b"x",
            b"s:5:\"abc\";",            // 長さが合わない
            b"s:3:\"abc\"",             // ; がない
            b"a:2:{i:0;i:1;}",          // 件数が足りない
            b"a:1:{i:0;i:1;",           // } がない
            b"a:1:{d:0.5;i:1;}",        // キーに使えない型
            b"i:99999999999999999999;", // 範囲外
            b"i:1;junk",                // 余分なデータ
            b"b:2;",
            b"d:inf;",
            b"s:-1:\"\";",
        ] {
            assert!(
                unserialize(raw).is_err(),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn huge_count_does_not_allocate() {
        assert!(unserialize(b"a:99999999999:{}").is_err());
    }

    #[test]
    fn too_deep_is_error() {
        let depth = MAX_DEPTH + 10;
        let raw = "a:1:{i:0;".repeat(depth) + "N;" + &"}".repeat(depth);
        assert!(unserialize(raw.as_bytes()).is_err());
    }

    #[test]
    fn looks_serialized_like_wordpress() {
        assert!(looks_serialized(b"a:0:{}"));
        assert!(looks_serialized(b" s:1:\"a\"; "));
        assert!(looks_serialized(b"N;"));
        assert!(!looks_serialized(b"hello"));
        assert!(!looks_serialized(b"i:1"));
    }

    #[test]
    fn maybe_unserialize_keeps_plain_and_broken() {
        assert_eq!(maybe_unserialize(b"hello"), s("hello"));
        assert_eq!(maybe_unserialize(b"s:9:\"abc\";"), s("s:9:\"abc\";"));
        assert_eq!(maybe_unserialize(b" i:5; "), Value::Int(5));
    }

    #[test]
    fn resolve_refs_copies_target() {
        // $a = [['k' => 'v']]; $a[1] = &$a[0];
        let v = unserialize(b"a:2:{i:0;a:1:{s:1:\"k\";s:1:\"v\";}i:1;R:2;}").unwrap();
        let inner = Value::Array(vec![(ks("k"), s("v"))]);
        assert_eq!(
            resolve_refs(&v),
            (
                Value::Array(vec![(Key::Int(0), inner.clone()), (Key::Int(1), inner)]),
                false
            )
        );
    }

    #[test]
    fn resolve_refs_breaks_cycles() {
        // オブジェクトが自分自身を指す
        let v = unserialize(b"O:8:\"stdClass\":1:{s:4:\"self\";r:1;}").unwrap();
        assert_eq!(
            resolve_refs(&v),
            (
                Value::Object {
                    class: b"stdClass".to_vec(),
                    props: vec![(ks("self"), Value::Null)]
                },
                true
            )
        );
    }

    #[test]
    fn serialize_round_trips() {
        // PHP 8.3 の serialize() が出したバイト列
        for raw in [
            &b"N;"[..],
            b"b:1;",
            b"i:-9223372036854775808;",
            b"d:1;",
            b"d:-0;",
            b"d:1.0E+25;",
            b"d:0.30000000000000004;",
            b"d:1.0E-5;",
            b"d:INF;",
            b"d:NAN;",
            "s:9:\"日本語\";".as_bytes(),
            b"a:2:{i:0;s:19:\"akismet/akismet.php\";i:1;s:9:\"hello.php\";}",
            b"a:2:{i:0;i:1;i:1;R:2;}",
            b"O:1:\"P\":2:{s:4:\"\0*\0a\";i:1;s:4:\"\0P\0b\";i:2;}",
            b"O:8:\"stdClass\":1:{s:4:\"self\";r:1;}",
            b"C:11:\"ArrayObject\":4:{x:i0}",
            b"a:1:{s:1:\"s\";E:11:\"Suit:Hearts\";}",
        ] {
            let v = unserialize(raw).unwrap();
            assert_eq!(serialize(&v), raw, "{}", String::from_utf8_lossy(raw));
        }
    }

    #[test]
    fn serialize_recomputes_byte_length() {
        // search-replace で文字列が変わったら長さを数え直す
        let mut v = unserialize(b"a:1:{s:3:\"url\";s:18:\"http://example.com\";}").unwrap();
        if let Value::Array(items) = &mut v {
            items[0].1 = s("https://例え.jp");
        }
        assert_eq!(
            serialize(&v),
            "a:1:{s:3:\"url\";s:17:\"https://例え.jp\";}".as_bytes()
        );
    }
}
