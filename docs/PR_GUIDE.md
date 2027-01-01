# Pull Request Guide for Agents

Read this guide before opening or updating a pull request in `call-app`.

A PR exists to make human review **fast, focused, and high-signal**. Keep titles clean using Conventional PR format, apply GitHub labels for size and risk/focus, and use the PR body to direct the reviewer straight to what matters.

---

## 1. Before Opening a PR (Pre-Flight)

1. **Keep the PR scoped.** One clear goal per PR. Avoid drive-by refactors or running `cargo fmt --all` across untouched files.
2. **Continuously update the test harness:**
   - Treat the test harness as a living suite that must be kept up to date after every new feature, behavior change, or bug fix so it covers all or most of the project's functionality—do not leave new or modified behavior without test coverage.
   - Add or update tests where they belong: crate unit/integration tests, transport loopback tests (`crates/net/tests/loopback.rs`), pure logic tests (`crates/app/src/call/logic.rs`), and the screen-share quality/hardware video tests (`crates/video/src/quality/`, `crates/video/src/win/tests.rs`) when video or transport behavior changes.
3. **Thoroughly test all changes before opening the PR:**
   - All changes must be properly verified *before* opening a PR—never open a PR with untested code or defer verification until after review starts. This repo has no automated PR CI workflow (only `.github/workflows/release.yml` runs on `v*` tags and tests only `call-app`), so local pre-PR verification is the primary gate.
   - **Code, `Cargo.toml`, or workflow changes:** Run `cargo test --workspace` (and relevant `--release` tests or harnesses when touching audio, video, pacing, rate control, or transport). Perform targeted end-to-end or manual testing whenever behavior cannot be fully exercised by automated tests (e.g., UI flows, audio devices, hardware encode/decode, live calls via `--profile a` / `--profile b` or CLI `host`/`join`). Distinguish `#[ignore]` tests (like `crates/net/tests/online.rs`) from runtime hardware skips—never hide skips or fabricate passes.
   - **UI changes (mandatory visual testing):** Every PR that changes the UI *must* be visually tested before opening the PR. Inspect rendered screenshots or live views across all affected screens, modals/sheets, themes, and viewport sizes to catch alignment, sizing, clipping, overlap, and visual regressions—headless unit or layout tests alone are not enough. Capture screenshots of what changed so they can be included in the PR description (Section 4).
   - **Docs-only (`docs:`) changes:** Review the full diff and verify referenced file paths, symbol names, links, and commands against the repo. Note Rust tests as `not run (docs-only)`.
4. **Audit your diff.** Check for leftover debug logs, dead code, missing `// SAFETY:` comments on `unsafe` blocks, test coverage gaps, and docs (`docs/`, `README.md`, `AGENTS.md`) that need updating.
5. **Measure actual committed diff size** after committing your final changes, against the PR's actual base branch (refreshing the remote base ref first if stale, e.g. `git fetch origin`):
   ```powershell
   git diff --shortstat <base-ref>...HEAD -- . ':(exclude)Cargo.lock'
   ```
   Use the sum of `insertions + deletions` from this command (with `<base-ref>` typically `origin/main`, or your parent branch for stacked PRs) to pick the `size/*` label below. Do not estimate by feel. If you exclude any additional generated or binary paths, list every excluded path explicitly in the `Size` field.

---

## 2. PR Title Format (Conventional PR)

PR titles follow the **Conventional Commits / Conventional PR** schema:

```text
<type>(<scope>)<!>: <description>
```

- **Do not put size or risk tags in the PR title.** Those belong on the PR as GitHub labels (Section 3).
- `<type>` is required. Common types:
  - `feat` — new user-facing or crate capability
  - `fix` — bug fix
  - `perf` — performance or latency optimization
  - `refactor` — code restructuring without behavior change
  - `docs` — documentation, templates, or agent instructions
  - `test` — adding or updating tests only
  - `ci` / `build` — GitHub workflows, build config, dependencies
  - `chore` — maintenance or repo housekeeping
- `(<scope>)` is optional but recommended when changes focus on one area (e.g. `proto`, `net`, `audio`, `video`, `app`, `ui`, `cli`, `updater`, `release`, `docs`). Omit scope for repo-wide changes.
- `!` before `:` marks a **breaking change** (pair it with the `breaking` label).
- Keep the full title concise (≤ 72 characters).

