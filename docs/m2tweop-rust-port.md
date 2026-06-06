# Spec: Cross-platform Rust EOP reimplementation track

## Objective
Build a source-faithful Rust reimplementation path for EOP/M2TWEOP as a cross-platform runtime: Windows, Linux, and macOS are all first-class targets, with macOS/Apple Silicon as the immediate validation priority because AGO currently crashes in the native/Feral Medieval II app without EOP behavior.

The first deliverable is not a full EOP port. It is a contract/manifest CLI that turns AGO's real `eopData` config and Lua usage plus the upstream EOP source tree into an actionable Rust port backlog. AGO is the first compatibility target, not the only target for the Rust EOP implementation.

Per-game/per-mod runtime migration is a big-bang compatibility cutover: AGO cannot safely run with a half-EOP implementation because its Lua scripts expect the EOP API contract to exist at load time. Engineering work may be sliced behind tests, but each slice must preserve exact upstream Lua table/function contracts and a given launch path must switch atomically only after that consumer's required contract surface is complete.

## Tech Stack
- Rust CLI tools under `tools/`.
- Rust compatibility/runtime crates under `crates/`.
- Buck2 as the intended long-term build orchestrator once it can reproduce the current Cargo test surface.
- Upstream reference source: `https://github.com/EOP-Labs/M2TWEOP-library`.
- macOS in-process artifact: `crates/m2tweop-macos`, built as a Rust `cdylib` for `x86_64-apple-darwin`.
- Target mod tree: extracted AGO V3 install under the native macOS Medieval II `Medieval2Data/mods/AGO_V3` layout.

## Commands
- Build contract tool:
  `CARGO_TARGET_DIR=/tmp/ago-eop-contract-target cargo build --manifest-path tools/ago-eop-contract/Cargo.toml`
- Test contract tool:
  `CARGO_TARGET_DIR=/tmp/ago-eop-contract-target cargo test --manifest-path tools/ago-eop-contract/Cargo.toml`
- Test Rust EOP runtime slice:
  `CARGO_TARGET_DIR=/tmp/m2tweop-rs-target cargo test --manifest-path crates/m2tweop-rs/Cargo.toml`
- Build macOS x86_64 in-process runtime:
  `CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo build --manifest-path crates/m2tweop-macos/Cargo.toml --target x86_64-apple-darwin --release`
- Smoke-test macOS runtime without launching the game:
  `./scripts/m2tweop-macos-inject.sh --smoke`
- Smoke-test static hook probe + runtime address-mapping check without launching the game:
  `./scripts/m2tweop-macos-inject.sh --smoke --dry-run-hooks --runtime-check`
- Batched live no-op install/restore gate, only when several live assertions are ready:
  `./scripts/m2tweop-macos-inject.sh --dry-run-hooks --runtime-check --enable-live-hooks --launch-game --wait-runtime-check 45`
- Probe installed Feral Mach-O hook anchors without launching the game:
  `CARGO_TARGET_DIR=/tmp/m2tw-macos-probe-target cargo run --manifest-path tools/m2tw-macos-probe/Cargo.toml -- "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval II Total War.app/Contents/MacOS/Medieval II Total War"`
- Audit AGO:
  `CARGO_TARGET_DIR=/tmp/ago-eop-contract-target cargo run --manifest-path tools/ago-eop-contract/Cargo.toml -- audit "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3" --eop-source /tmp/M2TWEOP-library`
- Check Buck2 availability: `buck2 --version`
- Future Buck2 parity target: `buck2 test //...` once `.buckconfig`/`BUCK` targets exist and mirror the Cargo suites.

## Project Structure
- `tools/ago-eop-contract/` — Rust contract/manifest CLI for using AGO as the first EOP compatibility target.
- `tools/m2tw-macos-probe/` — read-only Feral Mach-O hook-anchor probe. It checks the current process architecture and command/script strings before live hook work.
- `crates/m2tweop-rs/` — source-faithful Rust EOP compatibility crate. The first slices implement exact-contract pure/stateful APIs and mark native-hook APIs as explicitly unavailable rather than fake-stubbing them.
- `crates/m2tweop-macos/` — x86_64 macOS/Feral in-process dynamic-library boundary. It exports stable C ABI probe symbols and records a dyld load marker before deeper hooks exist.
- `docs/m2tweop-rust-port.md` — this implementation track and source-backed constraints.
- `docs/m2tweop-dependency-surfaces.md` — dependency/API surfaces to reimplement or adapt source-faithfully.
- Future Rust EOP reimplementation modules should be added only after the contract manifest identifies the required API slice.

## Code Style
Use small data structures with serializable reports so text and JSON output share the same underlying analysis.

```rust
#[derive(Debug, Serialize)]
struct ApiUse {
    namespace: String,
    function: String,
    count: usize,
    examples: Vec<Example>,
}
```

## Testing Strategy
- Unit tests use temporary synthetic mod/source trees.
- Tests verify Lua API extraction, config flag detection, upstream source-marker detection, and verdict classification.
- Real AGO audit is a verification step, not a unit test, because the extracted mod is large and local-machine specific.
- Live Feral/launcher runs are expensive/noisy and should be batched sparingly. Repeated validation should prefer unit tests, clippy, read-only Mach-O probes, x86_64 disposable-host dyld smoke tests, and build inspection until several live assertions are ready.

## Boundaries
- Always: read-only audit of the AGO mod unless a future command explicitly writes into a separate output directory.
- Always: treat upstream EOP source as the behavior reference, not a binary conversion target.
- Always: design the Rust runtime for cross-platform backends (`windows`, `linux`, `macos`) instead of baking in Feral/macOS-only behavior.
- Always: keep Cargo verification until Buck2 proves equivalent `rust_test` coverage for the runtime and tools.
- Always: keep AGO-specific audit verdicts/categories out of the generic runtime API.
- Always: distinguish pure APIs, model-backed seeded state, trusted host I/O, and native-hook-required APIs.
- Always: API contracts must match upstream EOP Lua names, argument shapes, return behavior, and nil/error conventions where the source/docs define them.
- Always: any incremental Rust implementation slices must be contract-complete behind tests before being included in a launch attempt.
- Always: batch live Feral/launcher testing sparingly; prefer local unit tests, x86_64 smoke hosts, and build inspection until several live checks can be run together.
- Ask first: any destructive edits to the Steam install or extracted mod tree.
- Never: attempt in-place patching of the 27 GiB mod tree in this first increment.
- Never: expose a partial EOP runtime as a playable AGO launcher path.
- Never: claim a full native port exists until a Rust runtime passes real AGO launch tests.

## Success Criteria
- The CLI builds and tests pass.
- The CLI can scan AGO V3 and report EOP config, Lua API usage, Windows binary/source blockers, and a prioritized port verdict.
- The report is useful as the backlog for a source-faithful Rust EOP compatibility layer and can distinguish exact upstream contract matches from unresolved/mod-local calls.
- The Rust EOP runtime exposes exact upstream Lua contract paths for implemented functions and errors explicitly for native-hook-required functions.

## Target runtime seam
The next architecture gate is to turn this conceptual boundary into concrete Rust modules before broadening native-hook work:

- `ContractRegistry` / `FunctionContract` — source metadata and Lua API shape.
- `EopState` — seeded Rust representation of source-visible game tables such as string tables, culture/religion indexes, and script counters.
- `GameBackend` — native memory/command/render/campaign hooks supplied by platform adapters.
- `HostIo` — trusted-script filesystem operations such as `M2TWEOP.copyFile`.
- `EopRuntime` — validates Lua calls, updates `EopState`, and delegates backend-required behavior explicitly.

AGO audit taxonomy remains in `tools/ago-eop-contract`; it must not become the runtime abstraction.

## Dependency surfaces
EOP depends on Windows/D3D, ImGui, sol2, and ImGui Lua binding surfaces. The Rust port must either reimplement or adapt these surfaces with OS-specific backend choices; see `docs/m2tweop-dependency-surfaces.md`.

Renderer direction is backend-specific, not global:

- **macOS/Feral Steam install:** Metal-first. Local inspection shows the installed Feral app links Metal frameworks, ships `feral.metallib`, and contains `CMetal*`/`CMetalImGUI` symbols. The installed game process is **x86_64**, so in-process hooks must be built for `x86_64-apple-darwin` even on Apple Silicon. Native arm64 is only realistic for launchers/tools unless an arm64 game binary exists.
- **Windows classic install:** D3D9/proxy-first, matching the EOP/DirectX-Wrappers lineage.
- **Linux native/Feral:** separate OpenGL/SDL-style native backend candidate. Feral’s Linux readme confirms a Linux port and lists Mesa-era graphics requirements plus SDL/Mojoshader attributions; user runtime knowledge says this path uses OpenGL wrappers.
- **Linux Proton/Wine:** D3D9 interception remains the likely source-faithful boundary, with DXVK translating to Vulkan underneath. Do not implement a generic "Linux Vulkan" backend before proving Vulkan is the correct hook layer.

## macOS/Feral launch evidence

Local launch probe:

```sh
open -n "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval II Total War.app" --args --features.mod=mods/AGO_V3
```

Observed result:

