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
```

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

## Roadmap

- [x] `option get`
- [x] PHP serialized values in `option get` output
- [x] PHP serialized values in `search-replace`
- [x] `option list` (table, csv, json, count, yaml, total_bytes, `--unserialize`)
- [x] `option update` (plain and JSON values, `--autoload`; `sanitize_option` in progress: numbers, lists, HTML text, URLs, email, language, timezone and role done; differences between WordPress versions handled for the option API, `sanitize_option` itself, URLs, HTML escaping, emoji, language files, roles the older `wp_kses` before 7.2 (including the HTML API attribute reading in 7.0–7.1) and the HTML API `wp_kses` in 7.2 (except block delimiter comments such as `<!-- wp:paragraph -->`, which are reported as an error); email checks are the same in every version)
- [ ] `post list` / `post get`
- [x] `search-replace` (`--dry-run`, `--skip-columns`, `--skip-tables`)
- [ ] `search-replace --export`, `--regex`, table arguments, multisite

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
