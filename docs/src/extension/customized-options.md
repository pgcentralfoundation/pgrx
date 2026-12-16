# Customized Options (GUCs)

PostgreSQL lets extensions define their own configuration parameters. The PostgreSQL
documentation calls them [customized options][pg-custom-options]; internally they are
also called GUCs (Grand Unified Configuration) variables.

Custom options use two-part names: an extension name, a dot, and a parameter name,
such as `my_extension.enabled`. Register options in the extension's `_PG_init()`
function, which PostgreSQL calls when it loads the extension library into a backend.

[pg-custom-options]: https://www.postgresql.org/docs/current/runtime-config-custom.html

## Defining an option

Declare a `static GucSetting<T>`, then register it from `_PG_init()`:

```rust
use pgrx::guc::{GucContext, GucFlags, GucRegistry, GucSetting};
use pgrx::prelude::*;

static ENABLED: GucSetting<bool> = GucSetting::<bool>::new(true);

#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    GucRegistry::define_bool_guc(
        c"my_extension.enabled",
        c"Enable the extension's feature.",
        c"Controls whether the extension's feature is active.",
        &ENABLED,
        GucContext::Userset,
        GucFlags::default(),
    );
}

#[pg_extern]
fn feature_enabled() -> bool {
    ENABLED.get()
}
```

`#[pg_guard]` exports `_PG_init` as a C entry point and converts Rust panics into
PostgreSQL errors. Do not add `#[no_mangle]` manually; `#[pg_guard]` adds it for
`_PG_init`.

`GucSetting::get()` reads the current value from Rust. It must be called on the
PostgreSQL backend thread, which pgrx checks at runtime. Read the value there and
pass it to any Rust threads you start.

## Supported value types

| Rust type | Registration function |
| --- | --- |
| `bool` | `GucRegistry::define_bool_guc` |
| `i32` | `GucRegistry::define_int_guc` |
| `f64` | `GucRegistry::define_float_guc` |
| `Option<CString>` | `GucRegistry::define_string_guc` |
| enum implementing `GucEnum` | `GucRegistry::define_enum_guc` |

Integer and floating-point options take minimum and maximum values.

## Contexts and flags

`GucContext` controls who can set an option and when:

| Context | Who can change it |
| --- | --- |
| `Userset` | Any user, at session level |
| `Suset` | Superusers |
| `Sighup` | `postgresql.conf` with a configuration reload |
| `Postmaster` | `postgresql.conf` with a server restart |
| `Backend` | Connection startup |
| `SuBackend` | Superuser connection startup |
| `Internal` | Only server or extension code |

`GucFlags` controls behavior and units and can be combined with `|`:

- `UNIT_KB`, `UNIT_MB`, `UNIT_BYTE`, `UNIT_MS`, `UNIT_S`, ... describe the option's units.
  PostgreSQL accepts unit-qualified values, such as `'1GB'` for a `UNIT_MB` option.
- `NO_SHOW_ALL` excludes the option from `SHOW ALL`.
- `NO_RESET_ALL` excludes the option from `RESET ALL`.
- `SUPERUSER_ONLY` shows the option only to superusers.
- `REPORT` reports changes to the client.

## Enum options

Derive `PostgresGucEnum` to use a Rust enum as an option value:

```rust
#[derive(PostgresGucEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Fast,
    Thorough,
}
```

Register it with `GucRegistry::define_enum_guc`. By default, the variant identifiers
are the SQL spellings. Rename a variant with `#[name = c"thorough"]` or hide it from
the enum's list with `#[hidden = true]`.

## Hooks

The `define_*_guc_with_hooks` functions attach check, assign, and show hooks. Prefer
writing hooks with `#[pg_guc_hook(...)]`, which wraps the function for PostgreSQL's
FFI boundary and converts Rust panics into PostgreSQL errors:

```rust
use pgrx::guc::GucCheckError;

#[pg_guc_hook(check)]
fn check_positive(value: i32) -> Result<(), GucCheckError> {
    if value > 0 {
        Ok(())
    } else {
        Err(GucCheckError::new("value must be positive").with_hint("set a value greater than zero"))
    }
}
```

- `#[pg_guc_hook(check)]` validates a candidate value. Return a `bool`, or return
  `Result<(), GucCheckError>` with a message, detail, hint, or error code.
- `#[pg_guc_hook(assign)]` runs after a new value has been accepted, for side effects.
- `#[pg_guc_hook(show)]` returns a custom display string for `SHOW` commands.

Pass `Some(check_positive)` as the check hook to the matching
`GucRegistry::define_*_guc_with_hooks` function. The registration functions that take
hooks are `unsafe`; the hook functions themselves must be panic-guarded, which the
`#[pg_guc_hook]` macro handles.

## Loading and placeholders

PostgreSQL accepts a setting for an unrecognized two-part option name as a placeholder.
This allows an option to be set in `postgresql.conf` before the extension library loads.
When the module loads and `_PG_init()` defines the option, PostgreSQL converts the
placeholder to the defined option. PostgreSQL warns about unrecognized placeholders
whose prefix matches the loaded extension, so keep the option prefix aligned with the
extension name.

An extension only needs `shared_preload_libraries` if it requires startup/shared-memory
initialization. Ordinary customized options are registered per backend when the library
first loads, such as on the first call to an extension function.

## Using options from SQL

Options can be inspected and changed with standard PostgreSQL commands:

```sql
SHOW my_extension.enabled;
SET my_extension.enabled = off;
RESET my_extension.enabled;
```

`SET` changes the value for the current session; `RESET` restores its default. Use
`SET LOCAL` to limit a change to the current transaction, or put persistent settings in
`postgresql.conf`/`ALTER SYSTEM`. Registered options also appear in `pg_settings`.

## Full example

See the [`custom_options` example][example] for a complete extension with bool,
integer-with-units, float, string-with-check-hook, and enum options, along with tests.

[example]: https://github.com/pgcentralfoundation/pgrx/tree/develop/pgrx-examples/custom_options
