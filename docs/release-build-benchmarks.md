# Release Build & Diff Runtime Benchmarks

This document records the build-time and diff-engine runtime benchmarks used to tune `Cargo.toml`'s `[profile.release]` and `[profile.dist]` settings.

## Environment & Codebase Snapshot

- **Date**: 2026-12-30
- **Toolchain**: `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1 (3acc79c0c 2026-11-05)`, LLVM `23.1.5` (`rust-lld` default linker)
- **Host**: `x86_64-unknown-linux-gnu`, 12 CPU cores
- **Codebase size**: 119,888 lines across 57 `.rs` files in a single binary crate (`src/main.rs`)

## Methodology

All configurations were benchmarked offline (`--offline --locked`) in an isolated scratch copy of the repository with separate `--target-dir` directories (commands executed under `lowpri`):

- **Build benchmark**:
  - **Cold build**: clean build of dependencies + `contra`, with `contra`'s own binary unit duration extracted from `cargo build --timings`. (`no-lto-inc` seeded its target directory from `no-lto-cgu16`'s identically compiled dependencies.)
  - **1-line edits (#1 and #2)**: two consecutive semantic 1-line edits inside `show_launcher` in `src/app/launcher.rs` (`ui.add_space(24.0)` → `25.0` → `26.0`) to force real HIR/MIR/codegen invalidation.
- **Diff runtime benchmark**:
  - Measured directly inside each configuration's compiled `contra` binary via a temporary `--bench-diff` early-exit harness.
  - **Fixture**: deterministic ~50,000-line Rust file pair derived from `src/*.rs` (`A`: 50,000 lines / 1,796 KiB; `B`: 50,176 lines / 1,843 KiB) containing in-place edits every 110 lines, delete/insert blocks every 550 lines, and 30 relocated 25-line blocks (half exact, half fuzzy-modified), yielding **506 chunks**, **118 moved chunks**, and **447 inline-diffed `Replace` chunks**.
  - **Metrics**: median of 5 runs after 1 warmup (3 runs for `dev-default`) for:
    1. 2-way `compute_diff` (`Histogram`, `MoveDetectionMode::Off`)
    2. 2-way `compute_diff` (`Histogram`, `MoveDetectionMode::Fuzzy`)
    3. `compute_inline_diff_checked` across all 447 `Replace` chunks

## Results

| Config | Profile Settings | Cold Build (`contra` unit) | Edit #1 / Edit #2 (wall) | Edit #2 (`contra` unit) | Binary Size | Histogram Diff | + Fuzzy Move | Inline Diffs |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **`lto-thin-cgu1`** | `opt=3, lto="thin", cgu=1, inc=false, debug=line-tables` | 198.4s (130.1s) | 125.4s / **122.8s** | 122.1s | 89.7 MiB | 115.4 ms | 128.6 ms | 6.2 ms |
| **`thin-lto-cgu16`** | `opt=3, lto="thin", cgu=16, inc=false, debug=line-tables` | 103.1s (43.5s) | 46.6s / **46.5s** | 45.9s | 106.4 MiB | 102.6 ms | 119.3 ms | 4.7 ms |
| **`no-lto-cgu16`** | `opt=3, lto=false, cgu=16, inc=false, debug=line-tables` | 127.4s (27.2s) | 24.7s / **25.5s** | 24.7s | 132.4 MiB | 117.7 ms | 153.2 ms | 9.0 ms |
| **`no-lto-inc`** | `opt=3, lto=false, inc=true (cgu=256/deps16), debug=line-tables` | *(seeded)* (25.8s) | 6.0s / **6.0s** | 5.3s | 132.1 MiB | 94.0 ms | 94.9 ms | 4.2 ms |
| **`no-lto-inc-opt2`** | `opt=2` (`deps=3`), `lto=false, inc=true, debug=line-tables` | 96.8s (24.3s) | 6.0s / **5.7s** | 5.0s | 131.0 MiB | 104.2 ms | 103.1 ms | 4.2 ms |
| **`no-lto-inc-nodebug`** | `opt=3, lto=false, inc=true (cgu=256/deps16), debug=false` | 101.0s (20.5s) | 5.5s / **3.7s** | 3.3s | 29.0 MiB | 115.8 ms | 76.8 ms | 3.5 ms |
| **`dev-default`** | `opt=0, lto=false, inc=true (cgu=256), debug=full` | 58.0s (20.6s) | 5.4s / **4.9s** | 4.3s | 316.8 MiB | **457.8 ms** | **526.5 ms** | **49.6 ms** |

*Note: Because benchmarks ran under `lowpri` over ~19 minutes, there is ~20–30% scheduling/frequency variance on the ~100 ms diff timings (e.g., `no-lto-inc-nodebug` measured faster on fuzzy move than plain histogram).*

## Conclusions & Chosen Configuration

- **`[profile.release]` uses `no-lto-inc`** (`incremental = true`, `debug = "line-tables-only"`, default `opt-level = 3`, `lto = false`, and `codegen-units` left unset so Cargo uses 256 CGUs for `contra` and 16 for dependencies):
  - Cuts 1-line release rebuild time from **122.8s → 6.0s (~20.5× faster)** while keeping `opt-level = 3` and `file:line` resolution in crash backtraces.
  - Lowering `contra` to `opt-level = 2` saves only ~0.3s on Edit #2 (0.0s on Edit #1), so keeping `opt-level = 3` is preferred.
  - Dropping `debug = "line-tables-only"` (`debug = false`) saves another ~2.3s per edit (3.7s) and ~103 MiB of binary size (29.0 MiB vs. 132.1 MiB), at the cost of losing `file:line` information in panic backtraces.
  - Across all `opt-level = 3` release profiles, diffing performance stays ~3.4×–14.2× faster than `dev` (`opt-level = 0`), and any difference from LTO / `codegen-units = 1` falls within normal scheduling noise.
- **`[profile.dist]` preserves `lto-thin-cgu1`** (`inherits = "release"`, `incremental = false`, `lto = "thin"`, `codegen-units = 1`) for distribution builds (`cargo build --profile dist`) where smaller binary size (~90 MiB) and maximum cross-crate optimization matter more than rebuild latency.
