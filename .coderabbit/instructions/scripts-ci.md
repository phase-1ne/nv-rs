---
id: scripts-ci
name: Scripts and CI
paths:
  - "scripts/**"
  - ".github/**"
  - "distribution/unix/**"
---

- Shell scripts must work under `set -euo pipefail`, in macOS's bash 3.2 (no bash 4+ features like associative arrays, `mapfile`, or `${var,,}`), and on both case-sensitive Linux and case-insensitive macOS filesystems.
- Paths handled by scripts must stay inside the game or target directory.
- CI workflows and test runner scripts must fail on every error, timeout, and panic, and must not silently drop test cases or mask job failures (such as macOS failures inside a green run).
