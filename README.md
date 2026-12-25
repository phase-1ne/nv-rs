<p align="center">
  <a href="https://mojaveconservationinitiative.org/">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset=".github/media/mci-logo-dark.svg">
      <img src=".github/media/mci-logo.svg" alt="Mojave Conservation Initiative (MCI)" width="420">
    </picture>
  </a>
</p>

# nv-rs community fork

[![MCI website](https://img.shields.io/badge/MCI-website-b0472a)](https://mojaveconservationinitiative.org/)
[![MCI source code](https://img.shields.io/badge/MCI-source_code-b0472a?logo=github&logoColor=white)](https://github.com/phase-1ne/mojave-ci)
[![MCI Discord](https://img.shields.io/badge/MCI-Discord-5865F2?logo=discord&logoColor=white)](https://discord.gg/c4G6PZBrdK)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

> [!IMPORTANT]
> **Active development on this fork has stopped.** Everything on `main` is ready for upstream,
> [slaterain/nv-rs](https://github.com/slaterain/nv-rs), to adopt whenever they want. Our work
> continues in the **[Mojave Conservation Initiative (MCI)](https://github.com/phase-1ne/mojave-ci)**,
> and you're welcome to join us there.

nv-rs is Fallout: New Vegas rebuilt in Rust from the original game's code. slaterain started it.
In December 2026 this fork picked up the conversion to native Rust and carried it through to every
function in the game.

## Join us at MCI

MCI is building a native 64-bit Rust engine for Fallout: New Vegas. The aim is to preserve the
original game: it should run smoothly on a clean install, and your existing saves and mods should
keep working. MCI started from this fork, kept its history, and is independent of New Vegas Forever.

If you helped here, thank you. There's plenty left to do, and we'd love to have you along:

- **Play or make mods?** [Tell us](https://github.com/phase-1ne/mojave-ci/issues/new) how something
  behaves in the original game. A short, repeatable example helps even if you never build MCI.
- **Write code?** [Pick a task](https://github.com/phase-1ne/mojave-ci/issues?q=is%3Aissue%20is%3Aopen%20label%3A%22help%20wanted%22)
  and read the [contributor guide](https://github.com/phase-1ne/mojave-ci/blob/main/CONTRIBUTING.md).
  Work you already submitted to nv-rs doesn't need to be submitted again.
- **Just curious?** Say hello on the [MCI Discord](https://discord.gg/c4G6PZBrdK), look around
  the [website](https://mojaveconservationinitiative.org/) or explore the
  [3D map of the Mojave](https://mojaveconservationinitiative.org/map).

## For upstream

The work here is meant to be used. Upstream can merge `main` as it stands or take only the parts it
wants, and doesn't need to ask us first. As of 24 December 2026, `main` contains every commit on
upstream's `main`, and the history keeps each commit's author. This notice and the changes that go
with it are in commits of their own, so they're easy to leave out.

[HANDOVER.md](HANDOVER.md) covers the state of each part and the known gaps.
[CONTRIBUTING.md](CONTRIBUTING.md) explains how the code is built, checked and reviewed.

## Where it stands

- **Native code.** All 47,770 of the game's functions have a native Rust version. The
  [batch inventory](NATIVE-BATCHES.md) lists them by subsystem. Tests compare them with the
  original, but much of the newest code has had little time in play, so expect bugs.
- **Memory.** The program runs in 64 bits, but the game still uses its
  [original 32-bit address space](crates/engine-core/src/mem.rs), so the 4 GB limit remains.
- **Mods.** `.esp` and `.esm` mods load. xNVSE, JIP LN NVSE and UI Organizer are built in. Other
  plugin `.dll` files don't load.
- **Systems.** There are playtest builds for Windows, Linux and macOS on Apple silicon.

The [progress page](https://phase-1ne.github.io/nv-rs/) shows how the conversion went and who did it.

## Play it

The last build from this fork is the
**[23 December 2026 playtest](https://github.com/phase-1ne/nv-rs/releases/tag/playtest-2026-12-23.1)**
for Windows, Linux and macOS (Apple silicon). It's a test build. Its release notes list what was
tried and the known problems. You need your own copy of Fallout: New Vegas, version 1.4.0.525.

- **Windows:** extract the ZIP to a folder of its own (not Documents, AppData, Program Files or the
  game's folder) and double-click `Play.exe`.
- **Linux:** extract the archive in your home folder and start `./nv-rs`.
- **macOS:** unpack it, allow it once in Terminal (`xattr -dr com.apple.quarantine` and the
  folder), then start `./nv-rs`.

The launcher never changes your game, your saves or your settings: everything it writes stays in
its own folder. If something looks wrong, press F12 in the game to save a report and
[tell MCI about it](https://github.com/phase-1ne/mojave-ci/issues). Say that you ran the nv-rs
playtest. [Reporting bugs](CONTRIBUTING.md#reporting-bugs) says what to write down and what to
leave out.

To build from source, see [Build and run](CONTRIBUTING.md#build-and-run).

## How it was made

nv-rs was built almost entirely with AI coding agents, directed by people. The agents weren't
allowed to invent behaviour: game logic is translated from the original program, marked with where
it came from, and checked against the original's own code and recordings of the original game.

## Credits

Thanks to [slaterain](https://github.com/slaterain/nv-rs), who started nv-rs, translated the game's
program into Rust and laid the groundwork for everything here. Thanks also to everyone who sent
code, research, tests and bug reports to either repository.

nv-rs builds these mods in, translated into Rust from their published source and distributed as
their licences allow (each crate's `NOTICE` and every package carry the notices). No C++ of theirs
is included; one data file, UI Organizer's list of the UI mods it supports (`supported.txt`), is
included unchanged.

- **[xNVSE](https://github.com/xNVSE/NVSE)**, the New Vegas Script Extender: the original NVSE by
  Ian Patterson, Stephen Abel, Paul Connelly and Hugues LE PORS (ianpatt, behippo, scruggsywuggsy
  the ferret and hlp); xNVSE by korri123, cnf13, jazzisparis, Demorome and its contributors, with
  the code xNVSE carries from Algohol (entim) and the MT19937 generator (Makoto Matsumoto and
  Takuji Nishimura).
- **[JIP LN NVSE](https://github.com/jazzisparis/JIP-LN-NVSE)** by jazzisparis, with its game
  patches and the commands that began as the lutana NVSE plugin.
- **[UI Organizer](https://github.com/jazzisparis/UIO-User-Interface-Organizer)** by jazzisparis
  (Jef).
- **[JohnnyGuitar NVSE](https://github.com/carxt/JohnnyGuitarNVSE)** by carxt and its
  contributors: its editor ids and its corrections to JIP LN's co-save.
- The fixes preset's "No LOD Water" flag on The Strip, found by Aqua Performa's author.

The community decompilation [fnv_decomp](https://github.com/momusdigital/fnv_decomp) is read
alongside the game's program as a reference for names, types and logic.

## Legal and license

nv-rs is an independent project, not affiliated with or endorsed by Bethesda Softworks, ZeniMax
Media, Obsidian Entertainment or Microsoft. It contains no game files; you need your own legally
obtained copy of the game.

Original code is licensed under the [GNU GPL v3 or later](LICENSE). The licence covers only
original work. Fallout and Fallout: New Vegas are trademarks of their respective owners. Read
[LEGAL.md](LEGAL.md) for the full notice.
