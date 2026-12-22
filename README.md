<p align="center">
  <img src=".github/media/logo-ranger-2.png" alt="nv-rs" width="160">
</p>

# nv-rs · Fallout: New Vegas in Rust

**We want to play vanilla New Vegas as if its engine had been written today.**

Load an old save, walk out of Goodsprings and pick up a quest where you left off. The dialogue,
timing, combat and music should feel familiar. If you play with mods, you should be able to
bring your load order along too.

This is the [community fork](https://github.com/phase-1ne/nv-rs) of
[slaterain’s nv-rs](https://github.com/slaterain/nv-rs). We’re working toward **one easy-to-install
release** with native 64-bit game memory, smooth frame pacing and full mod compatibility.
Those are release goals. **The community builds are for playtesting.**

[Try the playtest](#play-it) · [Report a bug](https://github.com/phase-1ne/nv-rs/issues/new?template=bug_report.yml) · [What comes next](#what-comes-next) · [Help out](#get-involved)

## Play it

You need your own legally obtained PC copy of **Fallout: New Vegas 1.4.0.525**. No game files
are included. The launcher keeps its saves and settings separate and leaves your original
installation alone. Back up your saves and use a test profile.

1. Open the [community releases](https://github.com/phase-1ne/nv-rs/releases) and read the notes for your build.
   Choose the package for **Windows x64**, **Linux x86-64** or **macOS on Apple silicon**.
   The source archives don’t contain a playable build.
   For the [18 December playtest](https://github.com/phase-1ne/nv-rs/releases/tag/playtest-2026-12-18.1),
   most native code had yet to be tried in play. At publication, the Windows package had
   been started under Wine only. Reports from Windows are especially useful.
2. Extract the package into its own folder outside the game installation. Follow the platform
   instructions in the release notes and the included `READ ME.txt`. Start `Play.exe` on
   Windows or `./nv-rs` on Linux and macOS.
3. Try a short route you know well. If something goes wrong, press **F12** to capture a report.
   [Report it to this fork](https://github.com/phase-1ne/nv-rs/issues/new?template=bug_report.yml)
   with the build from `BUILD.txt`, even if an older guide points you upstream.

The December 18 playtest predates the completed conversion. To try the current source, build with
`cargo build --profile play -p nv-viewer` and follow [Build and run](CONTRIBUTING.md#build-and-run).
For older builds published by slaterain, use the [upstream releases](https://github.com/slaterain/nv-rs/releases)
and [upstream issue tracker](https://github.com/slaterain/nv-rs/issues).

## Where it stands

Earlier builds ran quests, dialogue, combat, saving and loading. On 22 December 2026,
a scripted test of newer packages loaded a save, walked through a house and out into
Goodsprings, then saved and loaded again. It ran on
[one Linux PC](distribution/linux/READ%20ME.txt) and [one rented Mac](distribution/macos/READ%20ME.txt).
The Mac’s audio was still unverified.
We still need to compare full playthroughs with the original.

- **Rust conversion.** Every function in the [inventory](NATIVE-BATCHES.md) now has a native
  Rust implementation on `main`. We still need to verify how those functions work together in play.
- **Memory.** The program runs on a 64-bit host, but the engine still models the
  [game’s 32-bit address space](crates/engine-core/src/mem.rs). The 4 GiB ceiling remains.
- **Mods.** You can try `.esp` and `.esm` mods. The engine includes functionality from xNVSE,
  JIP LN NVSE and UI Organizer, plus JohnnyGuitar’s editor IDs and corrections to JIP LN’s
  co-save. It [doesn’t load external plugin DLLs](crates/nvse/src/commands/extender.rs).
  The launcher has a `--mod-manager` mode for [Mod Organizer 2 and Vortex](crates/nv-launcher/src/play/mod.rs)
  on Windows and [Amethyst](distribution/unix/play.sh) on Linux. Check each mod’s dependencies.

## What comes next

**First, make comparisons repeatable.** Build from a known revision. Run the same route in
the original game and nv-rs on the same hardware, with the same save and settings. Record what
happens, how long each frame takes and how memory use changes. Set limits for hitches and
memory growth before tuning.

In parallel, map the remaining 32-bit assumptions, the dependencies between engine systems
and the mods people actually use. Start the refactor with one subsystem and test its new
Rust interface before applying the pattern elsewhere.

| Before release | What we need to show |
| --- | --- |
| Maintainable code | Review the full tree, remove duplication and give each subsystem a small, tested interface in one application. |
| Third-party code | Trace and remove or replace embedded code, preserve the behaviour mods rely on and account for remaining dependencies in each package. |
| Vanilla fidelity | Compare a new game through the ending and DLCs, including quest choices, physics, visuals, sound and save continuity. Document intentional fixes. |
| Native 64-bit memory | Keep more than 4 GiB of live game data through travel, saving and reloading. |
| Full mod compatibility | Test real load orders, managers, scripts, extenders, original DLLs and companion save files. Record workarounds and untested cases separately. |
| Smooth play | Measure frame times and stalls during streaming, high-refresh play and long sessions, with and without mods. |

The same revision must pass these checks. Then we’ll test installation and rollback on Windows,
Linux and macOS. Co-op, VR and visual overhauls are outside this release.

## Get involved

- **Players** can [file a bug here](https://github.com/phase-1ne/nv-rs/issues/new?template=bug_report.yml).
  Include the build, OS, GPU, mods, steps, what the original does and what you saw instead.
  Redact names and local paths from diagnostics. Leave out game files, saves and recordings.
- **Mod authors** can [suggest a compatibility test](https://github.com/phase-1ne/nv-rs/issues/new?template=task.yml).
  Give us one mod, its version and dependencies, and a short action that proves it works.
  A script that needs to keep its state after a reload is a good example.
- **Developers** can [read the contribution guide](CONTRIBUTING.md), check
  [open issues](https://github.com/phase-1ne/nv-rs/issues) and send focused
  [pull requests](https://github.com/phase-1ne/nv-rs/pulls) against this fork’s `main`.
  [HANDOVER.md](HANDOVER.md) gives technical background on the inherited engine.

Join the [nv-rs Discord](https://discord.gg/pn5kjZJJxx) for discussion.
Please put reproducible problems on GitHub so others can follow them.

## How the engine was built

This is a reverse-engineering project. We study the original executable, translate its logic
into Rust and compare behaviour against the original game. We also use community research
and debug symbols as described in [LEGAL.md](LEGAL.md). **This is not a clean-room implementation.**

AI coding agents wrote most of the code. Contributors use source addresses, comparisons with
the original and regression tests to check the work. [The contribution guide](CONTRIBUTING.md#rules-for-game-code)
explains what evidence a change needs.

## Credits

Thanks to [slaterain](https://github.com/slaterain/nv-rs) for starting nv-rs and to everyone
who has contributed code, research, tests and reports to both repositories.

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

nv-rs is independent and unaffiliated with Bethesda Softworks, ZeniMax Media, Obsidian
Entertainment and Microsoft. Fallout and Fallout: New Vegas are trademarks of their respective
owners. The [GNU GPL v3 or later](LICENSE) covers contributors’ original work only.
See [LEGAL.md](LEGAL.md) for provenance, third-party notices and licence limits.