- New Apple diagnostic report: `~/Library/Logs/DiagnosticReports/Medieval II Total War-2026-06-02-211417.ips`.
- New Feral crash report: `~/Library/Application Support/Feral Interactive/Medieval II Total War/CrashReports/Medieval II Total War 48441ef7c4f42a86.crash`.
- Process facts: `translated: true`, `cpuType: X86-64`, bundle `com.feralinteractive.medieval2`, app version `1.1.2`.
- Crash: `EXC_BAD_ACCESS` / `SIGSEGV`, `KERN_INVALID_ADDRESS at 0x8`; faulting frames are inside `Medieval II Total War`.
- Game log state: `~/Library/Application Support/Feral Interactive/Medieval II Total War/VFS/Local/logs/system.log.txt` was created but 0 bytes, so this reproducer crashes before useful script/system logging.

Do not overclaim this as solely an EOP failure yet. It proves the macOS/Feral + AGO launch path crashes and gives us the exact process/renderer/architecture target. It does not by itself prove which missing EOP API or native hook is the first fatal cause.

## Current implementation slice
Implemented in `crates/m2tweop-rs`.

Platform/backend planning slice:
- `platform::MacOsFeralProbe` classifies current Feral macOS runtime evidence.
- Current Mac plan resolves to `RendererBackendKind::MacMetal` and `x86_64-apple-darwin` in-process hook target.
- `platform::FeralLaunchCommand` preserves the native mod argument shape: `open -n <app> --args --features.mod=<mod>`.
- `platform::FeralDyldInsertLaunchCommand` preserves the batched injection command shape: `open -n --env M2TWEOP_MACOS_LOG=<log> --env DYLD_INSERT_LIBRARIES=<dylib> <app> --args --features.mod=<mod>`.

macOS runtime boundary slice:
- `crates/m2tweop-macos` builds `libm2tweop_macos.dylib` as a Mach-O x86_64 dynamic system library.
- Exported C ABI probes:
  - `m2tweop_macos_runtime_abi_version`
  - `m2tweop_macos_runtime_loaded`
  - `m2tweop_macos_runtime_name`
  - `m2tweop_macos_runtime_target_triple`
- The dyld load marker writes `loaded name=m2tweop-macos abi=1 target=x86_64-apple-darwin mod=<mod>`.
- The load path now initializes a `MacOsRuntime` around `EopRuntime<MacOsFeralBackend>` and writes a `runtime_ready` marker containing mod path, plugin path, game version, and `backend=macos-feral`.
- `MacOsFeralBackend` records script-command attempts as `native_hook_required backend=macos-feral hook=scriptCommand ...` before returning `NativeHookRequired`; it does not fake successful game hooks. A separate `MacOsScriptCommandBackendMode::CurrentProcessDiagnostic` now exists for future explicit in-process diagnostics, but the default runtime path remains `Disabled` and still returns `NativeHookRequired`.
- Verified in a disposable x86_64 host with `DYLD_INSERT_LIBRARIES`.
- Verified once in the actual Feral process: the dylib wrote its load marker before the known crash. Future live Feral/launcher checks should be batched sparingly.

macOS hook-probe slice:
- `crates/m2tweop-macos::MacOsHookProbe` parses the local Mach-O header/load commands and sections using Apple SDK constants (`MH_MAGIC_64`, `CPU_TYPE_X86_64`, `CPU_TYPE_ARM64`, `LC_SEGMENT_64`, `section_64`) and scans binary bytes for required command/script anchors.
- `tools/m2tw-macos-probe` runs that probe against the installed Feral executable without launching the game.
- Current local report:
  - architecture: `X86_64`
  - required command anchors: `6/6` (`set_event_counter`, `console_command`, `reset_display`, `message_collation_set`, `disable_shortcuts`, `call_object_shortcut`)
  - optional command anchors: `season`, `kill_faction`, `add_money`, `create_unit`
  - structural hook anchors: `5/5` (`N6SCRIPT17SET_EVENT_COUNTERE`, `N6SCRIPT15CONSOLE_COMMANDE`, `documentation/console_commands.txt`, `## MedievalShell console command listing ##`, `EnableConsoleShell`)
  - representative unslid VM string-anchor addresses:
    - `set_event_counter`: file offset `0x1c7e19c`, unslid VM address `0x101c7e19c`
    - `console_command`: file offset `0x1c7d653`, unslid VM address `0x101c7d653`
    - `N6SCRIPT17SET_EVENT_COUNTERE`: file offset `0x1b68a52`, unslid VM address `0x101b68a52`
    - `N6SCRIPT15CONSOLE_COMMANDE`: file offset `0x1b6f8d2`, unslid VM address `0x101b6f8d2`
  - representative candidate RIP-relative xrefs in `__TEXT,__text`, annotated with `LC_FUNCTION_STARTS` ranges and conservative x86_64 instruction classification:
    - `set_event_counter`: `lea rsi, [rip+disp32]` (`opcode=488d35`), instruction `0x100118711`, displacement `0x100118714`, function range `0x100118160..0x100118c10`, offset `0x5b4`
    - `reset_display`: `lea rax, [rip+disp32]` (`opcode=488d05`), instruction `0x1004db59a`, displacement `0x1004db59d`, function range `0x1004da410..0x1004dd0e0`, offset `0x118d`
    - `message_collation_set`: `lea rax, [rip+disp32]` (`opcode=488d05`), instruction `0x1004db9f5`, displacement `0x1004db9f8`, function range `0x1004da410..0x1004dd0e0`, offset `0x15e8`
    - `disable_shortcuts`: `lea rsi, [rip+disp32]` (`opcode=488d35`), instruction `0x1006f12e5`, displacement `0x1006f12e8`, function range `0x1006f0e50..0x1006f1480`, offset `0x498`
    - `call_object_shortcut`: `lea rsi, [rip+disp32]` (`opcode=488d35`), instruction `0x1006f1297`, displacement `0x1006f129a`, function range `0x1006f0e50..0x1006f1480`, offset `0x44a`
    - `documentation/console_commands.txt`: `lea rsi, [rip+disp32]` (`opcode=488d35`), instruction `0x1000fb19e`, displacement `0x1000fb1a1`, function range `0x1000fa3e0..0x1000fb460`, offset `0xdc1`
  - nearby `call rel32` target groups after those string xrefs:
    - target `0x1002bf6b0`, hits `20`, anchors `add_money`, `call_object_shortcut`, `create_unit`, `disable_shortcuts`, `set_event_counter`. This is the strongest current candidate for a command-name registration helper.
    - target `0x1004c27a0`, hits `5`, anchors `add_money`, `create_unit`, `kill_faction`, `message_collation_set`, `reset_display`. This is the strongest current candidate for a console/table-entry registration helper.
    - target `0x1004c2bc0`, hit `1`, anchor `documentation/console_commands.txt`, immediately bridges to the function containing `## MedievalShell console command listing ##`.
  - candidate helper-body summaries from the latest read-only probe:
    - `0x1002bf6b0`: function range `0x1002bf6b0..0x1002bf780`, file offset `0x2bf6b0`, byte length `0xd0`, string xrefs `0`, internal relative calls `5`, register moves `8`, argument memory accesses `0`. Representative moves: `rbx<-rdx` at `0x1002bf6bf`, `r15<-rsi` at `0x1002bf6c2`, consistent with saving handler/code target and command-name arguments for later work.
    - `0x1004c27a0`: function range `0x1004c27a0..0x1004c2940`, file offset `0x4c27a0`, byte length `0x1a0`, string xrefs `0`, internal relative calls `4`, register moves `9`, argument memory accesses `15`. Representative body evidence from `/tmp/m2tw-macos-probe-helper-body-report.txt`: `rbx<-rdi` at `0x1004c27b1`, read `arg1/rdi + 0xc` at `0x1004c27b8` (`8b570c`), read `arg2/rsi + 8` at `0x1004c27c7` (`4c8b6608`), then multiple reads/writes through `rbx` as the tracked `arg1` alias.
    - `0x1004c2bc0`: function range `0x1004c2bc0..0x1004c2de0`, file offset `0x4c2bc0`, byte length `0x220`, string xrefs `4` (`battle`, `campaign`, `battle_ed`, `campaign_ed`), internal relative calls `24`. The helper-body scanner also sees repeated `rbx` memory reads after `rbx<-rdi`, which supports treating it as another table/dispatcher helper but not yet as an EOP hook target.
  - candidate argument-flow summaries from the latest read-only probe (`/tmp/m2tw-macos-probe-signature-report.txt`):
    - Calls into `0x1002bf6b0` have direct AMD64 psABI setup evidence: the command-name string is loaded with RIP-relative `lea` into `rsi` (`arg2`) and a handler/code target is loaded into `rdx` (`arg3`) before the helper call; later table registrations also show `rdi` (`arg1`) as a `__DATA,__common` slot. Examples include `set_event_counter`, `create_unit`, `add_money`, `disable_shortcuts`, and `call_object_shortcut`.
    - Calls into `0x1004c27a0` still show `direct_args=0` for direct string loads, but the argument-setup pass now validates conservative helper-call shape: `rdi` (`arg1`) is moved from `rbx` immediately before the helper, while `rsi` (`arg2`) is either loaded as a RIP-relative `__DATA,__common` table-base pointer (`reset_display`, `message_collation_set`, `kill_faction`, `create_unit`) or moved from `rbx` for the `add_money` variant; `add_money` also moves `r14` into `rdx` (`arg3`).
    - The staged/table-entry pass records the table content passed to that helper: command strings are loaded with `lea rax, [rip+cstring]`, written with `mov [rip+slot], rax`, grouped with adjacent description/numeric/register fields, then followed by the helper call. Current installed-binary examples:
      - `reset_display`: call site `0x4db5ca`, `arg1=rdi<-rbx`, `arg2=rsi->0x103a84c20`, base slot `0x103a84c28`, `field+0` command, `field+8` description, `field+0x10` local register store `rax=-4294967281`.
      - `message_collation_set`: call site `0x4dba28`, `arg1=rdi<-rbx`, `arg2=rsi->0x103a84dc0`, base slot `0x103a84dc8`, `field+0` command, `field+8` description, immediates `field+0xc=3`, `field+0x10=-1`.
      - `kill_faction`: call site `0x4dc2c7`, `arg1=rdi<-rbx`, `arg2=rsi->0x103a850e8`, base slot `0x103a850f0`, `field+0` command, `field+8` description, immediates `field+0xc=2`, `field+0x10=-1`.
      - `add_money`: call site `0x4da848`, `arg1=rdi<-rbx`, `arg2=rsi<-rbx`, `arg3=rdx<-r14`, base slot `0x103a846c8`, `field+0` command, `field+8` description, `field+0x10` local register store `r15=-4294967278`.
      - `create_unit`: call site `0x4da99c`, `arg1=rdi<-rbx`, `arg2=rsi->0x103a84740`, base slot `0x103a84748`, `field+0` command, `field+8` description, `field+0x10` register store `r15` with no local `movabs` constant in the current scan window.
    - The staged scanner deliberately invalidates a pending register string load when a later `lea`/load into the same register cannot be previewed as a safe C string, so it does not reuse stale command-name evidence across overwritten `rax` values.
  - native hook plan from `/tmp/m2tw-macos-probe-hook-plan-report.txt`: `ReadyForShimDesign` with 2 high-confidence helper signatures:
    - `0x1002bf6b0` as `CommandRegistration`: `arg1=rdi` registration context, `arg2=rsi` command-name C string, `arg3=rdx` handler/function target; evidence counts `CallsiteCommandNameArgument=20`, `CallsiteHandlerArgument=20`, plus helper-body saves from `rsi` and `rdx`.
    - `0x1004c27a0` as `ConsoleTableRegistration`: `arg1=rdi` console context, `arg2=rsi` table base/cursor, `arg3=rdx` variant payload when present; evidence counts `CallsiteTableEntries=5`, `CallsiteRdiFromRbx=5`, `CallsiteRsiTableBase=4`, plus helper-body reads from `arg1+0xc` and `arg2+8`.
  - dry-run patch plan from `/tmp/m2tw-macos-probe-dry-run-patch-report.txt`: `ReadyForDryRunOnly` with 2 function patches using a 12-byte `movabs rax, imm64; jmp rax` patch encoding:
    - `0x1002bf6b0`: file offset `0x2bf6b0`, overwrite length `15`, relocated whole-instruction count `7`.
    - `0x1004c27a0`: file offset `0x4c27a0`, overwrite length `12`, relocated whole-instruction count `6`.
  - trampoline relocation plan from `/tmp/m2tw-macos-probe-trampoline-report.txt`: `ReadyForRuntimeShimResolution` with 2 non-patching trampoline plans:
    - `0x1002bf6b0`: relocates the 15-byte prologue, appends a return jump to `0x1002bf6bf`, requested trampoline length `27` bytes.
    - `0x1004c27a0`: relocates the 12-byte prologue, appends a return jump to `0x1004c27ac`, requested trampoline length `24` bytes.
    - Local Apple Silicon host page-aligned reservation evidence is `16384` bytes for each trampoline; runtime allocation must still resolve page size/protection in-process before live patching.
  - verdict: `ReadyForAddressMapping`
