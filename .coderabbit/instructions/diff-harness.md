---
id: diff-harness
name: Diff harness
paths:
  - "crates/engine-core/src/typed/diff.rs"
---

- Flag any change that silently reduces the number of cases existing tests run or loosens a comparison or gate.
- Every error, timeout, and panic in the harness must fail the test; never treat them as pass or inconclusive.
- Check NaN canonicalization and `allow_nan_payloads` carefully for `f32` vs `f64` word boundaries (e.g., do not apply `f64` quiet bits to the first word of a slice where no preceding low word exists) and ensure sentinel integers like `-1` are not masked away.
- Verify memory, stack, and call-log comparison optimizations still compare every written byte and call argument identically to the unoptimized path.
