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

# Preview regular-expression replacements, then apply them
wpr search-replace 'old([0-9]+)' 'new$1' --regex --dry-run
wpr search-replace 'old([0-9]+)' 'new$1' --regex

# Write replacement SQL to stdout or a file, without updating the source database
wpr search-replace 'old' 'new' --export > database.sql
wpr search-replace 'old' 'new' --export=database.sql --export_insert_size=50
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

### Search-replace SQL export

`--export` emits SQL only on stdout; `--export=PATH` writes the SQL file and prints
the report and success message. It cannot be combined with `--dry-run`. The default
`--export_insert_size` is 50 rows per INSERT. Export reads all columns, including
numeric and binary fields, and supports tables without a primary key. It preserves
primary-key values and `user_pass`, and leaves empty strings and the string `"0"`
unmodified, following WP-CLI. `--skip-columns` preserves those columns in the dump;
`--skip-tables` omits the tables. Regex errors at the top level become SQL NULL in
export mode, unlike the database update path which skips those cells.

SQL escaping follows the effective connection character set, including UTF-8,
single-byte sets, SJIS/CP932, Big5, GBK/GB18030 and EUC encodings. As with WP-CLI,
export has no consistent-snapshot guarantee while another connection modifies the
source tables. BIT fields follow mysqli's decimal-string representation; MySQL may
reject or change those values on import depending on its SQL mode, as with WP-CLI.
Invalid INSERT sizes that make WP-CLI raise a PHP fatal error cause a normal error
in wpr. For malformed GB18030 input, escaping follows PHP 8.5.14's
[upstream security fix](https://github.com/php/php-src/security/advisories/GHSA-2pc2-jj6q-5rph)
instead of the vulnerable PHP 8.5.11 reference.

The dump does not set the import connection's character set or SQL mode. Match the
export's effective character set; with the tested WordPress/mysqlnd reference,
`utf8` and `utf8mb3` settings result in an `utf8mb4` export connection. For a UTF-8
export, this session configuration also permits WordPress zero-date defaults:

```sh
mysql --default-character-set=utf8mb4 \
  --init-command="SET SESSION sql_mode='NO_ZERO_IN_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION'" \
  database < database.sql
```

Use the corresponding client character set for legacy exports, such as `cp932`.
Restore comparisons cover 14 settings and literal/regex/exclusion modes; valid
fixtures match WP-CLI and independent expected values. This does not repair
upstream's BIT export limitation.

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
- [x] `option update` (plain and JSON values, `--autoload`; `sanitize_option` supports numbers, lists, HTML text, URLs, email, language, timezone and role; differences between WordPress versions handled for the option API, `sanitize_option` itself, URLs, HTML escaping, emoji, language files, roles the older `wp_kses` before 7.2 (including the HTML API attribute reading in 7.0–7.1) and the HTML API `wp_kses` in 7.2 (including block delimiter comments and their JSON attributes); email checks are the same in every version)
- [ ] `post list` / `post get`
- [x] `search-replace` (table arguments, `--all-tables-with-prefix`, `--all-tables`, `--dry-run`, `--skip-columns`, `--skip-tables`, `--regex`, `--regex-flags`, `--regex-delimiter`, `--regex-limit`, `--export`, `--export_insert_size`)
- [ ] multisite

## Development

The regex replacement engine is implemented as a DB-independent module. The
`--regex` CLI supports `--dry-run`, including serialized values, `--regex-flags`,
`--regex-delimiter` (default: byte 0x01), and `--regex-limit` (positive or -1,
per expanded string). Omit `--dry-run` to apply updates.
For example: `wpr search-replace "old([0-9]+)" 'new$1' --regex --dry-run`.
Reports count changed rows per column, rather than individual pattern matches.
As in WP-CLI, a runtime regex error skips a plain cell; an error inside a
serialized value becomes null and the enclosing value is reserialized.
The engine statically builds
bundled PCRE2 10.50 using a C compiler and archiver. The PCRE2 build itself
uses no system PCRE2 package, CMake, pkg-config, or build-time download; the same
bundled build is used by `cargo install --git`. Source provenance and licenses are recorded in
[crates/pcre2-sys](crates/pcre2-sys/README.md).

Compatibility is tested against PHP 8.5 / WP-CLI's `SearchReplacer`. Unlike PHP
8.5.11, the engine checks UTF-8 even when enabled by `(*UTF)` and rejects `\C` in
UTF mode, following the corrected PHP implementation. Some such inputs crash
that older PHP reference process; `wpr` returns an error instead. Match and depth
limits use PHP defaults (1,000,000 and 100,000); PHP-specific ini settings and
plugin changes to regex locale are not loaded.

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
