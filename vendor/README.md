# Vendored crates

## tiberius 0.13.0 (MIT OR Apache-2.0, https://github.com/prisma/tiberius)

Changes against the crates.io release, marked with `GSql patch` in the source:

- `flush_done_attention` keeps reading until the Attention acknowledgement arrives, which SQL Server
  sends as a separate message. Without this every cancelled query loses its connection.

`src/db/mssql_log.rs` depends on the source line of the ENVCHANGE trace event
(`ENV_CHANGE_LINE`). After an update, run `cargo test --test mssql`.
