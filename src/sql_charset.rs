//! mysqli/mysqlnd の文字境界。文字コード変換は行わず、SQL エスケープ時の境界だけを見る。
//! 参照: php-src php-8.5.11/ext/mysqlnd/mysqlnd_charset.c。
//! gb18030 の不正先頭は PHP 8.5.14 の GHSA-2pc2-jj6q-5rph 修正を適用する。

use anyhow::{Result, bail};

#[derive(Clone, Copy, Debug, Default)]
pub enum Charset {
    Single,
    #[default]
    Utf8mb4,
    Utf8mb3,
    Big5,
    Sjis,
    EucJp,
    EucKr,
    Gb2312,
    Gbk,
    Gb18030,
}
impl Charset {
    pub fn from_name(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "utf8mb4" => Self::Utf8mb4,
            "utf8" | "utf8mb3" => Self::Utf8mb3,
            "big5" => Self::Big5,
            "sjis" | "cp932" => Self::Sjis,
            "ujis" | "eucjpms" => Self::EucJp,
            "euckr" => Self::EucKr,
            "gb2312" => Self::Gb2312,
            "gbk" => Self::Gbk,
            "gb18030" => Self::Gb18030,
            "armscii8" | "ascii" | "binary" | "cp1250" | "cp1251" | "cp1256" | "cp1257"
            | "cp850" | "cp852" | "cp866" | "dec8" | "geostd8" | "greek" | "hebrew" | "hp8"
            | "keybcs2" | "koi8r" | "koi8u" | "latin1" | "latin2" | "latin5" | "latin7"
            | "macce" | "macroman" | "swe7" | "tis620" => Self::Single,
            _ => bail!("Unsupported MySQL client character set: {name}"),
        })
    }

    pub fn valid_len(self, s: &[u8]) -> usize {
        let Some(&a) = s.first() else { return 0 };
        let b = s.get(1).copied().unwrap_or(0);
        let c = s.get(2).copied().unwrap_or(0);
        let d = s.get(3).copied().unwrap_or(0);
        let range = |v, lo, hi| (lo..=hi).contains(&v);
        let euc = |v| range(v, 0xa1, 0xfe);
        let sjis_head = range(a, 0x81, 0x9f) || range(a, 0xe0, 0xfc);
        let gb_head = range(a, 0x81, 0xfe);
        let gb_tail = range(b, 0x40, 0x7e) || range(b, 0x80, 0xfe);
        let n = match self {
            Self::Single => 0,
            Self::Big5 if range(a, 0xa1, 0xf9) && (range(b, 0x40, 0x7e) || euc(b)) => 2,
            Self::Sjis if sjis_head && (range(b, 0x40, 0x7e) || range(b, 0x80, 0xfc)) => 2,
            Self::EucKr if a >= 0x80 && euc(b) => 2,
            Self::Gb2312 if range(a, 0xa1, 0xf7) && euc(b) => 2,
            Self::Gbk | Self::Gb18030 if gb_head && gb_tail => 2,
            Self::Gb18030
                if gb_head
                    && range(b, b'0', b'9')
                    && range(c, 0x81, 0xfe)
                    && range(d, b'0', b'9') =>
            {
                4
            }
            Self::EucJp if (euc(a) && euc(b)) || (a == 0x8e && range(b, 0xa1, 0xdf)) => 2,
            Self::EucJp if a == 0x8f && euc(b) && euc(c) => 3,
            Self::Utf8mb3 | Self::Utf8mb4 => {
                let cont = |v| range(v, 0x80, 0xbf);
                if range(a, 0xc2, 0xdf) && cont(b) {
                    2
                } else if range(a, 0xe0, 0xef) && cont(b) && cont(c) && (a >= 0xe1 || b >= 0xa0) {
                    3
                } else if matches!(self, Self::Utf8mb4)
                    && range(a, 0xf0, 0xf4)
                    && cont(b)
                    && cont(c)
                    && cont(d)
                    && (a >= 0xf1 || b >= 0x90)
                    && (a <= 0xf3 || b <= 0x8f)
                {
                    4
                } else {
                    0
                }
            }
            _ => 0,
        };
        if n <= s.len() { n } else { 0 }
    }

    /// mysqlnd は不正な多バイト先頭にもバックスラッシュを付ける。
    pub fn escape_invalid_head(self, b: u8) -> bool {
        match self {
            Self::Big5 => (0xa1..=0xf9).contains(&b),
            Self::Sjis => (0x81..=0x9f).contains(&b) || (0xe0..=0xfc).contains(&b),
            Self::EucJp => (0xa1..=0xfe).contains(&b) || b == 0x8e || b == 0x8f,
            Self::EucKr => (0xa1..=0xfe).contains(&b),
            Self::Gb2312 => (0xa1..=0xf7).contains(&b),
            Self::Gbk | Self::Gb18030 => (0x81..=0xfe).contains(&b),
            // mysqlnd の char -> unsigned int 変換もターゲットの C char 符号性に従う。
            Self::Utf8mb3 | Self::Utf8mb4 => {
                let c = (b as std::ffi::c_char) as u32;
                c >= 0xc2
                    && c < if matches!(self, Self::Utf8mb4) {
                        0xf8
                    } else {
                        0xf0
                    }
            }
            Self::Single => false,
        }
    }
}
