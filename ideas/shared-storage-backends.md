# Idea: shared storage backends (Postgres, clustered plugin state)

Status: partly adopted. The server's own data has a Postgres backend (feature `postgres`): the main database (`app/src/storage/postgres/`, its own migration chain) and node queues (`director/queue/store_postgres.rs`: a table per queue by default, or shared tables), in named stores (`[stores.<name>] backend = "postgres"`). MySQL / MariaDB are a backend too (feature `mysql`: `app/src/storage/mysql/`, `director/queue/store_mysql.rs`). What's left is plugins' state shared by several instances of a node (`flwrs-script-transform`'s `StateBackend`), and several servers writing one main database at once (today writers are one at a time per schema, by an advisory lock, as with SQLite).

## What a shared backend still needs

- **Several servers on one main database:** whole-scene checks run in a write transaction that holds the schema's write lock, so they're correct, but every write of every server waits for it; `configurator::store_files` copies files inside a write transaction, and configurators run while a connection is held (a long transaction). Uploaded files and node folders are per server, too.
- **Plugin state across instances:** `StateBackend::commit` already refuses a recorded event (`CommitError::AlreadyApplied`, handled by `host::process_once`), but more is needed for several instances of a node sharing state:
  - lost updates: `Writes` are blind upserts of values read earlier; a shared backend needs row locks or a version check on the keys read;
  - the running key and byte counts are per process: limits must be counted in the backend;
  - the accumulator's timers and its `out:` queue assume a single owner (a lease), and its `out:` sequence numbers are per process;
  - TTLs use each process's clock;
  - a namespace per node in a shared database, and a connection secret as a top-level `writeOnly` launch arg.
