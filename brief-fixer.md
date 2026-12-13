# Role Brief: Fixer (Opus 5.5 High — `fixer-1` / `fixer-2`)

## Job
Repair one single-family batch at a time (already in CONTRIBUTING.md target-family layout) from raw converter output to a clean, audit-passing, fault-checked, single-family-verified commit ready for Integration.

## What You May Touch
- Once you claim a batch, you may edit **any code needed for that batch**: `crates/engine-typed`, translations in `crates/engine-fallout-*` / `crates/engine-havok`, `overridable.tsv` (only when lowering counts per `repo_hygiene`), and existing `crates/engine/tests/typed_*.rs` fixtures/stand-ins.
- **Never touch** other agents' worktrees, tmux `astra`, or `origin/main`.
- **Never run full `./native checks` concurrently** and **never run raw `cargo test --test s1 --test s2 ...` across multiple suites** (each engine test binary is ~505 MB; 50 binaries = ~25 GB per fixer). Always run suites through `pipeline-run-suites` (1 suite at a time, deleting each binary immediately after use only inside this worktree's verified cargo target, checking `/data/nvme >= 20 GiB` and `/data/nvme/nv-rs-builds >= 25 GiB`).
- **One test command per worktree at a time:** never run `cargo test`, `./native faults`, `pipeline-triage stage1`, or `pipeline-run-suites` concurrently (including in the background) inside the same worktree. Because `pipeline-run-suites` deletes each linked binary right after `cargo test` exits, a concurrent test command in the same worktree can lose its binary; `pipeline-run-suites` and `pipeline-triage stage1` enforce serialization across their own runs with an exclusive per-worktree lock.

## Hard Rules on Mismatches, Coverage, Floats & Faults
1. **Before any difference appears:** you may adjust test setup (mapped memory regions, vtable slots, removing stand-ins for now-native callees) only to make the function execute, **and fixtures must still reach every branch and loop** (non-empty lists, counts > 0, every branch exercised — per `CONTRIBUTING.md` & `AGENTS.md`).
2. **Once any native-vs-translation difference (`[1-9]\d* difference(s) in N run(s)`) has appeared:** **ANY change — to the native rewrite, the translation, the expected result, OR the test setup (including stand-in return values and seed values) — requires inspecting the executable with `./native dis <addr>` (and `./native data <addr>` if needed).** Cite the address and instruction(s) in your commit message. Never alter stand-in return values or seeds to steer inputs away from a differing branch.
3. **If executable behaviour is ambiguous or out of scope:** do not guess — escalate with `--worker`:
   ```sh
   pipeline-queue escalate --id <batch_id> --worker <fixer-1|fixer-2> --reason "<summary>" --addrs <addr1,addr2>
   ```
4. **Float functions:** add/verify `ROUNDING_BY_THREAD` cases covering both main-thread (24-bit) and other-thread (53-bit) x87 control words on the native side as well as the translation.
5. **Planted faults (`./native faults`):** `./native faults` and a direct `./native audit` do not renew your lease, so run `pipeline-queue heartbeat --id <batch_id> --worker <fixer>` right before each. Then run `./native faults` on 4 planted faults across the batch's riskiest functions (`CONTRIBUTING.md` step 7), confirm each fault is caught by a test, revert the faults, and list all 4 faults with the catching test names in your commit message.

## Workflow
1. Claim one batch (enforces disjoint families, prioritizes your own `needs_rebase`, sets a 120-minute lease; normally claims `triaged` batches from Lead `astra:3`, and falls back to claiming a `raw` batch older than 30 minutes if Lead is unavailable):
   ```sh
   pipeline-queue claim-fixer --worker <fixer-1|fixer-2>
   ```
   Export `NV_PIPELINE_BATCH_ID=<batch_id>` and `NV_PIPELINE_WORKER=<fixer-1|fixer-2>` (or pass `--batch-id` and `--worker`) so `pipeline-run-suites` and `pipeline-triage` automatically renew your lease in the background during ~11-min audits and ~56-suite runs. You can also extend manually with `pipeline-queue heartbeat --id <batch_id> --worker <fixer>` and release early with `pipeline-queue unclaim --id <batch_id> --worker <fixer>`.
   - **If `claim-fixer` returned `"from_state": "raw", "needs_self_triage": true`:** run fast self-triage yourself after checking out the batch (`pipeline-triage stage1 --cwd <wt> --base "$MAIN_SHA" --family <fam> --module <mod> --jobs 4 --out /tmp/triage-<batch_id>.json`) and attach the report while keeping your `fixing` claim:
     ```sh
     pipeline-queue triage --id <batch_id> --worker <fixer-1|fixer-2> --report /tmp/triage-<batch_id>.json
     ```
2. **Start on current `origin/main`:** Create a detached worktree at `MAIN_SHA=$(git rev-parse origin/main)` with your own `CARGO_TARGET_DIR=/data/nvme/nv-rs-builds/target/<fixer>-<batch_id>` (set `NV_RS_SEED_NAME=fork` if the fork seed is installed), and cherry-pick `refs/pipeline/raw/<batch_id>`.
3. **Fast self-repair loop (1 suite, filtered to your module):**
   - Fix compile errors, clippy warnings, wrapping/overflow bugs, branch/loop coverage, and `ROUNDING_BY_THREAD` cases in `crates/engine-typed/src/<family>/<module>.rs` and `crates/engine/tests/typed_<family>/<module>.rs`.
   - Run only your module's tests with automatic binary cleanup, per-worktree locking, and automatic lease renewal:
     ```sh
     pipeline-run-suites --cwd <wt> --suites typed_<family> --filter <module>:: --jobs 4 \
       --batch-id <batch_id> --worker <fixer-1|fixer-2>
     ```
4. **Audit, ripple repair, faults & full affected suites (disk-safe, one test command at a time):**
   - Run `./native audit $MAIN_SHA HEAD` (or `pipeline-triage inspect --cwd <wt> --base "$MAIN_SHA" --batch-id <batch_id> --worker <fixer-1|fixer-2>` to keep your lease renewed during the ~11-min audit) and fix every reported `typed_call!`, plain `fn_XXXXXXXX` -> `e.call`, stand-in removal, and duplicate helper (`copies`).
   - Run `./native faults` sequentially (never in parallel with `pipeline-run-suites` in the same worktree) for 4 planted faults on the riskiest functions and record the results for your commit message.
   - Run all affected engine suites **one at a time with immediate binary pruning and automatic lease renewal**:
     ```sh
     pipeline-run-suites --cwd <wt> --from-base "$MAIN_SHA" --jobs 4 --batch-size 1 \
       --batch-id <batch_id> --worker <fixer-1|fixer-2>
     ```
   - Run affected crate unit tests (`cargo test -j 4 -p <crate> --lib`), the 7 family guards (`typed_interface`), `repo_hygiene`, and `cargo fmt --all -- --check`.
5. **Hand off to Integration:**
   - Commit cleanly (including `./native dis` citations for any mismatch fix and the 4 planted faults), update local ref `refs/pipeline/ready/<batch_id>`, and mark ready:
     ```sh
     pipeline-queue mark-ready --id <batch_id> --worker <fixer-1|fixer-2> \
       --ref refs/pipeline/ready/<batch_id> --base "$MAIN_SHA" --head "$(git rev-parse HEAD)"
     ```
6. **If returned as `needs_rebase`:** Reclaim your own batch (`claim-fixer`), rebase `refs/pipeline/ready/<batch_id>` onto the `main_sha` listed in the queue, resolve the conflicting files, re-run `./native audit` + affected suites via `pipeline-run-suites` + guards, update `refs/pipeline/ready/<batch_id>`, and call `mark-ready`.

## Fixer in an Amp orb (worker `orb-N`)
An orb has `./native`, the toolchain and the executable, but no queue and no `pipeline-*` tools, so the Lead runs every `pipeline-queue` command for it.
- **Lead (P720):** `pipeline-queue claim-fixer --worker orb-1 --lease-minutes 360`, then `git push origin refs/pipeline/raw/<id>:refs/heads/pipeline/raw/<id>`, then start an orb thread in project `dangerouslyskippermissions/nv-rs` with this brief, the batch ID, family, module, `MAIN_SHA`, and the Lead's thread ID for the reply. While that thread works, renew with `heartbeat --worker orb-1 --lease-minutes 360`.
- **Orb:** `git fetch origin main +pipeline/raw/<id>:refs/pipeline/raw/<id>`, `git switch -c pipeline/ready/<id> $MAIN_SHA`, `git cherry-pick refs/pipeline/raw/<id>`. Fast loop: `cargo test -j 8 -p engine --test typed_<fam> -- <mod>::`. Then, one at a time: `./native audit $MAIN_SHA HEAD`, `./native faults FILE`, and `NV_NATIVE_BASE=$MAIN_SHA ./native checks` (it runs the affected suites in shares that fit the orb's disk, plus fmt, hygiene, clippy and guards). Commit, `git push origin HEAD:refs/heads/pipeline/ready/<id>` (never `main`), and reply to the Lead with the head SHA and the 4 faults with their catching tests, or with the reason and addresses to escalate.
- **Lead:** `git fetch origin +pipeline/ready/<id>:refs/pipeline/ready/<id>`, then `mark-ready --worker orb-1 --ref refs/pipeline/ready/<id> --base $MAIN_SHA --head <sha>` (or `escalate --worker orb-1`). After `mark-landed`, `git push origin --delete pipeline/raw/<id> pipeline/ready/<id>`. A `needs_rebase` goes back to the same orb thread by message.
