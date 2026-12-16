# Porting-agent brief (shared by all parallel agents)

You are porting part of **9router** (JavaScript, Next.js) to idiomatic, production-grade Rust
in the crate at `C:\Users\MyBook Hype AMD\workarea\9router-rs` (the "main tree").
The unmodified reference lives at `C:\Users\MyBook Hype AMD\workarea\9router-rs\_reference_9router`.
It is the source of truth: re-read the exact JS before writing each function and match field
names, key ORDER of emitted JSON objects, defaults, edge cases, and error strings exactly.

## Read first
* `AGENTS.md` (engineering standards — mandatory), `IMPLEMENTATION_PLAN.md` (your milestone),
  `MIGRATION_AUDIT.md` §6 (scope decisions).
* `src/translator/mod.rs`, `src/translator/pipeline.rs`, `src/translator/state.rs`,
  `src/translator/concerns/mod.rs` (shared helpers already ported: truthy, js_string,
  js_stringify, safe_parse_json, collapse_text_parts, build_chunk, extract_text_content,
  encode/parse_data_uri, adjust_max_tokens, strip_anthropic_billing_header, finish_reason,
  reasoning, usage), `src/translator/schema.rs` (constants), `src/types.rs`, `src/registry/`.

## Isolated workspace (IMPORTANT)
Several agents work in parallel. Never edit or build in the main tree directly.
1. From the main tree run: `powershell -File scripts\agent-workspace.ps1 <your-name>`
   → creates `work\<your-name>\` (a copy of the crate). Work and build ONLY there.
2. In every shell before cargo: `. "C:\Users\MyBook Hype AMD\workarea\9router-rs\scripts\msvc-env.ps1"`
   (sets up the MSVC linker; the sandbox cannot auto-discover Visual Studio).
3. For the node parity scripts set
   `$env:NINEROUTER_REFERENCE_DIR = "C:\Users\MyBook Hype AMD\workarea\9router-rs\_reference_9router"`
   and run them from inside `work\<your-name>`.
4. The sandbox on Windows is flaky: if a command fails with `EPERM`, "failed to remove file",
   or similar transient file errors, simply re-run it (up to 3 times).
5. Use `cmd /c "cargo test ... 2>&1"` to avoid PowerShell treating cargo's stderr as errors.

## Parity workflow (golden fixtures)
* Add JSON cases to `tests/golden/cases/` (schema documented at the top of
  `scripts/parity/gen_golden.mjs`; see existing seed cases). Name them with your area prefix.
* Generate reference expectations:
  `node --no-warnings --import ./scripts/parity/register.mjs scripts/parity/gen_golden.mjs <filter>`
* Run the Rust side: `$env:GOLDEN_FILTER="<filter>"; cmd /c "cargo test --test golden 2>&1"`.
  Ids/timestamps are normalised automatically. Iterate until your cases match exactly.
* Cover: happy paths, tools/tool results, multimodal (images), thinking/reasoning, system
  prompts, empty/missing fields, odd inputs. Aim for 8–20 meaningful cases for your area.

## Rules
* Edit only the files you OWN (listed in your task). You may add NEW private helper modules
  under the directories you own; add their `mod` lines only in files you own. Do not change
  public function signatures of stubs you own (callers depend on them); you may add new pub
  functions. If you truly need a change in a file you do not own, message the lead with the
  exact change instead of making it.
* No `unwrap()/expect()/panic!()/todo!()/unimplemented!()` or panicking indexing in non-test code.
  Use `Value::get`, `as_*`, pattern matching. Tests may unwrap.
* `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings` and
  `cargo test --all-targets` must pass in your workspace (other agents' stubs may make some
  golden cases outside your area fail — only YOUR cases must pass; do not touch others').
* Add focused unit tests in your files (`#[cfg(test)] mod tests`).

## Delivery
When done: copy your owned files and your new golden `cases/*.json` + `expected/*.json` from
`work\<your-name>\` back into the main tree (same relative paths) with `Copy-Item -Force`.
Then reply to the lead with: files delivered, what is ported, any intentional deviations or
unported branches (with reason), test/clippy status, and any signature changes you requested.
