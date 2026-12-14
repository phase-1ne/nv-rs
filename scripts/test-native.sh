#!/bin/sh
# Exercise the contributor commands in a small Cargo workspace.
set -eu
native=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)/native
repo=$(mktemp -d)
trap 'rm -rf -- "$repo"' EXIT
cd "$repo"
git init -q -b main
git config user.name Test
git config user.email test@example.invalid
git config commit.gpgsign false
mkdir -p crates/engine/tests/animation crates/engine-typed/src/animation crates/engine-core/data
printf '[workspace]\nmembers = ["crates/engine"]\nresolver = "2"\n' > Cargo.toml
printf '[package]\nname = "engine"\nversion = "0.1.0"\nedition = "2021"\n' > crates/engine/Cargo.toml
printf '00402000\t0\ttest\n' > crates/engine-core/data/overridable.tsv
cat > crates/engine-typed/src/animation/mod.rs <<'EOF'
entry!(0x0040_2000, existing());
fn caller(e: &mut Engine) {
    e.call(0x0040_2000, &[]);
    e.call(0x0040_3000, &[]);
}
EOF
cat > crates/engine/tests/animation.rs <<'EOF'
#[path = "animation/frame.rs"]
mod frame;
EOF
cat > crates/engine/tests/animation/frame.rs <<'EOF'
fn check(e: &mut Engine) {
    diff.family(&animation::ANIMATION);
    e.register_double(0x0040_1000, stub);
}
EOF
printf 'fn unrelated() {}\n' > crates/engine/tests/unrelated.rs
git add crates Cargo.toml
git commit -qm base
git update-ref refs/remotes/origin/main HEAD
printf 'entry!(0x0040_1000, animate());\n' >> crates/engine-typed/src/animation/mod.rs
git commit -qm conversion -- crates/engine-typed/src/animation/mod.rs

expect_failure() {
    if "$native" "$@" > result 2>&1; then
        echo "unexpected success: $*" >&2
        exit 1
    fi
}

expect_failure audit
grep -F '00401000 has a stand-in' result
grep -F 'animation/frame.rs:3' result
test "$("$native" suites)" = animation

printf 'fn check() {}\n' > crates/engine/tests/animation/frame.rs
expect_failure checks
grep -F 'Commit changes first' result
git commit -qm fixture -- crates/engine/tests/animation/frame.rs
"$native" audit
"$native" fmt

printf 'fn new_caller(e: &mut Engine) { e.call(0x0040_1000, &[]); }\n' >> crates/engine-typed/src/animation/mod.rs
git commit -qm caller -- crates/engine-typed/src/animation/mod.rs
expect_failure audit HEAD~1 HEAD
grep -F '00401000 is native: call it with typed_call!' result
grep -F 'in new_caller' result

printf '\n[profile.test]\ndebug-assertions = false\n' >> Cargo.toml
git commit -qm profile -- Cargo.toml
expect_failure checks
grep -F 'Remove debug assertion overrides from: Cargo.toml' result