### Title Examples

- `docs: Add PR review guide for agents`
- `feat(ui): Improve mute button tooltip and active state`
- `fix(video): Fix DXVA staging texture readback pitch`
- `feat(proto)!: Add multi-peer roster messages`
- `fix(updater): Verify SHA-256 before replacing binary`
- `perf(audio): Reduce jitter buffer drain allocations`

---

## 3. PR Labels (Size & Risk Tags)

Apply GitHub labels when opening or updating a PR so reviewers can triage size and risk at a glance in the PR list.

### Size Labels (Required — apply exactly one)

Measured by total changed lines (`insertions + deletions`) excluding `Cargo.lock` and any explicitly noted generated/binary fixtures:

| Label | Changed Lines | Guidance |
|---|---|---|
| `size/XS` | `≤ 25` | Trivial fix, typo, config tweak, one-liner |
| `size/S` | `26–100` | Focused bug fix or small contained change |
| `size/M` | `101–350` | Standard feature or moderate refactor |
| `size/L` | `351–800` | Large feature or multi-crate change — write a thorough **Review Focus** |
| `size/XL` | `> 800` | Split into smaller PRs when possible. If indivisible, explain why in **Review Focus** and provide a file-by-file review map |

### Risk & Focus Labels (Optional — apply all that apply)

Only add these when the criteria genuinely apply—do not dilute signal by tagging routine changes:

| Label | When to apply it |
|---|---|
| `breaking` | Incompatible wire change (`PROTOCOL_VERSION` bump), breaking config/CLI flag change, breaking `CONTRACT:` public API change between crates, or backwards-incompatible UX/updater change (also add `!` to the PR title) |
| `hot-path` | Changes that can affect real-time latency, CPU/GPU load, or bandwidth scheduling — including audio callbacks/DSP/jitter buffers, hardware or software capture/conversion/encode/decode, NV12 rendering, QUIC frame/datagram scheduling, and bitrate control (e.g. `crates/audio`, `crates/video`, `crates/net`, `crates/app/src/ui/video.rs`, `crates/app/src/call/media.rs`) |
| `unsafe` | Adds or modifies any `unsafe` block, raw pointer operation, or Win32/COM/D3D11/MF/WASAPI FFI boundary |
| `security` | Touches identity/keys, encryption/trust boundaries, ticket parsing, untrusted peer input validation, or auto-updater SHA-256/download verification |
| `release` | Changes `.github/workflows/release.yml`, versioning, build/packaging, or auto-updater release flow |

You may also apply standard repository labels when helpful (`bug`, `enhancement`, `documentation`).

### Applying Labels

- Apply labels right after opening the PR (e.g. `pull_request_update` with `addLabels`, or `gh pr create --label ...` / `gh pr edit --add-label ...`).
- If a PR's size tier or risk profile changes on later pushes, **remove stale labels** (`removeLabels` / `--remove-label`) so a PR never has two `size/*` labels at once.
- If a required label does not exist on the GitHub repository yet, note which labels could not be applied in your handoff rather than failing silently.

---

## 4. PR Description Structure

Follow [`.github/PULL_REQUEST_TEMPLATE.md`](../.github/PULL_REQUEST_TEMPLATE.md). Every PR body must include these sections in order:

### 1. Metadata Table (at the very top)

Gives the reviewer instant triage context before reading prose (keep `Verification` here to a single-line status summary; put exact commands and gaps in `## Verification`):

```markdown
| Field | Value |
|---|---|
| **Size** | `size/M` (+142 / -38 across 5 files, excl. `Cargo.lock`) |
| **Risk / Focus** | `hot-path`, `unsafe` *(or `Standard — low risk`)* |
| **Crates / Areas** | `call-video`, `call-app` *(or `docs`, `.github`)* |
| **Verification** | `cargo test --workspace` pass; manual 1440p GPU share pass |
```

### 2. `## Summary`

2–4 concise bullets covering:
- **What** changed and **why** (the problem or goal).
- High-level approach (not a file-by-file narration of the diff).

### 3. `## Review Focus` (Most Important Section)

Guide the reviewer's time explicitly, ordered from **highest risk to lowest risk**:

- **Breaking / Important Changes** *(include whenever `breaking`, `security`, `release`, or major behavior changes apply; omit or write `None` otherwise)*:
  - State the exact impact (wire compatibility, `PROTOCOL_VERSION`, config migration, user-facing behavior) and any rollout/compatibility caveats.
- **Scrutinize Closely**:
  - List the specific files/functions and *what* to check (e.g., `crates/video/src/win/decoder.rs` — verify `copy_planes` row pitch and `// SAFETY:` invariants on mapped staging surface; `crates/net/src/tasks.rs` — verify stale video stream reset cannot starve control messages).
  - Explicitly flag design trade-offs, assumptions, dependency additions/bumps in `Cargo.toml`/`Cargo.lock`, or areas where you are least certain.
- **Safe to Skim** *(optional)*:
  - Call out mechanical renames, boilerplate, or repetitive test fixtures so the reviewer can skim them quickly. Do not mark `Cargo.lock` as automatically safe to skim if dependencies were added, removed, or bumped in security-sensitive crates.

### 4. `## Screenshots` *(required for UI changes; omit for non-UI PRs)*

Mandatory for every PR that changes the UI (`crates/app/src/ui/` or any user-visible layout, rendering, theming, modal/sheet, or windowing change):

- Include screenshots showing what changed—before/after comparisons where helpful, or each affected view, modal/sheet, theme, and viewport size/state—so reviewers can judge visual readiness directly in the PR without building and running locally.
- For non-UI PRs, omit this section (or write `N/A — no UI changes`).

### 5. `## Invariants & Risk Checklist`

Check **only** what you actually verified. Mark untouched items as `N/A` (for docs-only PRs, collapse the section to a single `N/A — docs-only (no runtime invariants or code tests touched)` line; small code PRs still keep the checklist so `Test harness & pre-PR testing` is explicitly checked):

- `[x]` / `[ ]` / `N/A` **Real-time audio safety:** no alloc, mutex, blocking, or async in `cpal` callbacks
- `[x]` / `[ ]` / `N/A` **GPU/video hot-path:** hardware path stays off CPU pixel loops & 3D render queue; `openh264` fallback still works
- `[x]` / `[ ]` / `N/A` **Latency & thread isolation:** voice beats video, stale video drops, heavy work stays off UI/tokio threads
- `[x]` / `[ ]` / `N/A` **`unsafe` hygiene:** every new/modified `unsafe` block has a clear `// SAFETY:` comment
- `[x]` / `[ ]` / `N/A` **Wire & API contracts:** incompatible `call-proto` changes bumped `PROTOCOL_VERSION` and updated `docs/PROTOCOL.md`; `CONTRACT:` boundaries respected
- `[x]` / `[ ]` / `N/A` **Test harness & pre-PR testing:** test harness updated for any new/changed behavior (or justified in `## Verification` if no behavior changed), and all changes properly tested before opening the PR
- `[x]` / `[ ]` / `N/A` **UI visual testing & screenshots:** visually verified across affected screens/modals, themes, and viewport sizes before opening the PR, and screenshots of what changed are attached in `## Screenshots` *(mark `N/A` for non-UI PRs)*
- `[x]` / `[ ]` / `N/A` **Docs updated:** `docs/`, `README.md`, or `AGENTS.md` updated if architecture, protocol, performance rules, or shipped scope changed

### 6. `## Verification`

- List the tests or harness updates added for this change (or explain why none were needed, e.g., docs-only).
- List the exact commands executed *before* opening the PR and their real outcomes (pass/fail/ignored/skipped). For `docs:` PRs, list the doc checks performed and note `Rust tests not run (docs-only)`.
- For UI, audio, or screen-share changes, list manual and visual test steps performed (e.g., screens/modals, themes, and viewport sizes visually inspected for UI PRs; two local profiles `--profile a` / `--profile b`, `CALL_VIDEO_SOFTWARE=1`, or live hardware encode/decode).
- Explicitly state **what was not tested** (e.g., *"Not tested on AMD/Intel GPUs; `crates/net/tests/online.rs` (`#[ignore]`) not run"*).

### 7. `## Follow-ups / Out of Scope` *(optional)*

List intentionally deferred work or known limitations so reviewers do not spend time asking why something adjacent wasn't changed here.

---

## 5. Keeping the PR Up to Date