- This proves static command/hook anchors exist in the Feral binary, can be mapped from file offsets to unslid VM string addresses, and have candidate code-section RIP-relative `lea` instructions plus nearby relative-call targets inside function-start ranges for several key strings. It also proves the probe can summarize the helper bodies reached from those call targets, classify direct string/handler argument setup for the strongest command-registration helper (`0x1002bf6b0`), classify helper argument setup plus table-entry fields for the strongest console/table-entry helper (`0x1004c27a0`), produce a non-patching shim-plan contract for those two helper families, dry-run validate whole-instruction overwrite windows for an absolute-jump patch, and build relocation/trampoline byte plans without writing process memory. The Rust model also has a no-op shim harness planner that only materializes NOP-padded patch previews after caller-supplied runtime shim addresses are present, plus a disposable macOS `mmap`/`mprotect` RAII allocation test that copies trampoline bytes into local process memory and flips them from read/write to read/execute without installing a hook. The guarded runtime-shim slice exports distinct family-specific no-op shim symbols (`_m2tweop_macos_noop_command_registration_shim`, `_m2tweop_macos_noop_console_table_registration_shim`), resolves their addresses in Rust, and pairs them with caller-supplied trampoline call-through addresses before declaring `ReadyForGuardedInstall`. The call-through slice adds unsafe per-family call-through state: once both helper-family trampoline addresses are configured, the exported shim entrypoints invoke typed void-style original-helper callbacks. `/tmp/m2tw-macos-helper-callsite-return-report.txt` records representative installed-binary callsites where command-registration and console/table-registration helper calls do not consume `rax` immediately after return; observed post-call instructions load the next registration data or overwrite `rax`. The disposable inline-patch slice adds `FeralInlinePatch`, an RAII installer that page-aligns a local-process target, switches RX to RW under W^X, writes a NOP-padded x86_64 absolute jump, restores RX, and restores original bytes on drop; unit tests install/restore only in anonymous disposable memory, not the game. The guarded local harness slice adds `FeralLocalGuardedHookHarness`: it allocates per-family trampoline mappings, protects them RX, configures exported shim call-through addresses to those allocations, patches disposable target mappings to the exported shims, and clears/restores everything on drop. The harness rejects missing/short local patch targets instead of truncating overwrite windows. The script-gate slices add `./scripts/m2tweop-macos-inject.sh --dry-run-hooks`, which builds the runtime, verifies distinct exported shim symbols, runs the static installed-binary hook/trampoline probe, writes a hook report, and states that no process memory was patched. The runtime-check slice adds `M2TWEOP_MACOS_HOOK_MODE=runtime-check` plus `M2TWEOP_MACOS_GAME_BIN=<Feral Mach-O>`: when injected, the dylib records a `hook_runtime` marker, enumerates current-process dyld images with Apple SDK `mach-o/dyld.h` APIs, resolves the loaded image slide, maps readable `__DATA` command-catalog seams, validates live helper prologues against the on-disk Feral binary, and builds slid trampoline return bytes without patching. `./scripts/m2tweop-macos-inject.sh --smoke --dry-run-hooks --runtime-check` verifies this path in a disposable x86_64 host; because the Feral image is not loaded there, it logs `hook_catalog_data_mapping status=image_not_loaded` and `hook_address_mapping status=image_not_loaded`, both with `no_memory_patched=true`. `--enable-live-hooks` now only unlocks the gated `live-noop-restore-check` mode when paired with `--dry-run-hooks --runtime-check --launch-game --wait-runtime-check`; `--enable-live-data-seam` separately unlocks `live-data-seam-noop-restore-check` for one same-bytes writable-data probe/restore; `--enable-live-script-command-smoke` unlocks one guarded `set_event_counter` allocator/factory/method smoke call after readiness polling; real EOP behavior is still disabled. These ranges, argument setup rows, table slots, hook-plan signatures, dry-run patch windows, trampoline byte plans, local allocation/protection checks, exported shim symbols, guarded call-through plans, callsite return-use probes, disposable inline patch/restore checks, complete local harness checks, runtime-check address mapping, and script gates identify candidate functions/helpers for reverse-engineering; only the explicit script-command smoke gate may call live script-command helpers, and it is not a playable script/console hook implementation. The first sparse batched Feral runtime-check launch was run without live patching: `/tmp/m2tweop-macos-live-runtime-check.log` recorded `hook_address_mapping status=ReadyForGuardedRuntimeInstall functions=2 slide=71094272 ... no_memory_patched=true`, with `CommandRegistration` mapped from `0x1002bf6b0` to `0x10468c6b0` and `ConsoleTableRegistration` mapped from `0x1004c27a0` to `0x10488f7a0`. The script observed the marker after 4 seconds and the test process was stopped afterwards. The guarded runtime install primitive now exists as `FeralRuntimeGuardedHookHarness`: it consumes a `ReadyForGuardedRuntimeInstall` mapping plan, allocates slid call-through trampolines, configures exported shim call-throughs, patches runtime helper entrypoints to the family-specific no-op shims, and restores/clears on drop. This primitive remains verified in disposable slide-mapped memory only. The first sparse batched live no-op install/restore launch (`/tmp/m2tweop-macos-live-noop.log`) reached `ReadyForGuardedRuntimeInstall` again with slide `83103744`, mapping `CommandRegistration` to `0x1052006b0` and `ConsoleTableRegistration` to `0x1054037a0`, then failed before modifying the first helper because macOS refused the RX→RW protection change: `hook_live_noop status=install_failed error=InlinePatch { helper_kind: CommandRegistration, error: ProtectReadWriteFailed { errno: Some(13) } } memory_restored=best_effort`. The test process was stopped afterwards. A non-launch signing check shows the Feral executable has hardened runtime enabled (`CodeDirectory flags=0x10000(runtime)`) but also has `com.apple.security.cs.allow-dyld-environment-variables`, `com.apple.security.cs.allow-unsigned-executable-memory`, and `com.apple.security.cs.disable-library-validation`; this supports continuing with in-process dyld loading while treating signed `__TEXT` page max-protection as the current inline-patch risk. The current code now records richer protection failures and tries SDK-backed `mach_vm_protect` after `mprotect`; this fallback is source-backed by the local Apple SDK declarations in `mach/mach_init.h`, `mach/mach_vm.h`, `mach/vm_prot.h`, and `mach/kern_return.h`, but it has not been re-tested against the live Feral process yet to preserve sparse launcher testing. The next live batch should avoid direct `__TEXT` inline patching and, if needed, use the script-command smoke gate or another non-inline/data-seam route.

