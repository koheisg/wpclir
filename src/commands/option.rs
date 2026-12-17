//! wpr option ...

use crate::{config::WpConfig, db};
use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use mysql::prelude::Queryable;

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
    let text = String::from_utf8_lossy(&bytes);
    match format {
        Format::Plaintext => println!("{text}"),
        Format::Json => println!("{}", serde_json::to_string(&text)?),
    }
    Ok(())
}
