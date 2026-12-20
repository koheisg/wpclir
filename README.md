# wpclir

A fast, PHP-free reimplementation of [WP-CLI](https://wp-cli.org/) commands in Rust.
The command is `wpr`.

`wpr` reads `wp-config.php` as plain text to get the database settings, then talks to
MySQL / MariaDB directly. No PHP runtime and no WordPress bootstrap are needed.

> Status: early development. `wpr option get`, `wpr option list`, `wpr option update` and `wpr search-replace` work so far.
> Serialized values (such as `active_plugins`) are shown the same way WP-CLI shows them.
> This project is not affiliated with the WP-CLI project.

## Install

```sh
cargo install --git https://github.com/koheisg/wpclir
```

## Usage

```sh
# Run inside a WordPress directory (wp-config.php is searched upward from here)
wpr option get siteurl
wpr option list --search="i2f_*" --fields=option_name,autoload --format=csv
wpr option update blogname "My Site"

# Or point at a config file explicitly
wpr --config /path/to/wp-config.php option get blogname --format=json

# Replace a URL everywhere, including inside serialized values
wpr search-replace 'http://example.com' 'https://example.com' --dry-run --skip-columns=guid
wpr search-replace 'http://example.com' 'https://example.com' --skip-columns=guid

# Restrict the default WordPress tables (quote wildcard patterns)
wpr search-replace 'old' 'new' 'wp_post*' wp_options --dry-run

# Include plugin tables with the configured prefix, or all tables in this database
wpr search-replace 'old' 'new' --all-tables-with-prefix --dry-run
wpr search-replace 'old' 'new' other_table --all-tables --dry-run
```

### Search-replace table selection

Without a scope flag, only existing WordPress core tables are candidates. Table
arguments restrict that scope; they do not add plugin or unrelated tables.
`--all-tables-with-prefix` includes every table with the configured prefix, and
`--all-tables` includes every table in the configured database and takes precedence
when both flags are present. Table arguments still restrict either scope.

Multiple arguments form a union, retain database table order, and process each
table once. If no argument matches, the command fails before replacing any data.
`--skip-tables` is applied afterward. Views are reported as `skipped (view)`.

On Unix, wildcard patterns use POSIX `fnmatch` with PHP 8.5's default locale
(`C.UTF-8`, falling back to `C`), including `*`, `?`, bracket expressions, and
backslash escapes. On other
platforms, only `*` and `?` are supported. As in WP-CLI, table arguments are treated
as patterns only when they contain `*` or `?`; otherwise they are literal names.

### Config file

- `--config <PATH>` reads that file. Without it, `wpr` looks for `wp-config.php`
  in the current directory and its parents.
- `DB_NAME`, `DB_USER`, `DB_PASSWORD`, `DB_HOST`, `DB_CHARSET` and `$table_prefix`
  are read from string literals. Commented-out `define()` lines are ignored.
- Values written as PHP expressions (for example `getenv('DB_NAME')`) can't be read
  without PHP. Pass a config file with literal values via `--config` instead.
- `DB_HOST` follows WordPress: `localhost` without a port uses the local socket,
  `host:port` uses TCP, and `host:/path/to/mysqld.sock` uses that socket.

## Differences from WP-CLI

Because `wpr` doesn't run WordPress, it skips plugin hooks and filters and does not
touch the object cache (Redis, Memcached). After writing values, flush the object
cache if your site uses one.

`wpr search-replace` supports Japanese table names, including wildcard selection
and writes. In WordPress 7.2, `wpdb` can extract an incomplete name from those
queries, so WP-CLI's report and replacement counts can differ from `wpr`. This
was reproduced with the official WordPress 7.2 distribution and WP-CLI 3.0.1
(search-replace-command 3.1.0), using a normal WordPress installation.

## Roadmap

- [x] `option get`
- [x] PHP serialized values in `option get` output
- [x] PHP serialized values in `search-replace`
- [x] `option list` (table, csv, json, count, yaml, total_bytes, `--unserialize`)
- [x] `option update` (plain and JSON values, `--autoload`; `sanitize_option` in progress: numbers, lists, HTML text, URLs, email, language, timezone and role done; differences between WordPress versions handled for the option API, `sanitize_option` itself, URLs, HTML escaping, emoji, language files, roles the older `wp_kses` before 7.2 (including the HTML API attribute reading in 7.0–7.1) and the HTML API `wp_kses` in 7.2 (including block delimiter comments and their JSON attributes); email checks are the same in every version)
- [ ] `post list` / `post get`
- [x] `search-replace` (table arguments, `--all-tables-with-prefix`, `--all-tables`, `--dry-run`, `--skip-columns`, `--skip-tables`)
- [ ] `search-replace --export`, `--regex`, multisite

## Development

```sh
cargo test
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual
licensed as above, without any additional terms or conditions.