Current inline-patch protection finding:
- `FeralInlinePatchProtectionPlan` now parses Apple `segment_command_64.maxprot/initprot` fields from `LC_SEGMENT_64` and reports whether helper entrypoints live in a segment whose max protection includes write permission. This is a source-backed non-launch gate; Apple `mach-o/loader.h` defines those fields and `mach/vm_prot.h` defines `VM_PROT_WRITE = 0x02`.
- Read-only installed-binary report `/tmp/m2tw-macos-inline-protection-report.txt` records `inline patch protection plan: status=InlinePatchDeniedBySegmentMaxProtection function_targets=2`.
- Both current helper targets are in `__TEXT` with `maxprot=5 initprot=5`, so the static report now predicts the previous live `mprotect errno=13` before a launcher run: `CommandRegistration` at `0x1002bf6b0` and `ConsoleTableRegistration` at `0x1004c27a0` both report `WriteDeniedBySegmentMaxProtection`.
- Runtime live-noop mode now logs `hook_inline_patch_protection...` and skips with `hook_live_noop status=skipped reason=inline_patch_protection ... no_memory_patched=true` instead of attempting inline patching when the static segment protection gate denies writes.
- Next implementation direction should be a non-inline hook path: mutate writable data/function-pointer slots if the command registration tables expose them, or interpose a writable call target/vtable/dispatcher seam. Do not spend another sparse launcher batch on direct `__TEXT` inline patching unless the binary is re-signed/repacked or a new protection strategy is explicitly ready to test.

Current non-inline dispatch-catalog finding:
- `FeralNativeCommandCatalog` extracts command metadata from existing helper-call evidence instead of patching helper entrypoints. This is the first concrete non-inline route toward `M2TWEOP.scriptCommand`/`M2TWEOP.callConsole`: it records command names, helper callsites, registration contexts/table slots, and handler targets/table metadata that a future backend can call or mutate through writable data seams.
- Read-only installed-binary report `/tmp/m2tw-macos-command-catalog-report.txt` records `native command catalog: status=ReadyForStaticDispatchPlanning script_commands=19 console_commands=5`.
- Script command entries now include source-visible names and handler targets for commands such as `set_event_counter` (`registration_context=0x103a09647`, `handler=0x10010d670`), `create_unit`, `add_money`, `disable_shortcuts`, and other Feral commands observed around the helper at `0x1002bf6b0`.
- Console command table entries now include table bases in `__DATA,__common` for `add_money`, `create_unit`, `kill_faction`, `message_collation_set`, and `reset_display`, all reached through the console-table helper at `0x1004c27a0`.
- This does not yet call a handler or mutate game data. The next non-launch slice should map these static `__DATA,__common` table bases through the live dyld slide and validate they are writable/readable in-process, then design a narrow no-op data-slot restore gate before any playable EOP behavior is exposed.

Current data-seam finding:
- `FeralCatalogDataSeamPlan` now turns the static command catalog into candidate writable data targets. It classifies script registration contexts and console table bases by segment name plus `maxprot/initprot`, again using Apple `LC_SEGMENT_64` metadata without launching the game.
- Read-only installed-binary report `/tmp/m2tw-macos-data-seam-report.txt` records `catalog data seam plan: status=ReadyForLiveDataSeamValidation targets=24`.
- Representative targets are in writable `__DATA` with `maxprot=3 initprot=3`: `set_event_counter` script registration context `0x103a09647`, `add_money` script context `0x103a09658`, `add_money` console table base `0x103a846c8`, `create_unit` console table base `0x103a84748`, and `reset_display` console table base `0x103a84c28`.
- Runtime-check mode now logs `hook_catalog_data_seam...` markers from the static plan before any dyld image/live-memory validation. It also has `FeralRuntimeCatalogDataSeamPlan`, which applies the live dyld slide to each static `__DATA` target and reads a bounded live-memory window without writing (`16` bytes for script registration contexts, `0x40` bytes for console table entries). Statuses distinguish incomplete static data-seam plans, invalid slides, missing live bytes, and `ReadyForGuardedDataSeamValidation`.
- The disposable x86_64 smoke path still reports `hook_catalog_data_mapping status=image_not_loaded` because the Feral image is not loaded there, but it proves the dylib can compute the static data seam plan without patching. Unit coverage now exercises the runtime mapping path with caller-supplied live-memory readers, including ready, missing-live-bytes, denied-static-plan, and invalid-slide cases.
- Guarded data-slot write/restore planning now exists as `FeralDataSeamGuardedWritePlan`: it selects ready runtime data-seam mappings, prefers the smallest ready target first (currently 16-byte script registration contexts before larger console tables), snapshots expected restore bytes, and prepares no-op probe bytes. `feral_execute_guarded_data_seam_write_plan` preflights that live bytes still match the snapshot, writes probe bytes, verifies the write, restores the original bytes, and verifies restoration through caller-supplied read/write closures. Successful reports now include target-level command/kind/static/runtime/write-length details, and future live runs emit `hook_catalog_data_noop_target...` lines for the exact seam touched.
- Runtime mode `live-data-seam-noop-restore-check` is now parsed by `MacOsRuntimeHookConfig` and can be selected by script flag `--enable-live-data-seam`, but the script requires an explicit batched live launch (`--dry-run-hooks --runtime-check --launch-game --wait-runtime-check SECONDS`). It cannot be combined with the older `--enable-live-hooks` inline no-op gate. If run in-process, it attempts one same-bytes data-seam write/restore through the guarded plan and logs `hook_catalog_data_noop ...`; real EOP behavior remains disabled.
- Latest non-launch verification: `CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo test --manifest-path crates/m2tweop-macos/Cargo.toml` reports 71 passing tests; `cargo clippy --all-targets -- -D warnings` passes for `m2tweop-macos`; `CARGO_TARGET_DIR=/tmp/m2tw-macos-probe-target cargo test --manifest-path tools/m2tw-macos-probe/Cargo.toml` reports 1 passing test; `bash -n scripts/m2tweop-macos-inject.sh` and `git diff --check` pass. No launcher/game process was launched for this verification batch.
- First sparse live data-seam batch was run with `./scripts/m2tweop-macos-inject.sh --dry-run-hooks --runtime-check --enable-live-data-seam --launch-game --wait-runtime-check 45 --hook-report /tmp/m2tw-macos-live-data-seam-noop-report.txt --log /tmp/m2tweop-macos-live-data-seam-noop.log`. It observed the marker after 3 seconds, then the launched game process was stopped. Evidence: `hook_catalog_data_mapping status=ReadyForGuardedDataSeamValidation targets=24 slide=2486272`, every target had `status=Ready`, `hook_catalog_data_noop status=restored targets_written=1 targets_restored=1 memory_patched=true`, and `hook_address_mapping status=ReadyForGuardedRuntimeInstall functions=2` with both helper mappings ready. Later no-launch regressions now report 71 `m2tweop-macos` tests passing, probe test passing, clippy passing, and `bash -n` passing.
- Next implementation step should identify and model the actual command/console dispatch data layout behind these writable seams, then route one native-hook-required API through a guarded, source-faithful backend. Do not spend another sparse launcher batch on direct `__TEXT` inline patching; current direction is writable data seams and existing Feral dispatch structures.

Current dispatch-layout finding:
- `FeralDispatchDataLayoutPlan` now ties the upstream EOP native-call contracts to Feral's concrete writable dispatch data. The upstream source basis was rechecked against local `/tmp/M2TWEOP-library` at current GitHub `master`/`HEAD` commit `0899bf76b472f24f731aa90b8cc156f2abd6c29c`:
  - `M2TWEOP.callConsole` is bound in `luaPlugin.cpp:1014` and calls `gameHelpers::callConsole`, which forwards to `callGameConsoleCommand` over `dataOffsets::offsets.consoleCommands` (`types/gameHelpers.cpp:192-218`, `types/gameHelpers.h:39-51,598-600`).
  - `M2TWEOP.scriptCommand` is bound in `luaPlugin.cpp:1335` and forwards via `gameHelpers::scriptCommandLua` (`types/gameHelpers.cpp:299-305`, `types/gameHelpers.h:606-607`).
  - Missing `M2TWEOP.setScriptCounter` counters fall back to `scriptCommand("set_event_counter", "<name> <value>")` (`types/gameHelpers.cpp:248-264`).
