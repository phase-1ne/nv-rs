---
id: engine-tests
name: Engine tests
paths:
  - "crates/engine/tests/**"
---

- Flag any newly converted native address still listed as a plain call or stand-in (`translation_calls_plainly`, `goes_by_address`, `PLAIN`, `*_NOTED`, or `e.register(...)`, including via constants, tables, or loops); registering a stand-in at a newly native address panics `Diff::side`.
- When a PR removes stand-ins, verify affected tests still reach their branches with the real callee instead of early-returning over zeroed memory.
- Flag untested functions (all cases are `expect_stops`), unreached loops or branches, and batches with float functions that lack a `ROUNDING_BY_THREAD` case.
- Every `Diff` must list its own family and every family reached by `typed_call!` via `.family(...)`.
- For in-place vtable slot answers, verify a `Diff` with the family on exercises both the in-place arm and the vtable fallback arm.
- For functions with an extender hook point (`e.site`), verify a `Diff` runs the hook point with extenders on, not only off.
- Check every fixture can actually fail:
  - `Engine::vcall` hands stand-ins `[this, args...]`, so the first argument after `this` is `a[2]`.
  - Do not put test assertions inside callbacks during `expect_stops` (matching panics on both sides pass silently); record values and assert after `.run()`.
  - Fill `this` and new allocations with a non-zero pattern (`0x6b6b6b6b`), keep writes within allocated bounds, and use distinct, asymmetric, boundary (`<` vs `<=`), and cancelling float inputs (e.g., `(2^31, -2^31, 1 + 2^-23)`) plus non-exact inputs that distinguish 24-bit and 53-bit rounding.
  - Do not leave loop counts at 0; assert callee call counts inside loops.
  - Vary stand-in return values across seeds so seeds do not all take the same early exit, and copy required exe `.rdata` constants instead of leaving them `0.0`.
  - Compare all written stack/memory state and call logs; do not model an embedded array as a separate pointer.
  - Reach tests must run on the `Diff`'s own seeds and check each branch individually, not only total counts.
  - Test the game function or call site, not an internal helper alone.
  - Apply `allow_nan_payloads` only to individual float `Diff`s that need it, never file-wide (it hides sentinel words like `-1`).
- Shared test state must be serialized or thread-local.