If review feedback or follow-up pushes change the PR's scope, behavior, visuals, breaking status, size tier, or risk profile, **update tests/harness if behavior changed, re-run verification (including visual UI checks), refresh `## Screenshots` whenever UI appearance changes, and update the PR title, GitHub labels (removing old `size/*` / risk labels), metadata table, `Review Focus`, and `## Verification` sections** to stay accurate.

---

## 6. After Opening the PR: Clean the Workspace Build Artifacts

Cargo never deletes old builds from `target/`, so it grows by tens of GB. Once the PR is open and its verification is done, run this from the checkout or worktree you used for the PR:

```powershell
cargo clean --workspace
cargo clean --workspace --release
```

- Run both: the first command only cleans `debug`. They delete this project's crates and keep compiled dependencies, so the next build stays fast.
- Clean only your own checkout, never another agent's worktree. Do not clean while a build, test, or `call-app.exe` from that `target/` is running; wait for it to finish.
- Skip this if you built nothing (e.g. docs-only PRs). Repeat it after follow-up pushes that rebuilt the project.

---

## 7. Complete Example PR (Illustrative)

**Title:**
`fix(video): Fix NV12 UV plane stride on DXVA staging readback`

**Labels:**
`size/M`, `hot-path`, `unsafe`, `bug`

**Body:**
```markdown
| Field | Value |
|---|---|
| **Size** | `size/M` (+118 / -34 across 3 files, excl. `Cargo.lock`) |
| **Risk / Focus** | `hot-path`, `unsafe` |
| **Crates / Areas** | `call-video` |
| **Verification** | `cargo test --workspace` pass (excl. `#[ignore]` tests); manual 1440p60 loopback pass |

## Summary
- Fixes green/shifted chroma artifacts on GPUs whose DXVA NV12 staging texture pads the Y plane height to a 32-pixel macroblock boundary.
- Reads the coded surface height from the D3D11 texture description (`Desc.Height`) when computing the UV plane offset instead of assuming `visible_height`.
- Adds a unit test covering padded Y/UV plane packing in `copy_planes`.

## Review Focus
- **Breaking / Important Changes:** None (wire format and public `call-video` API unchanged).
- **Scrutinize Closely:**
  - `crates/video/src/win/decoder.rs` (`Gpu::read_back`, `copy_planes`): verify UV slice offset calculation (`coded_height * row_pitch`) and bounds checks before the `unsafe` `slice::from_raw_parts` call.
  - `crates/video/src/win/decoder.rs`: verify the staging texture is still reused across frames (no per-frame GPU allocation introduced on the hot path).
- **Safe to Skim:**
  - `crates/video/src/win/decoder.rs` (newly added `tests::copy_planes_padded_height`): synthetic NV12 buffer fixture.

## Invariants & Risk Checklist
- `N/A` **Real-time audio safety:** no audio code touched
- [x] **GPU/video hot-path:** staging texture reuse preserved; `openh264` software fallback untouched and tested
- [x] **Latency & thread isolation:** decode remains on dedicated decoder thread; zero extra copies
- [x] **`unsafe` hygiene:** updated `// SAFETY:` comment explains mapped subresource lifetime and total byte-length bounds
- `N/A` **Wire & API contracts:** no `call-proto` or `CONTRACT:` changes
- [x] **Test harness & pre-PR testing:** added unit test `tests::copy_planes_padded_height`; ran workspace tests and manual loopback check before opening the PR
- `N/A` **UI visual testing & screenshots:** no UI changes
- `N/A` **Docs updated:** no architecture/protocol/performance contract changes

## Verification
- Tests / harness updates added: `tests::copy_planes_padded_height` in `crates/video/src/win/decoder.rs`
- `cargo test --workspace` — all non-ignored workspace tests passed (`#[ignore]` tests such as `crates/net/tests/online.rs`, `quality_matrix`, and `bench_1440p` were not run; hardware codec tests in `call-video` ran on local RTX 4070 Ti)
- Manual check: `cargo run --release -p call-app -- --profile a host --share 0` + `--profile b join <ticket>` on RTX 4070 Ti at 1440p60 — clean chroma, no frame drops
- **Not tested:** AMD AMF and Intel QSV decoders (only NVIDIA DXVA hardware available locally)
```