- Read-only installed-binary probe report `/tmp/m2tw-macos-dispatch-layout-report.txt` records `dispatch data layout plan: status=ReadyForBackendRoutingDesign source_contracts=3 script_commands=19 console_commands=5`.
- Representative script dispatch layouts:
  - `set_event_counter`: writable registration context `0x103a09647` in `__DATA`, handler `0x10010d670`, helper `0x1002bf6b0`, routes both `M2TWEOP.scriptCommand` and `M2TWEOP.setScriptCounter`.
  - `add_money`: writable registration context `0x103a09658`, handler `0x1001117b0`, helper `0x1002bf6b0`, routes `M2TWEOP.scriptCommand`.
- Representative console dispatch layouts:
  - `reset_display`: writable table base `0x103a84c28` in `__DATA,__common`, name field `0x0`, description field `0x8`, register payload field `0x10`, helper `0x1004c27a0`, routes `M2TWEOP.callConsole`.
  - `add_money` and `create_unit` have the same name/description/register-field shape; `kill_faction` and `message_collation_set` have immediate payload fields at `0xc` and `0x10`.
- `FeralNativeApiDispatchRoute` is the new non-executing backend-routing seam. Unit tests prove:
  - `M2TWEOP.callConsole("reset_display")` resolves to console table base `0x103a84c28`.
  - `M2TWEOP.setScriptCounter(...)` resolves to the `set_event_counter` script-command context/handler.
  - Unknown commands remain explicit `UnknownCommand` routes instead of silently faking success.
- `FeralRuntimeNativeApiDispatchRoute` applies the dyld slide and already-proven runtime data-seam readiness to those static routes. Unit tests prove:
  - console routes resolve runtime table/helper addresses and preserve the observed live table bytes;
  - script routes resolve runtime registration-context, handler, and helper addresses;
  - missing live bytes remain explicit `RuntimeDataSeamMissing` routes before any backend call path exists.
- `FeralConsoleCommandCallPlan` and `FeralScriptCommandCallPlan` are the first source-shaped guarded native call-path models. They still execute only through caller-supplied test/future-backend closures, not the playable macOS backend. The console plan preserves upstream `char buffer[100]{}` plus `"error"` fallback semantics from `gameHelpers::callConsole`; the script plan preserves upstream `fullCommand = command + " " + args` and `fakeTextInput` start offset `strlen(command) + 0x8` from `gameHelpers::scriptCommand`.
- Guarded call-path unit tests prove:
  - `callConsole("reset_display")` prepares a 100-byte error buffer, passes exact command/args into the injected native closure, returns the native error-buffer string when present, and returns `"error"` when the buffer stays empty even if the native closure returns false.
  - `setScriptCounter`'s missing-counter route prepares `set_event_counter SomeCounter 25` and the source-observed fake-text parser offset without exposing a Lua return value.
  - console/script executors reject unsupported or not-ready routes instead of pretending a missing command succeeded.
- The read-only probe now prints representative native API route lines. Latest no-launch `/tmp/m2tw-macos-dispatch-layout-report.txt` evidence:
  - `native_api_route: status=ReadyForGuardedBackendDispatch lua_path=M2TWEOP.callConsole command=reset_display ... static_data=0x103a84c28 ... helper=0x1004c27a0`
  - `native_api_route: status=ReadyForGuardedBackendDispatch lua_path=M2TWEOP.setScriptCounter command=set_event_counter ... static_data=0x103a09647 handler=0x10010d670 helper=0x1002bf6b0`
- This is still not playable EOP behavior. It is a source-backed, no-launch routing/call-path model for the next backend slice: resolve the real Feral function/constructor call ABI behind one command and wire it behind explicit readiness gates without exposing partial AGO launch support.

Current native-call ABI finding:
- `FeralNativeCallAbiPlan` now adds a static ABI evidence layer on top of `FeralDispatchDataLayoutPlan`. It intentionally separates script-command handler/factory ABI evidence from console-command execution evidence.
- Read-only installed-binary report `/tmp/m2tw-macos-native-call-abi-report.txt` records `native call ABI plan: status=PartialAbiEvidence script_handlers=19 console_status=RegistrationHelperOnlyDispatcherUnresolved`.
- All 19 discovered Feral script handlers have the expected SysV parser-object evidence in the first bounded scan window: the handler saves `rdi` into a callee-owned register and then performs native relative calls. Representative installed evidence:
  - `set_event_counter`: `handler=0x10010d670`, `file_offset=0x10d670`, `parser_arg=rdi`, `saved_in=r14`, `relative_calls=8`, contracts `M2TWEOP.scriptCommand,M2TWEOP.setScriptCounter`.
  - `add_money`: `handler=0x1001117b0`, `parser_arg=rdi`, `saved_in=r14`, `relative_calls=8`.
  - `create_unit`: `handler=0x10010fd40`, `parser_arg=rdi`, `saved_in=rbx`, `relative_calls=5`.
- The console helper at `0x1004c27a0` is now explicitly classified as registration/table insertion only: it reads the console context size and table-entry name, which proves table-shape evidence but not a runtime console command executor. `M2TWEOP.callConsole` must therefore remain `NativeHookRequired` until a real console dispatcher/executor is identified.
- Unit coverage now includes the ABI split: one test proves a handler-shaped body becomes `ReadyForGuardedParserExecutorDesign` without claiming a console executor; another test rejects a handler window that lacks parser-argument evidence.
- Historical no-launch verification for this ABI split: `CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo test --manifest-path crates/m2tweop-macos/Cargo.toml` reported 73 passing tests; `CARGO_TARGET_DIR=/tmp/m2tw-macos-probe-target cargo test --manifest-path tools/m2tw-macos-probe/Cargo.toml` reported 1 passing test; clippy passed for both `m2tweop-macos` and `m2tw-macos-probe`; `bash -n scripts/m2tweop-macos-inject.sh` and `git diff --check` passed. No launcher/game process was launched for this ABI verification batch.
- Next backend slice should design the first guarded script-command executor around the Feral handler/factory ABI for `set_event_counter`: construct or locate the parser/fake-text object shape, call the handler behind a testable closure first, then only consider one sparse live launcher batch if static/local verification proves the object ABI is complete. Console command execution is a separate unresolved problem and should not be routed through the registration helper.

Current `set_event_counter` object-factory finding:
- `FeralScriptCommandObjectFactoryAbi` now models the first command-specific object/factory ABI without executing it. It builds on `FeralNativeCallAbiPlan`; if handler ABI is missing or a command is unknown, the object ABI stays explicitly not-ready.
- Source basis from upstream remains `fakeTextInput` plus `scriptCommand`: upstream constructs `fullCommand = command + " " + args`, sets parser start to `strlen(command) + 0x8`, stores `classPointer`, calls the script-class factory, checks for a null object, then calls the created object's vtable method (`types/gameHelpers.h:303-318`; `types/gameHelpers.cpp:488-529`).
- Feral installed-binary disassembly for `set_event_counter` now matches an object factory shape: it saves the parser object from `rdi`, prepares allocation size `0x48`, calls allocator helper `0x101a4c4d9`, calls constructor helper `0x1002bf7c0` with object/parser arguments, writes a vtable pointer at object offset `0`, writes the parsed counter value at object offset `0x40`, and returns the object in `rax`.
- Read-only installed-binary report `/tmp/m2tw-macos-object-factory-abi-report.txt` records:
  - `script command object factory ABI: status=ReadyForGuardedObjectFactoryDesign command=set_event_counter handler=0x10010d670 allocation_size=0x48 allocation_helper=0x101a4c4d9 object_register=rbx constructor_helper=0x1002bf7c0 vtable_field=0x0 parsed_value_field=0x40 return_register=rax contracts=M2TWEOP.scriptCommand,M2TWEOP.setScriptCounter`
- Unit coverage includes four object-factory tests: one ready path for the full `set_event_counter` shape, one not-ready path when the parsed value field write is removed, one not-ready path when the allocation helper call after `mov edi,0x48` is removed, and one explicit `UnknownCommand` path. No launcher/game process was launched for this object-factory verification batch.
- Next backend slice should model the parser/fakeText object memory layout needed before a safe handler call can exist. The object factory alone is still not executable EOP behavior: it proves the returned command object shape, not that Rust can safely construct the Feral parser input or invoke the final vtable action.

Current parser/fake-text input ABI finding:
- `FeralScriptParserInputAbi` now projects upstream `fakeTextInput` to a 64-bit Feral layout and verifies it against installed helper access evidence before any handler call is allowed. The upstream source basis is `fakeTextInput` construction (`types/gameHelpers.h:303-330`) and `scriptCommand` fake-text setup/class-pointer/factory invocation (`types/gameHelpers.cpp:488-529`).
- Projected Feral x86_64 layout used by the plan:
  - `textBuffer=0x0`, `byteSize/start=0x8`, `endString=0x10`, `unicodePointerPointer=0x18`, `currRead=0x20`, `currLine=0x28`, `lineNumber=0x30`, `classPointer=0x40`, projected size `0x48`.
  - `currLine=0x28` is retained from source-projected layout but is not required for `set_event_counter`, because the installed Feral path did not read it in this command’s helper chain.
