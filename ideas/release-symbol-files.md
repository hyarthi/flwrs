# Idea: symbol files for releases

Status: idea, not scheduled. Worth doing once crash reports from users arrive that function names alone don't explain.

## Problem

A released program keeps its symbol table, so a backtrace (`RUST_BACKTRACE=1`), a crash dump or a profiler names functions. It has no line information: only a panic's own message says file and line. Releases are also optimised as whole programs (link-time optimisation), which inlines more, so whole steps are missing from a backtrace. Shipping the line information in the programs would make them several times larger.

## Idea

Build releases with line information (`debug = "line-tables-only"`), split it off into files of its own, and keep those with each release:

- **Linux:** `objcopy --only-keep-debug` into a `.debug` file, found by the program's build id (which must be turned on for every linker used: zig's too).
- **macOS:** `dsymutil` into a `.dSYM`, found by the binary's UUID.
- **Windows:** a `.pdb`, which the linker makes when asked (the release build turns it off today, `/DEBUG:NONE`); check that no local paths end up in the program.

Line information also lists inlined functions, so the missing steps come back. The programs users download stay as they are.

For the reader of a crash report: a script that takes a release's version, platform and the addresses, fetches the matching symbol file and prints functions, files and lines (`addr2line` / `llvm-symbolizer`, both know inlined frames).

## To settle

- **Where they live:** release files would triple the list on the release page, and each must stay under 2 GiB; one archive per platform, or a separate place.
- **Addresses in reports:** std prints names or nothing useful for a program without line information; a panic hook that logs the build id and raw addresses would make every report usable, with no environment variable to set first.
- **Cost:** build time and disk on the build machines with line information for some seventy programs per platform. Measure on one platform first.
