//! wpr: PHP を使わない WP-CLI 互換ツール（wpclir）

mod commands;
mod config;
mod constants;
mod db;
mod formatter;
mod html;
mod html_tables;
mod kses_html_api;
mod kses_legacy;
mod options;
mod output;
mod regex_replace;
mod replace;
mod sanitize;
mod serialized;
#[allow(dead_code)] // export の CLI 接続は段階2で行う。
mod sql_export;
mod timezones;
mod unicode_tables;
mod url;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "wpr", version, about = "PHP を使わない WP-CLI 互換ツール")]
struct Cli {
    /// 読む設定ファイル（省略時はカレントディレクトリから上へ wp-config.php を探す）
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// サイトのオプションを読む・書く
    #[command(subcommand)]
    Option(commands::option::OptionCmd),
    /// データベースの文字列を置き換える（シリアライズ値にも対応）
    SearchReplace(commands::search_replace::SearchReplaceArgs),
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(&cli) {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: &Cli) -> Result<()> {
    let path = match &cli.config {
        Some(p) => p.clone(),
        None => config::find_default(&std::env::current_dir()?)?,
    };
    let cfg = config::WpConfig::load(&path)?;
    match &cli.command {
        Command::Option(cmd) => commands::option::run(cmd, &cfg, &path),
        Command::SearchReplace(args) => commands::search_replace::run(args, &cfg, &path),
    }
}