- The parser scanner now gates helper functions by call-site argument setup: normal parser helpers count only when they receive the saved parser register as `rdi`; the object base constructor counts parser reads from argument 2. This avoids treating unrelated local string helpers as parser layout evidence.
- Read-only installed-binary report `/tmp/m2tw-macos-parser-input-abi-report.txt` records:
  - `script parser input ABI: status=ReadyForGuardedParserInputLayoutDesign command=set_event_counter size=0x48 text=0x0 byte_size=0x8 end=0x10 unicode=0x18 curr_read=0x20 curr_line=0x28 line=0x30 class=0x40 observed_offsets=[0, 16, 32, 48, 56, 64] unresolved=unicodePointerPointer/createUniString,classPointer source pointer,field_0x38 observed by Feral base constructor`
- The plan still lists unresolved runtime-construction fields: `unicodePointerPointer/createUniString`, the source for the live `classPointer`, and Feral’s observed `field_0x38`. Therefore this remains layout/design evidence, not an executable backend.
- Unit coverage includes three parser-input tests: one ready source-projected layout, one missing required access-evidence rejection, and one object-factory-not-ready rejection. That no-launch runtime crate verification batch reported 79 passing tests. No launcher/game process was launched for this parser-input verification batch.
- The registry/class-pointer slices below now model the `classPointer` source without calling the game. The remaining parser-construction blocker is the live `unicodePointerPointer`/`luaCommand` string construction path behind a guarded parser-object constructor. Only after that should a test-only injected closure attempt to call the Feral handler; playable AGO launch support should remain disabled.

Current parser path / `unicodePointerPointer` ABI finding:
- `FeralScriptParserPathAbi` now models the static Feral helper chain that consumes the source-projected `fakeTextInput::unicodePointerPointer` field. This is still no-launch evidence: it identifies constructor/helper relationships but does not allocate or call inside the game.
- Source basis remains upstream `fakeTextInput` creating `createUniString("luaCommand")` (`types/gameHelpers.h:303-330`) plus `scriptCommand` using that fake parser object (`types/gameHelpers.cpp:488-529`). The string helper blocker remains upstream `gameStringHelpers::createUniString` (`gameStringHelpers.cpp:77-101`).
- Installed Feral constructor evidence at `0x1002bf7c0`:
  - reads parser offset `0x30` for the source line number;
  - prepares object field `object + 0x18`;
  - calls script path helper `0x10023f8b0`;
  - calls object path assignment helper `0x10023f210`;
  - reads parser offset `0x40` for the class pointer and parser offset `0x38` as an optional qword pointer.
- Installed Feral script path helper evidence at `0x10023f8b0` moves the parser pointer into `rbx`, adds `0x18`, and reads the unicode/path object through Feral string helpers. This pins parser offset `0x18` as the live `unicodePointerPointer` source, matching the source-projected x86_64 layout.
- Read-only installed-binary probe now prints:
  - `script parser path ABI: status=ReadyForGuardedUnicodePathDesign command=set_event_counter constructor_helper=0x1002bf7c0 script_path_helper=0x10023f8b0 object_path_assign_helper=0x10023f210 unicode_offset=0x18 object_path_field=0x18 unresolved=obtain unicodePointerPointer via Feral createUniString("luaCommand"),allocate/copy parser text buffer and parser input bytes in live process memory,call object factory only behind guarded native closure`
- Unit coverage includes four parser-path tests: ready helper chain, missing script-path helper evidence, missing object-path assignment evidence, and object-factory-not-ready. No launcher/game process was launched for this parser-path verification batch.

Current parser unicode-string reader ABI finding:
- `FeralScriptParserUnicodeStringAbi` now models the bounded helper calls inside the Feral script-path helper. It identifies how Feral reads the object stored at parser offset `0x18`; it still does not claim Rust can construct that object yet.
- Installed Feral path helper `0x10023f8b0` calls:
  - length helper `0x101a06740`;
  - buffer helper `0x101a06ae0`;
  - length helper `0x101a06740` again while copying low bytes into the static path buffer.
- Read-only installed-binary probe now prints:
  - `script parser unicode string ABI: status=ReadyForGuardedUnicodeStringReaderDesign command=set_event_counter script_path_helper=0x10023f8b0 unicode_offset=0x18 length_helper=0x101a06740 buffer_helper=0x101a06ae0 path_helper_calls=3 unresolved=construct a live Feral-compatible unicode string object,prove allocator/createUniString equivalent before writing parser offset 0x18,keep parser handler calls behind guarded native closures`
- Unit coverage includes three unicode-string ABI tests: ready reader-helper chain, missing buffer-helper evidence, and parser-path-not-ready. No launcher/game process was launched for this verification batch.
- The key blocker is narrower now: a future slice must either find the Feral allocation/create function equivalent for `createUniString("luaCommand")` or prove a safely allocated compatible string object layout. Until then, parser offset `0x18` remains an explicit unresolved live requirement.
- `FeralScriptParserUnicodeStringConstructionPlan` now materializes a no-live-call byte plan for the exact upstream script path `"luaCommand"`:
  - parser offset `0x18` points at a live pointer-pointer allocation;
  - that pointer-pointer contains the live address of the unicode string object;
  - the object uses the source/Feral inline shape: refcount at `0x0`, length at `0x2`, capacity/something2 at `0x4`, UTF-16 buffer at `0x6`, followed by a NUL code unit;
  - source-projected allocation size for `"luaCommand"` is `(strlen("luaCommand") + 6 + 4) * 2 = 40` bytes.
- This is still guarded allocation design, not a live allocation backend. The remaining live requirements are to allocate/copy the pointer-pointer and object bytes in the Feral process, write parser offset `0x18` only after both allocations succeed, and prove lifetime/cleanup before repeated handler invocations.
- Unit coverage includes four unicode-string construction tests: ready byte materialization, unicode-ABI-not-ready, missing pointer-pointer address, and missing object address.
- `FeralScriptParserInputAbi::construction_plan_with_unicode_string` now binds that unicode construction plan back into parser materialization. A ready unicode construction feeds parser offset `0x18`; a not-ready unicode construction returns explicit `UnicodeStringConstructionNotReady` and emits no parser bytes. This removes the loose caller-supplied `unicodePointerPointer` path for the integrated no-launch construction flow.

Current script-command registry/class-pointer finding:
- `FeralScriptCommandRegistryAbiPlan` now identifies the Feral global script-command registry path behind `set_event_counter`, while deliberately leaving the live class-pointer value unresolved. This is the source-faithful counterpart to upstream `getScriptCommandByName` and `scriptCommand` (`types/gameHelpers.cpp:456-529`), where upstream obtains a script class, copies its first pointer into `fakeText->classPointer`, calls the factory at `scriptClass + 4`, then invokes the created object.
- Source freshness check for this slice: local `/tmp/M2TWEOP-library` and GitHub `EOP-Labs/M2TWEOP-library` HEAD both resolve to `0899bf76b472f24f731aa90b8cc156f2abd6c29c`.
- Static Feral helper evidence:
  - command registration helper `0x1002bf6b0` lazy-loads/stores a global registry pointer in writable `__DATA`;
  - it allocates a `0x28` registry header and a `0xf0` initial entry array;
  - with entry stride `0x18`, the initial capacity is `10`;
  - it then delegates insertion to helper `0x1002befd0`.
- Read-only installed-binary report `/tmp/m2tw-macos-registry-abi-report.txt` records:
  - `script command registry ABI: status=ReadyForLiveRegistryLookupDesign command=set_event_counter helper=0x1002bf6b0 global_registry=0x103a230a8 header_alloc=0x28 entries_alloc=0xf0 entry_capacity=10 entry_stride=0x18 insert_helper=0x1002befd0 registration_context=0x103a09647 handler_factory=0x10010d670 parser_class_offset=0x40 unresolved=read live global registry pointer,lookup command registry entry by command name,copy classPointer into parser offset 0x40 before handler call`
- `FeralRuntimeScriptCommandRegistryPlan` is the next guarded, no-launch runtime seam. It applies the dyld slide, reads the live global registry pointer through an injected memory-reader closure, and keeps every not-ready case explicit: static ABI not ready, invalid slide, missing/short live pointer bytes, or empty live registry pointer.
- Static Feral insertion-helper evidence now pins the runtime entry shape used by the live lookup plan:
  - registry header offset `0x0` is entry capacity, offset `0x8` is the entry-array pointer;
  - entry stride is `0x18`;
  - entry offset `0x0` is the command-name pointer;
  - entry offset `0x8` is the source-equivalent script class/class pointer payload (`registration_context`, copied into parser offset `0x40`);
  - entry offset `0x10` is the command object factory/handler pointer.
- `FeralRuntimeScriptCommandRegistryLookupPlan` performs the guarded entry lookup through an injected live-memory reader. It reads the live registry header, walks bounded entries by command name, exposes `runtime_script_class_vmaddr = entry + 0x8`, validates the observed class pointer and handler factory against the slide-adjusted static plan, and still does not call the handler.
- Unit coverage now includes three static registry ABI tests, six runtime registry pointer-plan tests, and six runtime registry lookup tests: ready script-class payload, command-not-found, runtime-plan-not-ready, missing header bytes, missing command-name bytes, and handler-factory mismatch.
- `FeralScriptParserInputConstructionPlan` now materializes the source-projected `fakeTextInput` bytes without allocating in or calling the game. Given a ready script call plan, ready parser ABI, ready registry lookup, a planned text-buffer address, and a planned `unicodePointerPointer`, it produces:
  - NUL-terminated `fullCommand` bytes matching upstream `std::string(command) + " " + args`;
  - parser size `0x48`;
  - `textBuffer`, `currRead`, and `currLine` pointing at the planned text buffer;
  - `byteSize/start = strlen(command) + 0x8`;
  - `endString = textBuffer + fullCommand.len()`;
  - `unicodePointerPointer` at offset `0x18`;
  - `lineNumber = 1`;
  - source sentinel `1814981889` at the Feral-projected `0x34` slot;
  - zero qword at `0x38`, because Feral’s object base constructor reads parser offset `0x38` as an optional pointer before following it;
  - resolved registry class pointer copied into parser offset `0x40`.
