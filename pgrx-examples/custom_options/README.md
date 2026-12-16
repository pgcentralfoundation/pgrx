# custom_options

An extension demonstrating PostgreSQL's [customized options][pg-custom-options]
("GUCs") registered and read from Rust with `pgrx::guc`. See also the
[Customized Options (GUCs)][book] chapter in the pgrx book.

PostgreSQL custom options have two-part names: an extension name, a dot, and a
parameter name. This example registers options under the `custom_options.` prefix
in `_PG_init()`, which PostgreSQL calls when it loads the extension library.

[pg-custom-options]: https://www.postgresql.org/docs/current/runtime-config-custom.html
[book]: ../../docs/src/extension/customized-options.md

## Options

| Option | Rust type | Default | Notes |
|---|---|---|---|
| `custom_options.enabled` | `bool` | `true` | Boolean option |
| `custom_options.cache_size` | `i32` | `16` | Range 1–4096, `GucFlags::UNIT_MB`; PostgreSQL accepts units such as `'1GB'` |
| `custom_options.sample_rate` | `f64` | `0.25` | Range 0.0–1.0 |
| `custom_options.greeting` | `Option<CString>` | `hello` | Check hook rejects empty strings with a custom message and hint |
| `custom_options.mode` | `Mode` | `Fast` | Enum option derived with `PostgresGucEnum` |

All options use `GucContext::Userset`, so any user can change them with `SET`.
See the [PostgreSQL documentation][pg-custom-options] for the other contexts
(`Sighup`, `Suset`, `Postmaster`, etc.) and for the available `GucFlags`.

## How it works

Options are registered in `_PG_init()` with `GucRegistry::define_*_guc()` and read
with `GucSetting::get()`. The [Customized Options (GUCs)][book] chapter covers
contexts, flags, hooks, enum attributes, and placeholder behavior in detail.

## Try it

Run the tests:

```console
cargo pgrx test pg18 -p custom_options
```

Run the extension in a managed PostgreSQL instance:

```console
cargo pgrx run pg18 -p custom_options
```

Then use the options from SQL:

```sql
CREATE EXTENSION custom_options;

SELECT current_settings();

SHOW custom_options.cache_size;
SET custom_options.cache_size = '1GB';
SET custom_options.mode = 'Thorough';
SET custom_options.greeting = 'bonjour';

SELECT current_settings();

-- Rejected by the check hook:
SET custom_options.greeting = '';

RESET custom_options.cache_size;
RESET custom_options.mode;
RESET custom_options.greeting;

SELECT current_settings();
```
