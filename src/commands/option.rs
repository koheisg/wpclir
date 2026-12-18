//! wpr option ...

use crate::{config::WpConfig, db, output, serialized};
use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use mysql::prelude::Queryable;
use std::io::Write;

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
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Format {
    Plaintext,
    Json,
}

pub fn run(cmd: &OptionCmd, cfg: &WpConfig) -> Result<()> {
    match cmd {
        OptionCmd::Get { key, format } => get(cfg, key, *format),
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
