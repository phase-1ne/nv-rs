---
id: translated-code
name: Translated code
paths:
  - "crates/engine-fallout-*/**"
  - "crates/engine-bs/**"
  - "crates/engine-gamebryo/**"
  - "crates/engine-havok/**"
  - "crates/engine-speedtree/**"
---

- Translated functions (`// Translated from <addr>`) must match FalloutNV.exe exactly, bugs included. Never suggest fixing faithful behaviour such as a missing null check; if something looks like a bug, ask whether the executable does the same instead.
- Translated functions must carry `// Translated from <addr> (decompiled, FalloutNV.exe 1.4.0.525)` above them.
- When a PR converts a translated function `fn_<addr>` to native, flag any remaining direct Rust calls to `fn_<addr>` that were not changed to `e.call(0x..., &args![...])`.
- Project-added fix-row helpers (not marked `Translated from`) are held to normal correctness and cleanup standards, and their fix rows are intentionally on in the default `fixes` preset and off in `vanilla`.
- Where a doc comment gives a field offset, its words must name the field at that offset in the struct layout, when the repository declares one.
