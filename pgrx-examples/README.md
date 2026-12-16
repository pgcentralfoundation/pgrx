# pgrx-examples

This directory contains examples of how to work with various aspects of `pgrx`.

- [arrays/](arrays/):  Working with Arrays
- [bad_ideas/](bad_ideas/):  Some "bad ideas" to do in Postgres extensions
- [bgworker/](bgworker/):  A simple Background Worker example
- [benching/](benching/):  In-process `#[pg_bench]` examples backed by `cargo pgrx bench`
- [bytea/](bytea/):  Working with Postgres' `bytea` type as `Vec<u8>` and `&[u8]` in Rust
- [custom_options/](custom_options/):  Customized options (GUCs) registered and read from Rust
- [custom_types/](custom_types/): Create your own custom Postgres types backed by Rust structs/enums
- [errors/](errors/):  Error handling using Postgres or Rust errors/panics
- [memory_contexts/](memory_contexts/):  PgMemoryContext lifecycle and SRF/bgworker memory patterns
- [migration_fragments/](migration_fragments/):  Upgrade scripts assembled from one small SQL file per change
- [operators/](operators/):  Creating operator functions and associated `CREATE OPERATOR/OPERATOR CLASS/OPERATOR FAMILY` DDL
- [packaging/](packaging/):  Building RPM and DEB packages with `cargo pgrx package`
- [parallel_scan_lwlock/](parallel_scan_lwlock/):  LWLocks in dynamic shared memory, shared by the workers of a parallel foreign scan
- [postgres_type_variants/](postgres_type_variants/):  Side-by-side examples of the four PostgresType in/out paths and related derives
- [shmem/](shmem/):  Postgres Shared Memory support
- [schemas/](schemas/):  How `pgrx` uses Postgres schemas
- [srf/](srf/):  Set-Returning-Functions
- [spi/](spi/):  Using Postgres' Server Programming Interface (SPI)
- [strings/](strings/):  Using Postgres `text`/`varlena` types as Rust `String`s and `&str`s
