# AGO Launcher / M2TWEOP Rust Port Agent Context

## Mission
Build a source-faithful Rust implementation of EOP/M2TWEOP as a cross-platform runtime for Windows, Linux, and macOS. macOS/Apple Silicon is the immediate validation target because AGO currently crashes in the native/Feral Medieval II app without EOP behavior.

This is **not** a DLL-to-Mach-O conversion project and not an EOP-removal project. Upstream EOP source is the behavior oracle; Rust is the replacement implementation.

## Primary Context Files
- `docs/m2tweop-rust-port.md` — current spec, constraints, implemented contract slice, and verification commands.
- `docs/m2tweop-dependency-surfaces.md` — upstream dependency surfaces that likely need Rust/source-faithful compatibility work.
- `docs/m2tweop-end-to-end-prompt.md` — fresh-session prompt for continuing the cross-platform Rust EOP implementation.
- `tools/ago-eop-contract/` — AGO-specific audit/contract manifest CLI.
- `tools/m2tw-macos-probe/` — read-only x86_64 Feral Mach-O probe for command/hook anchors.
- `crates/m2tweop-rs/` — source-faithful Rust runtime crate.
- `crates/m2tweop-macos/` — x86_64 macOS/Feral in-process `cdylib` boundary for the Rust runtime.
- `/tmp/M2TWEOP-library` — local upstream source checkout when present.

## Source-Driven Rules
- Treat `https://github.com/EOP-Labs/M2TWEOP-library` as the primary source for EOP behavior.
- Treat DirectX-Wrappers, Dear ImGui, sol2, and sol2_ImGui_Bindings as dependency compatibility surfaces, not black boxes that can be ignored.
- Renderer direction: current macOS/Feral Steam app is Metal-first but Mach-O `x86_64`, so injected/in-process hooks must be built for `x86_64-apple-darwin` even on Apple Silicon; Windows classic is D3D9/proxy-first; Linux is split into native/Feral OpenGL-style and Proton D3D9→DXVK/Vulkan paths, with D3D9 interception likely more faithful under Proton.
- macOS repro: `open -n <Medieval II Total War.app> --args --features.mod=mods/AGO_V3` produced a translated x86_64 `EXC_BAD_ACCESS` / `SIGSEGV` at `0x8` before useful game logs were written. Treat this as process/backend evidence, not yet proof of the exact missing EOP API.
- macOS runtime artifact: `crates/m2tweop-macos` builds `libm2tweop_macos.dylib` for `x86_64-apple-darwin`, exports C ABI probe symbols, and has a dyld load marker. Use `scripts/m2tweop-macos-inject.sh --smoke` for local smoke tests.
- macOS hook mapping artifact: `tools/m2tw-macos-probe` scans the installed Feral Mach-O without launching it. Current local probe finds x86_64 plus all required command anchors and reports `ReadyForAddressMapping`.
- Live Feral/launcher tests should be done sparingly and batched. Do not repeatedly launch the game for one-off checks when local/unit/smoke verification can answer the current question.
- Before implementing an EOP API, inspect the upstream export and implementation (`@function`, `set_function`, C++ helper body) and record the source path/line in the Rust contract registry.
- Preserve exact Lua paths, argument shapes, return behavior, and missing-value conventions.
- For any Rust crate, OS API, Lua binding, Mach-O/ELF/PE hook, or platform-specific implementation choice, verify current official/upstream documentation before coding.

## Build-System Direction
- Buck2 is the preferred long-term build orchestrator for the cross-platform, multi-language EOP runtime.
- Cargo remains the canonical working verifier until Buck2 targets reproduce the same Rust tests.
- Do not remove or bypass Cargo verification when adding Buck2; prove parity with `buck2 test` first.
- Source-check Buck2 rules against `https://buck2.build/docs/` before adding `.buckconfig`, `BUCK`, toolchain, or Starlark files.
- Keep build targets aligned with stable interfaces: runtime library, contract/audit CLI, extractor CLI, platform backend crates/modules, and tests.

## Implementation Boundaries
- Do not expose a partial EOP runtime as a playable AGO launch path.
- Native-hook-required APIs must fail explicitly (`NativeHookRequired`) until the backend exists; do not fake-stub behavior that AGO scripts depend on.
- `crates/m2tweop-rs/src/backend.rs` contains the first concrete native seam: `GameBackend::script_command`. The default `NoopGameBackend` must remain safe/explicitly unavailable until a real platform hook exists.
- Keep platform-specific behavior behind explicit backend boundaries (`windows`, `linux`, `macos`), not scattered through contract code.
- Keep AGO audit taxonomy in `tools/ago-eop-contract`; the generic runtime must remain EOP-shaped, not AGO-shaped.
- Treat model-backed state as a seeded Rust representation of source-visible game tables, not proof that native game memory hooks exist.
- `M2TWEOP.copyFile` is trusted-script host I/O and can overwrite files; do not route untrusted user input into it.
- Never destructively edit the Steam install or extracted 27 GiB mod tree without explicit user authorization.
- Prefer additive, testable Rust slices over large rewrites.

## Verification Commands
Use external target dirs to avoid polluting the repo:

```sh
CARGO_TARGET_DIR=/tmp/m2tweop-rs-target cargo test --manifest-path crates/m2tweop-rs/Cargo.toml
CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo test --manifest-path crates/m2tweop-macos/Cargo.toml
CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo build --manifest-path crates/m2tweop-macos/Cargo.toml --target x86_64-apple-darwin --release
./scripts/m2tweop-macos-inject.sh --smoke
CARGO_TARGET_DIR=/tmp/m2tw-macos-probe-target cargo test --manifest-path tools/m2tw-macos-probe/Cargo.toml
CARGO_TARGET_DIR=/tmp/ago-eop-contract-target cargo test --manifest-path tools/ago-eop-contract/Cargo.toml
CARGO_TARGET_DIR=/tmp/ago-extractor-target cargo test --manifest-path tools/ago-extractor/Cargo.toml
git diff --check
```

Real AGO audit when the local mod/source are present:

```sh
MOD="$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"
CARGO_TARGET_DIR=/tmp/ago-eop-contract-target \
  cargo run --manifest-path tools/ago-eop-contract/Cargo.toml -- \
  audit "$MOD" --eop-source /tmp/M2TWEOP-library --max-examples 3
```
