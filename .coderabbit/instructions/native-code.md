---
id: native-code
name: Native code
paths:
  - "crates/engine-typed/**"
  - "crates/engine-core/src/typed/leaf.rs"
---

- Native code must match FalloutNV.exe exactly, bugs included. Never suggest fixing faithful behaviour such as a missing null check; if something looks like a bug, ask whether the executable does the same instead.
- Every native function must have `// Typed from <8-hex-addr>` directly above it and be registered with `entry!`.
- Callees that are already native must use `typed_call!(its_family::FAMILY, 0x..., ...)` unless the address is in `crates/engine-core/data/overridable.tsv`, which must always use `e.call`.
- Float-to-integer conversions must use `x87::fistp_chop`, never `as`. Multi-thread families use `native::Real` (or `f64` rounded to `f32` at original float stores); main-only families use `f32`.
- When answering a vtable slot in place (`slot_target(e, this, slot) == 0x...`) or calling a body directly instead of `e.vcall`, verify the address is in the family's in-place wrap-guard list in a form the guard can read.
- Keep every `e.site(...)`, `e.jip_patches()`, and `e.hook_users(...)` hook point at the same place as the translation.
- A fix row for a function that is already native in a default-on family belongs inside the native body behind the row's switch; flag registering a replacement over the native address.
- Flag relabels (functions that only wrap `e.call` to native siblings instead of using `typed_call!`) and modules that still call `x87_*` helpers while their comments claim native float math.
- Reuse a family's existing helpers instead of duplicating them in a new module.
- Doc comments naming calling conventions or control flow must be accurate (`CALL` + `RET` is not a tail call; `RET n` is not `cdecl`).
- Where a doc comment gives a field offset, its words must name the field at that offset in the struct layout, when the repository declares one.