- Parser construction coverage now includes six tests: ready byte materialization, parser-ABI-not-ready, registry-lookup-not-ready, missing `unicodePointerPointer`, ready unicode-string integration, and unicode-string-not-ready.
- `FeralScriptCommandInvocationAllocationPlan::from_components` is the first aggregate, no-live-call manifest for one guarded `set_event_counter` invocation. It batches the exact byte payloads a future live allocator must copy:
  - NUL-terminated `fullCommand` text buffer;
  - unicode pointer-pointer bytes for parser offset `0x18`;
  - inline `"luaCommand"` unicode string object bytes;
  - source-projected `fakeTextInput` parser bytes.
- The aggregate plan is deliberately still a manifest, not an allocator. It computes 8-byte-aligned planned VM addresses from a caller-supplied live allocation base and returns explicit `MissingAllocationBaseAddress`, `UnicodeStringConstructionNotReady`, or `ParserInputConstructionNotReady` statuses instead of falling through to handler execution.
- `FeralScriptCommandInvocationMemoryReservationPlan` now bridges the proven object-factory allocation helper to the aggregate manifest without making a live game call. It maps static helper `0x101a4c4d9` through the dyld slide, sizes the request from the aggregate invocation bytes (`0xa0` for the current `set_event_counter` test path), and executes only through a caller-supplied closure. Null allocator returns are explicit errors, and a successful reservation report feeds the returned base address back into `FeralScriptCommandInvocationAllocationPlan::from_components`.
- `feral_execute_script_command_invocation_allocation_plan` is a closure-backed executor seam for that manifest. It writes each allocation chunk through caller-supplied memory closures, reads the bytes back, and rejects not-ready plans, write failures, missing verify bytes, or byte mismatches before any handler/factory call can happen. This is verified only against disposable/injected test memory.
- `FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation` is the next guarded call-boundary seam. It will only become ready after the aggregate allocation plan is ready and the allocation executor report matches the parser-input and handler-factory addresses. `feral_execute_script_command_object_factory_invocation_plan` still calls only a caller-supplied closure; it reports source-faithful null factory returns instead of pretending the script command succeeded.
- `FeralScriptCommandObjectMethodInvocationPlan::from_factory_report` models the final upstream `scriptCommand` tail: after a non-null object is created, the source calls the first vtable entry on that object and ignores any Lua-visible return. The executor remains closure-only and reports false/native-null outcomes as evidence, not success.
- `feral_execute_script_command_guarded_invocation` composes the closure-only allocation, factory, and method seams into one source-shaped pipeline. It stops before the factory on allocation/verification failure, skips the object method on a null factory return, and still exposes no playable/native-success path without caller-supplied guarded native closures.
- `feral_execute_script_command_reserved_guarded_invocation` now composes the reservation report, aggregate allocation manifest, copy/verify executor, object factory call, and object method call into one closure-only reserved pipeline. This is the first source-shaped end-to-end script-command backend seam for `set_event_counter`: it calls no live game function unless the caller supplies the native closures, stops before memory writes if the allocator returns null, and still exposes no playable/native-success path.
- The new native-call adapter layer is the first unsafe bridge from proven runtime VM addresses to typed x86_64 macOS calls:
  - `feral_call_script_command_allocation_helper` converts the proven allocation-helper address into `unsafe extern "C" fn(usize) -> *mut c_void`;
  - `feral_call_script_command_object_factory` converts the handler/factory address into `unsafe extern "C" fn(*mut c_void) -> *mut c_void`;
  - `feral_call_script_command_object_method_vtable_entry` reads the object vtable pointer from live memory, reads the first vtable entry, and calls it as `unsafe extern "C" fn(*mut c_void)`.
