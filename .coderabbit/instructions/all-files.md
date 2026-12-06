---
id: all-files
name: All files
---

- Ignore formatting, style nits, and Clippy lints; CI runs rustfmt and clippy.
- Comments must describe the code or game behaviour only. Flag references to PRs, batches, reviews, routes, mods, or tests; Ghidra auto-names (`FUN_...`, `DAT_...`, `LAB_...`); and local paths or usernames.
- Flag new comments that retell the code step by step. A comment should say only what the code cannot show: a reason, a limit, or a fact from the executable. Never flag the `// Typed from` and `// Translated from` markers, the `//!` header of a `mod.rs`, or `SAFETY` comments.
- Flag any new file under `docs/`, work logs, status lines, milestones, handoff notes, or `NATIVE-BATCHES.md` edited in a batch PR.
- Flag `Cargo.lock` changes without an updated `distribution/DEPENDENCY-LOCK.sha256`, `crates/host/data/game_ini.tsv` changes without an updated `distribution/nv-rs-sections.ini`, and unapproved new external crates.
- Flag any `unsafe` block without a `SAFETY` comment.
- When a fix changes one path or pattern, check whether sibling sites in the diff or file share the same address, constant, or call and were missed.
- Behaviour beyond original `FalloutNV.exe` 1.4.0.525 must live behind a fix row (`crates/host/src/fixes.rs` + `crates/host/data/game_ini.tsv`) that is off in `vanilla` and on in the default `fixes` preset. Do not flag default-on in `fixes` as an opt-in mistake.
- Any change behind an off-by-default switch must cost nothing when off: no traps, hooks, locks, allocations, or heap changes, and at most one cheap load on a hot path. It must also add no code to a generic helper with thousands of call sites, such as `Engine::with_stack`: a second call of its closure or a `catch_unwind` is copied into every call site. Do not flag helpers with few call sites, or helpers whose purpose is to catch a stop.
