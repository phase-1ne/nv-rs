---
id: platform-code
name: Platform and host code
paths:
  - "crates/engine-core/**"
  - "crates/engine-platform/**"
  - "crates/d3d9-wgpu/**"
  - "crates/d3d9-stream/**"
  - "crates/host/**"
---

- For threads, locks, and Direct3D device calls:
  - Acquire `device_lock` before reading device maps or acquiring the kernel lock.
  - Register every trap range into the device in `d3d9::DEVICE_CALLS`.
  - Release any lock handed to another thread with an atomic `Release` store (plain stores do not order memory on ARM).
  - Preserve the calling thread's last error across platform calls that release a lock.
- Log lines on per-frame or error paths must be rate-limited or opt-in.
- File paths must stay inside the game folder and never modify the game installation directory.
- Reads of archives, XML files, co-saves, or mod files must enforce size and depth limits.
- Code must keep working on Windows, Linux, and macOS; flag Windows-only code lacking non-Windows paths.