- Source basis for the adapter layer: upstream `scriptCommand` pushes/calls the factory pointer at `scriptClass + 4`, stores the returned script object, then loads `[object]` and calls the first vtable entry (`types/gameHelpers.cpp:488-529`). Rust basis: function-pointer types support `unsafe extern` ABI qualifiers (Rust Reference, `types/function-pointer.html`), and raw address conversion is deliberately isolated behind unsafe functions with explicit safety contracts.
- `read_current_process_memory_bytes`, `write_current_process_memory_bytes`, and `feral_execute_current_process_script_command_reserved_guarded_invocation` now compose the reserved plan with raw current-process reads/writes and the native-call adapters. This is intentionally `unsafe`: every runtime address must already be proven to belong to the current process, writable/readable as required, and callable with the documented ABI. Tests exercise only disposable local memory and disposable extern functions; the launcher/playable path remains disabled.
- `FeralScriptCommandCurrentProcessReadinessPlan::from_components` is the no-execute gate in front of the unsafe current-process executor. It checks source-derived static prerequisites, reads the live script registry only through an injected reader, resolves the command class/factory pair, computes the aggregate invocation size using a disposable sizing base, maps the allocator helper through the dyld slide, and reports readiness without calling the allocator, writing game memory, invoking the factory, or touching the object vtable.
- `feral_execute_current_process_script_command_if_ready` is the stricter wrapper for the unsafe executor: it rejects not-ready readiness reports and stale/mismatched reserved invocation plans before any native adapter can be reached. This keeps sparse launcher runs focused on collecting batched readiness evidence rather than exercising partial gameplay behavior.
- `FeralScriptCommandCurrentProcessInvocationPlan` is now the reusable owned plan that bridges readiness to execution for a specific Lua route/command/args tuple. It owns the object-factory ABI, script-command call plan, parser ABI, unicode-string ABI, registry lookup, sizing allocation, and reservation plan, then yields a `FeralScriptCommandReservedGuardedInvocationPlan` only when the no-execute readiness report still matches the executable components. This removes the previous smoke-only hardcoding and gives future `M2TWEOP.scriptCommand` backend work a source-shaped plan seam without enabling playable AGO behavior.
- `MacOsScriptCommandDiagnosticRequest` carries the diagnostic Lua route, Feral command name, and raw args string used by the runtime-check/live-smoke path. The default remains the source-shaped `M2TWEOP.setScriptCounter` route, which markers report as effective Feral command `set_event_counter` with args `CounterName 25`; optional `M2TWEOP.scriptCommand` diagnostics are configured by `M2TWEOP_MACOS_SCRIPT_COMMAND` / `M2TWEOP_MACOS_SCRIPT_ARGS` or by `./scripts/m2tweop-macos-inject.sh --script-command CMD --script-args ARGS`.
- `MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck` is the first explicit, non-playable live script-command call gate. It is disabled by default, records `live_script_command_calls=true` and `no_memory_patched=false` in the runtime marker, and is exposed only through `./scripts/m2tweop-macos-inject.sh --enable-live-script-command-smoke` with `--dry-run-hooks --runtime-check --launch-game --wait-runtime-check SECONDS`. The mode starts an async readiness poll, logs the same `hook_script_command_readiness_poll` evidence as runtime-check, and executes exactly one source-shaped guarded invocation only after readiness reaches `ReadyForCurrentProcessGuardedInvocation`. The default invocation is `set_event_counter CounterName 25`; custom command/args smoke requests are explicit diagnostics, not gameplay enablement. Caveat: this is still a crash-capable diagnostic because it calls from the injected poller thread; a source-complete Feral game-thread dispatch seam is not proven yet. It remains mutually exclusive with live inline patching and live data-seam writes, and real EOP/AGO gameplay behavior remains disabled.
- `FeralScriptCommandInvocationExecutionPolicy` now separates the permitted one-shot diagnostic path from any future playable backend. The policy allows the current diagnostic exactly once, then refuses repeated loaded-image diagnostic execution before the guarded executor/native-call closure can run (`RepeatedDiagnosticRefused`). A playable backend policy remains non-callable until both `GameThreadDispatchProven` and `SourceFaithfulReleaseProven` contracts exist. This is source-driven by upstream `gameHelpers::scriptCommand` (`types/gameHelpers.cpp:488-529`), which shows parser construction, factory call, and vtable call but no cross-thread dispatch contract or explicit object/allocation release path in the function body.
- `MacOsHookProbe::feral_script_command_current_process_readiness_plan_with_reader` now connects the readiness gate to the same runtime data-seam route used by backend dispatch: it routes `M2TWEOP.setScriptCounter` to `set_event_counter`, applies the dyld slide through `FeralRuntimeCatalogDataSeamPlan`, and performs the live registry/class/factory check through an injected reader. Runtime-check logging now emits `hook_script_command_readiness` markers: when the requested Feral image is not loaded it records a skipped, no-memory-patched reason; when loaded, it records readiness status, registry/class/factory/allocator addresses, and allocation size without executing the handler. Because the first live readiness marker is emitted from dyld/mod-init time, `RuntimeCheck` mode now also starts a non-blocking `std::thread` poller that records `hook_script_command_readiness_poll` after up to 20 read-only samples. The poller never writes game memory and never calls the allocator, factory, or object vtable; it only re-runs the readiness plan through current-process reads so launcher runs can collect batched late-initialization evidence.
- Current unit evidence for the aggregate/factory/method/readiness path covers allocator-helper extraction, the ready allocation batch, missing allocation base, not-ready parser input, allocator-helper reservation mapping, reservation-to-allocation-manifest handoff, missing allocator helper rejection, null allocator rejection, copy-and-verify execution, not-ready executor rejection, verify mismatch detection, native allocator adapter call, native factory adapter null-return preservation, native vtable method adapter call, missing vtable-byte rejection, current-process raw memory read/write roundtrip, current-process reserved executor success in disposable memory, no-execute current-process readiness success, probe-route-to-readiness success, reusable current-process invocation-plan construction, missing-live-registry invocation-plan rejection, runtime-check readiness skip logging when the image is absent, live script-command smoke gate skip logging when the game binary is absent, configurable live script-command diagnostic request parsing, custom request marker logging without a game binary, one-shot diagnostic execution-policy evaluation, playable-backend policy refusal until dispatch/cleanup contracts are proven, loaded-image repeated-diagnostic refusal before any executor/native call, readiness polling that stops when a later registry sample becomes ready, readiness polling timeout without native calls, missing live registry readiness rejection, registration-context class-pointer absence/mismatch as diagnostic-only evidence, readiness-wrapper rejection before native calls, readiness-wrapper stale-plan rejection, ready factory-call planning/execution, allocation-report mismatch, null factory return, ready method-call planning/execution, null-factory method rejection, false method-result reporting, full closure-pipeline success, pipeline stop-before-factory on allocation mismatch, pipeline null-factory short-circuit, reserved full-pipeline success, reserved stop-before-writes on allocator-null, reserved full-pipeline execution through disposable native adapters, live script-command smoke config parsing, live script-command smoke runtime marker shape, disabled-by-default macOS backend mode, backend diagnostic missing-binary skip logging, backend diagnostic unloaded-image skip logging, loaded-image diagnostic execution through an injected guarded executor, and loaded-image not-ready refusal before any executor/native call. With this slice, latest no-launch runtime crate verification reports 165 passing tests.
- Upstream `gameStringHelpers::createUniString` (`gameStringHelpers.cpp:77-101`) is not a trivial struct fill: it allocates game memory, calls the game `createUniString` function, rewrites the returned pointer, and writes UTF-16 data into the returned `UNICODE_STRING` storage. Do not fabricate this as a ready path until the Feral allocator/create function or an equivalent live allocation contract is proven.
- Latest sparse live evidence with the async poller: `/tmp/m2tweop-macos-live-runtime-check-20260604T194925-postfix.log` was collected in one no-patch/no-write runtime-check launch after the full non-launcher batch was green, then the launched Feral process was stopped. Initial load-time readiness still reported `RuntimeRegistryPlanNotReady` / `EmptyLiveGlobalRegistryPointer`, while the final poll reached `ReadyForCurrentProcessGuardedInvocation` on attempt 2: `runtime_registry=ReadyForGuardedRegistryLookup`, live registry `0x6000020b41e0`, script-class slot `0x7f9377817998`, class pointer `0x1029bf19c`, slid handler factory `0x100e4e670`, allocation helper `0x10278d4d9`, and allocation size `160`. No process memory was patched or written (`no_memory_patched=true`). This confirms the corrected source-faithful registry contract: upstream `scriptCommand` copies `*scriptClass` into `fakeText->classPointer` and calls the factory at `scriptClass + 4`; it does not require a separate registration-context qword to be non-zero.
- Latest sparse live script-command evidence: `/tmp/m2tweop-macos-live-script-smoke-20260604T200820.log` was collected in one deliberate batched launch using `--enable-live-script-command-smoke`; the launched Feral process was stopped afterward. The gate observed `hook_script_command_readiness_poll status=Ready ... final_status=ReadyForCurrentProcessGuardedInvocation` on attempt 2, then executed the guarded source-shaped path: `hook_script_command_smoke status=executed report_status=ObjectMethodInvoked command=set_event_counter allocations_written=4 total_written_bytes=153 object=0x600002130d20 memory_written=true native_called=true no_memory_patched=false no_code_patched=true`. This proves the allocator/factory/vtable tail can execute for the `set_event_counter CounterName 25` diagnostic under the current Feral x86_64 process, but it does not prove game-thread dispatch or broad script-command coverage.
- Latest no-launch verification after the script-command execution-policy seam: `/tmp/m2tweop-execution-policy-nonlaunch-verify-20260604T204746.log` records full `cargo test --manifest-path crates/m2tweop-macos/Cargo.toml` with 165 passing tests; `cargo clippy --manifest-path crates/m2tweop-macos/Cargo.toml --all-targets -- -D warnings` passing; `cargo build --manifest-path crates/m2tweop-macos/Cargo.toml --target x86_64-apple-darwin --release` passing; disposable-host `./scripts/m2tweop-macos-inject.sh --smoke --dry-run-hooks --runtime-check` passing with no game image loaded and no process memory patched; CLI guard for `--script-command` without `--enable-live-script-command-smoke` passing; `bash -n scripts/m2tweop-macos-inject.sh scripts/package-run-macos.sh` passing; `git diff --check` passing; and no `Medieval II Total War` process found. No launcher/game process was launched for this post-slice verification batch.
- This still does not expose a playable AGO launch path. The disabled diagnostic backend mode can now attempt arbitrary `M2TWEOP.scriptCommand` calls only when explicitly constructed with a loaded current-process Feral image; its loaded-image core is separately testable with injected live-memory readers and guarded executors, and refuses not-ready plans before any native-call closure. Default `MacOsRuntime::new` is unchanged and returns `NativeHookRequired`. The next backend slice should focus on safe dispatch/lifetime design for this diagnostic seam (especially game-thread dispatch and cleanup/release semantics) before any launcher-facing route is considered. Treat crashes as valid diagnostic evidence rather than regressions in the launcher: game-thread dispatch, object lifetime/release semantics, and broader script-command coverage remain unproven.
- Launcher/game testing discipline remains sparse and batched: use Cargo, static Mach-O probes, smoke-only injection checks, and injected memory-reader tests for routine progress; launch the Feral app only after several backend-readiness questions can be answered in one live batch.

Pure/host-independent contracts:
- `M2TWEOP.getModPath`
- `M2TWEOP.getModFolderName`
- `M2TWEOP.getPluginPath`
- `M2TWEOP.getGameVersion`
- `M2TWEOP.logGame`

Trusted host I/O:
- `M2TWEOP.copyFile`

Model-backed seeded state:
- `M2TWEOP.getReligion`
- `M2TWEOP.getCultureID`
- `M2TWEOP.setExpandedString`
- `M2TWEOP.getExpandedString`
- `M2TWEOP.setStratString`
- `M2TWEOP.getStratString`
- `M2TWEOP.setScriptCounter`
- `M2TWEOP.getScriptCounter`
- `M2TWEOP.addBanner`

Model-backed state must be seeded by a future backend and is not evidence that native game memory hooks exist. For example, missing string keys log and no-op/return empty like upstream, while setting a missing script counter returns `NativeHookRequired` because upstream falls back to `scriptCommand("set_event_counter", ...)`. `addBanner` is seeded-model behavior: upstream inserts only when the game TGA database already contains the requested file path, so the Rust model no-ops until `seed_tga_texture` provides that source-visible texture index.

Backend seam slice:
- `backend::GameBackend` is now a concrete runtime boundary for native script commands.
- `M2TWEOP.scriptCommand` validates the exact upstream two-string Lua shape, then delegates to `GameBackend::script_command`.
- `M2TWEOP.scriptCommand` and `M2TWEOP.callConsole` both accept the source-observed one-argument shape from upstream `sol::variadic_args`; the missing args string becomes `""`.
- `M2TWEOP.callConsole` delegates to `GameBackend::call_console` and returns the backend error string when a real backend exists. The default and macOS Feral backends still return `NativeHookRequired` until the native console command table hook is mapped.
- `M2TWEOP.setScriptCounter` follows upstream `gameHelpers::setScriptCounter`: existing seeded counters update in the model; missing counters delegate to `scriptCommand("set_event_counter", "<name> <value>")`.
- `backend::NoopGameBackend` keeps the default safe behavior as explicit `NativeHookRequired`, so tests can prove dispatch without pretending a Feral hook exists.
- `contract_summary()` reports the currently registered Lua surface: total contracts, implemented pure/model/host-I/O count, native-hook-required count, and pending count. The macOS dyld marker includes this summary so sparse live probes can show what contract surface loaded before any crash.

Known native-hook contracts are registered but not stubbed. `M2TWEOP.getRebelFaction` still returns explicit `NativeHookRequired` until the Feral/native game-data and Lua userdata layer exists.

## Open Questions
- Exact Feral binary hook points are not yet mapped.
- Whether all AGO-required EOP behavior can be reproduced through Lua/data shims versus requiring native binary patch hooks is unknown until the audit report is complete.
- Buck2 adoption details are not yet locked. Official Buck2 docs confirm Rust rules exist, including `rust_test`, but the repo must prove parity with the current Cargo tests before Buck2 becomes a release gate.
