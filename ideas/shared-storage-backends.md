# Idea: shared storage backends (Postgres, clustered plugin state)

Status: idea, not scheduled. The groundwork is in: named stores (`[stores.<name>]`, `flwrs_core::store`), the main database behind `app/src/storage/` traits, node queues behind `QueueBackend` / `QueueStore` (`director/queue/store.rs`), plugins' state behind `StateBackend` (`flwrs-script-transform`'s `store/`). SQLite is the only implementation of each.

## What a shared backend (e.g. Postgres) still needs

- **Main database:** its own migration chain (`resources/migrations/postgres/main/`), written for Postgres rather than translated: the SQLite chain has table rebuilds, partial indexes, JSON `CHECK`s and 0/1 booleans. Things the SQLite implementation leans on:
  - draft undo snapshots are built and restored with SQLite's JSON functions (`storage/sqlite/history.rs`), and compared as text; another backend builds its own (or moves snapshot building into Rust);
  - content hashes hash the stored `config` / `mapping` text, so a backend must keep it byte for byte (`jsonb` would normalise it);
  - a submit compares `update_time` for equality (`draft/submit.rs`): timestamps must round-trip exactly;
  - `begin()` takes the write lock up front (`BEGIN IMMEDIATE`); with several writers, whole-scene checks need row locks or serializable transactions, and migrations an advisory lock;
  - `configurator::store_files` copies files inside a write transaction, and configurators run while a connection is held: fine for SQLite, a long transaction elsewhere.
- **Node queues:** a backend owns its layout (`QueueId` only reaches it): e.g. a table per queue (created by `open` / `prepare_scene` as scenes change, dropped by `drop_stored` / `remove_scene`), optionally a schema per scene. Adopting a node's stored events must keep their order after the existing ones (`replay_until` and the attempt bump rely on it). `has_room` means something else than free disk space. Spill reads then deletes (`read_range`, `delete_through`), two steps: fine with one task per queue.
- **Plugin state across instances:** `StateBackend::commit` already refuses a recorded event (`CommitError::AlreadyApplied`, handled by `host::process_once`), but more is needed for several instances of a node sharing state:
  - lost updates: `Writes` are blind upserts of values read earlier; a shared backend needs row locks or a version check on the keys read;
  - the running key and byte counts are per process: limits must be counted in the backend;
  - the accumulator's timers and its `out:` queue assume a single owner (a lease), and its `out:` sequence numbers are per process;
  - TTLs use each process's clock;
  - a namespace per node in a shared database, and a connection secret as a top-level `writeOnly` launch arg.
