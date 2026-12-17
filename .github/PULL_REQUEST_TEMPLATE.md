<!--
Follow docs/PR_GUIDE.md when filling this out.
Title format (Conventional PR): <type>(<scope>)<!>: <description>  (no size/risk tags in the title)
Size labels (pick one): size/XS (<=25) | size/S (26-100) | size/M (101-350) | size/L (351-800) | size/XL (>800) lines excl. Cargo.lock
Risk labels (if applicable): breaking | hot-path | unsafe | security | release
-->

| Field | Value |
|---|---|
| **Size** | `size/XS|S|M|L|XL` (+X / -Y across N files, excl. `Cargo.lock`) |
| **Risk / Focus** | `Standard — low risk` *(or `breaking`, `hot-path`, `unsafe`, `security`, `release`)* |
| **Crates / Areas** | `...` |
| **Verification** | *1-line status summary (details below)* |

## Summary
- 

## Review Focus
- **Breaking / Important Changes:** None *(or describe exact wire/API/config/UX impact)*
- **Scrutinize Closely:**
  - `path/to/file.rs` — what to check, key invariant, or design trade-off
- **Safe to Skim:**
  - *(optional: mechanical edits, boilerplate, repetitive test fixtures)*

## Screenshots
<!-- Required for any UI change: attach before/after screenshots or each affected view, modal/sheet, theme, and viewport state. Omit this section (or write "N/A — no UI changes") for non-UI PRs. -->

## Invariants & Risk Checklist
<!-- Mark untouched items as N/A. For docs-only PRs, replace with a single "N/A — docs-only (no runtime invariants or code tests touched)" line. -->
- [ ] **Real-time audio safety:** no alloc, mutex, blocking, or async in `cpal` callbacks
- [ ] **GPU/video hot-path:** hardware path stays off CPU pixel loops & 3D render queue; `openh264` fallback still works
- [ ] **Latency & thread isolation:** voice beats video, stale video drops, heavy work stays off UI/tokio threads
- [ ] **`unsafe` hygiene:** every new/modified `unsafe` block has a clear `// SAFETY:` comment
- [ ] **Wire & API contracts:** incompatible `call-proto` changes bumped `PROTOCOL_VERSION` and updated `docs/PROTOCOL.md`; `CONTRACT:` boundaries respected
- [ ] **Test harness & pre-PR testing:** test harness updated for any new/changed behavior (or justified in `## Verification` if no behavior changed), and all changes properly tested before opening the PR
- [ ] **UI visual testing & screenshots:** visually verified across affected screens/modals, themes, and viewport sizes before opening the PR, and screenshots of what changed are attached in `## Screenshots` *(mark `N/A` for non-UI PRs)*
- [ ] **Docs updated:** `docs/`, `README.md`, or `AGENTS.md` updated if architecture, protocol, performance rules, or shipped scope changed

## Verification
- Tests / harness updates added:
- Commands run and results:
- Manual / visual testing (if applicable):
- Not tested / known gaps:

## Follow-ups / Out of Scope
- *(optional — remove if none)*
