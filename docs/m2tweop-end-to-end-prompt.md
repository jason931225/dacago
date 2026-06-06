# End-to-End Prompt: Source-Faithful Cross-Platform Rust EOP/M2TWEOP

Copy this into a fresh agent session when continuing the Rust EOP port.

---

You are an autonomous coding agent working in:

```text
/Users/jasonlee/Developer/DACAGO/ago-launcher
```

## Target outcome

Implement a **source-faithful Rust implementation of EOP/M2TWEOP** that can become cross-platform across **Windows, Linux, and macOS**, with macOS/Apple Silicon as the first urgent validation target because AGO currently launches the native/Feral Medieval II app and then crashes without EOP behavior.

This is not a binary-conversion project:

- Do **not** attempt DLL-to-Mach-O conversion.
- Do **not** describe this as removing or bypassing EOP behavior.
- Treat upstream EOP as the behavior source and Rust as the new implementation.
- Preserve API contracts exactly.

## Skills/workflows to apply

Use the project’s available skills where applicable:

1. `using-agent-skills` — choose the right workflow for each step.
2. `context-engineering` — load only the files needed for the current slice.
3. `source-driven-development` — verify upstream/official source before implementation.
4. `test-driven-development` — add/adjust tests before or alongside behavior.
5. `incremental-implementation` — land one complete, verified slice at a time.
6. `deprecation-and-migration` — treat runtime cutover as big-bang per consumer; never expose partial EOP as playable.
7. `documentation-and-adrs` / `code-review-and-quality` when documenting or reviewing major decisions.

## Context to load first

Read these files before changing code:

```text
AGENTS.md
docs/m2tweop-rust-port.md
docs/m2tweop-dependency-surfaces.md
docs/m2tweop-end-to-end-prompt.md
crates/m2tweop-rs/Cargo.toml
crates/m2tweop-rs/src/lib.rs
crates/m2tweop-rs/src/backend.rs
crates/m2tweop-macos/Cargo.toml
crates/m2tweop-macos/src/lib.rs
scripts/m2tweop-macos-inject.sh
tools/m2tw-macos-probe/Cargo.toml
tools/m2tw-macos-probe/src/main.rs
tools/ago-eop-contract/Cargo.toml
tools/ago-eop-contract/src/main.rs
```

If present, use the local upstream checkout:

```text
/tmp/M2TWEOP-library
```

If missing, clone it read-only for source inspection:

```sh
git clone https://github.com/EOP-Labs/M2TWEOP-library /tmp/M2TWEOP-library
git -C /tmp/M2TWEOP-library rev-parse --short HEAD
```

Primary upstream source URL:

```text
https://github.com/EOP-Labs/M2TWEOP-library
```

Buck2 source docs:

```text
https://buck2.build/docs/
https://buck2.build/docs/prelude/rules/rust/rust_test/
https://buck2.build/docs/prelude/rules/rust/rust_binary/
```

Dependency surface references:

```text
https://github.com/elishacloud/DirectX-Wrappers
https://github.com/ocornut/imgui
https://github.com/ThePhD/sol2
https://github.com/MSeys/sol2_ImGui_Bindings
```

## Current implementation state

The Rust runtime crate is:

```text
crates/m2tweop-rs
```

It currently has an exact Lua contract registry plus source-faithful slices in three categories.

Pure/host-independent:

```text
M2TWEOP.getModPath
M2TWEOP.getModFolderName
M2TWEOP.getPluginPath
M2TWEOP.getGameVersion
M2TWEOP.logGame
```

Trusted host I/O:

```text
M2TWEOP.copyFile
```

`copyFile` is filesystem-mutating and may overwrite destinations. Only route trusted mod scripts / controlled launch paths through it.

Model-backed seeded state:

```text
M2TWEOP.getReligion
M2TWEOP.getCultureID
M2TWEOP.setExpandedString
M2TWEOP.getExpandedString
M2TWEOP.setStratString
M2TWEOP.getStratString
M2TWEOP.setScriptCounter
M2TWEOP.getScriptCounter
M2TWEOP.addBanner
```

Model-backed state represents source-visible game data in Rust. It must be seeded by a future backend and is not proof that native game memory hooks exist. Missing string keys must log and no-op/return empty per upstream. Setting a missing script counter requires the native `scriptCommand("set_event_counter", ...)` path and must not silently invent the counter.

`M2TWEOP.addBanner` is implemented as seeded model-state: upstream scans the game
TGA database for the file path and inserts the banner only when the texture
exists, so Rust exposes `seed_tga_texture` and no-ops when the texture path is
absent.

Known native-hook contracts are registered but intentionally not faked:

```text
M2TWEOP.scriptCommand
M2TWEOP.getRebelFaction
```

`M2TWEOP.scriptCommand` now delegates through the source-backed
`GameBackend::script_command` seam. The default `NoopGameBackend` still returns
explicit `NativeHookRequired`, while test backends can prove exact command/arg
dispatch without faking game behavior. `M2TWEOP.setScriptCounter` follows
upstream fallback behavior by delegating missing counters to
`scriptCommand("set_event_counter", "<name> <value>")`.

`M2TWEOP.callConsole` is represented as a native-hook-required wrapper over
`GameBackend::call_console`; it returns a backend-provided string only when a
real backend exists. Both `callConsole` and `scriptCommand` accept the upstream
`sol::variadic_args` one-argument shape by passing `""` as the missing args
string.

`M2TWEOP.getRebelFaction` remains explicitly `NativeHookRequired` until a real
game-data/userdata backend exists.

`contract_summary()` reports the currently registered Lua API surface, including
implemented vs native-hook-required counts. The macOS dyld marker logs this
summary (`contracts=<n> implemented=<n> native_hooks=<n>`) so sparse live probes
can show which Rust contract surface loaded before any crash.

## Current AGO audit facts

The AGO-specific contract tool is:

```text
tools/ago-eop-contract
```

Last verified real AGO audit showed:

- `useM2TWEOP: Some(true)`
- 148 Lua files scanned
- 271 distinct API/module uses
- 1458 upstream EOP Lua exports detected
- 123 AGO API uses exactly matched to upstream exports
- verdict: `NeedsNativeRustEop`
- latest refreshed audit still shows `M2TWEOP.addBanner` as a high-volume AGO
  API use (49 hits), now represented in `crates/m2tweop-rs` as seeded
  model-state rather than fake native success.

Run a fresh audit when local paths exist:

```sh
MOD="$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"
CARGO_TARGET_DIR=/tmp/ago-eop-contract-target \
  cargo run --manifest-path tools/ago-eop-contract/Cargo.toml -- \
  audit "$MOD" --eop-source /tmp/M2TWEOP-library --max-examples 3
```

## Non-negotiable contract rules

For every EOP API you implement:

1. Find the upstream Lua export in `M2TWEOP-library`.
2. Find the C++ helper/body behind the export.
3. Record the upstream source path/line in `FunctionContract.upstream_source`.
4. Match the exact Lua path and case.
5. Match argument count and practical Lua type shape.
6. Match return behavior, including `nil`, empty string, `-1`, or no-return conventions.
7. Add tests that encode the source-observed behavior.
8. If behavior needs game memory, campaign state, renderer/D3D, or binary hooks, register it as `NativeHookRequired` rather than returning invented data.
9. If behavior is model-backed, expose explicit seed/state methods and preserve upstream missing-key logs/no-op/error behavior.
10. Keep AGO audit verdicts/categories out of the generic runtime. AGO is a consumer-specific manifest source, not the runtime type system.

Useful upstream inspection commands:

```sh
rg '@function M2TWEOP|getCultureID|getReligion|scriptCommand|getRebelFaction' \
  '/tmp/M2TWEOP-library/M2TWEOP Code/M2TWEOP library'

rg 'set_function\\("getReligion"|set_function\\("getCultureID"|getReligionN|getCultureN' \
  '/tmp/M2TWEOP-library/M2TWEOP Code/M2TWEOP library'
```

## End-to-end engineering plan

### Phase 0 — Re-establish context

- Read the files listed above.
- Run `git status --short`.
- Do not assume all modified files are yours; report touched files precisely.
- Run the verification commands before and after behavior changes when relevant.

### Phase 1 — Lock the contract manifest

- Keep improving `tools/ago-eop-contract` so it can map mod Lua usage to upstream source exports exactly.
- Add JSON output or stable machine-readable fields as needed for future automation.
- Keep AGO as the first target, but do not hard-code the runtime crate to AGO.

### Phase 2 — Expand source-faithful pure/stateful APIs

Choose the next API from the real audit priority list when it can be implemented without native hooks.

High-priority AGO-matched APIs include:

```text
M2TWEOP.setExpandedString
M2TWEOP.scriptCommand
M2TWEOP.getRebelFaction
M2TWEOP.getModFolderName
M2TWEOP.addBanner
M2TWEOP.getScriptCounter
M2TWEOP.setScriptCounter
M2TWEOP.getCultureID
M2TWEOP.callConsole
M2TWEOP.getReligion
M2TWEOP.getLocalFactionID
M2TWEOPDU.getEduIndexByType
M2TWEOPDU.getEduEntryByType
M2TWEOP.getModPath
M2TWEOP.setModel
M2TWEOP.getOptions2
```

Do not implement the native-hook items as fake successes. If the API needs engine state, first design the backend trait and tests.

### Phase 3 — Backend abstraction

Before expanding native-hook work, introduce a real platform boundary, not just a diagram:

```text
ContractRegistry / FunctionContract
EopState
GameBackend trait
HostIo trait or module
EopRuntime<B: GameBackend>
WindowsBackend
LinuxBackend
MacOsBackend
```

Responsibilities:

- `ContractRegistry` / `FunctionContract`: exact Lua path, parameter/return contract, source reference, implementation status.
- `EopState`: seeded Rust model of source-visible game tables and counters.
- `GameBackend`: native memory, command, campaign, battle, renderer, and platform hooks.
- `HostIo`: trusted filesystem behavior such as `copyFile`.
- `EopRuntime`: validates Lua calls, updates `EopState`, and delegates backend-required behavior.

The contract layer should stay platform-agnostic. Backend-specific code should be feature-gated or module-gated. AGO audit taxonomy must stay in `tools/ago-eop-contract`; do not reuse AGO verdicts as runtime concepts.

Before choosing crates/APIs for Lua, Mach-O, ELF, PE, memory patching, or process injection, verify official/upstream documentation and cite it in docs/comments.

### Phase 4 — Buck2 build orchestration gate

Buck2 is the intended long-term build orchestrator for this cross-platform, multi-language runtime, but Cargo remains the canonical verifier until Buck2 parity is proven.

Before adding or changing Buck2 files:

1. Verify official Buck2 docs for the relevant rule(s).
2. Keep Cargo manifests/tests working.
3. Add the smallest Buck2 target that mirrors one existing Cargo package.
4. Prove parity with both Cargo and Buck2 test commands.
5. Only then expand Buck2 to the next crate/tool.

Initial interface boundaries to model as build targets:

```text
crates/m2tweop-rs      -> runtime library + unit tests
tools/ago-eop-contract -> contract/audit CLI + tests
tools/ago-extractor    -> installer extractor CLI + tests
platform backends      -> future windows/linux/macos modules or crates
```

Do not delete Cargo verification. The first successful Buck2 milestone is additive parity, not migration.

### Phase 5 — Dependency compatibility surfaces

Read `docs/m2tweop-dependency-surfaces.md` before implementing dependency-adjacent behavior.

Treat these as source-backed compatibility layers:

- `DirectX-Wrappers` / `d3d9.dll` proxy behavior: Windows-only interception reference; Rust needs renderer/hook backend equivalents per OS.
- `Dear ImGui`: immediate-mode GUI API plus platform/renderer backends; Rust must preserve EOP-visible GUI behavior while selecting OS-appropriate rendering hooks.
- `sol2`: C++ Lua binding surface; Rust does not need to port C++ templates, but must reproduce the Lua table/userdata/overload contracts EOP exposes.
- `sol2_ImGui_Bindings`: ImGui Lua API surface; use it as a contract source for Lua names, overloads, enums, and return behavior.

Renderer backend checkpoint:

- macOS/Feral Steam install is Metal-first. Verified local evidence: `Metal.framework`, `MetalPerformanceShaders.framework`, `MetalFX.framework`, `feral.metallib`, and `CMetal*`/`CMetalImGUI` symbols. The installed binary is Mach-O `x86_64`, so in-process hook artifacts must be `x86_64-apple-darwin` even on Apple Silicon; arm64/native applies to launchers and out-of-process tools unless an arm64 game binary appears.
- Windows classic install is D3D9/proxy-first.
- Linux is two targets, not one:
  - Native/Feral Linux: OpenGL/SDL-style backend candidate after binary/runtime inspection.
  - Proton/Wine: D3D9 interception first, with DXVK translating to Vulkan underneath.
  Do not build a generic Linux Vulkan hook layer before proving it is the correct API boundary.

macOS launch evidence captured locally:

- Command: `open -n "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval II Total War.app" --args --features.mod=mods/AGO_V3`
- Result: Apple `.ips` and Feral crash report generated.
- Crash signature: translated `X86-64`, `EXC_BAD_ACCESS` / `SIGSEGV`, address `0x8`, faulting frames inside the game binary.
- `VFS/Local/logs/system.log.txt` was created but 0 bytes, so the crash happens before useful script/system log evidence.
- Treat this as the macOS/Feral repro and process target, not yet proof of the exact EOP API/root cause.
- The Rust macOS boundary crate (`crates/m2tweop-macos`) builds an
  `x86_64-apple-darwin` dylib with stable ABI probe symbols and a dyld load
  marker. `scripts/m2tweop-macos-inject.sh --smoke` verifies the marker against
  a disposable x86_64 host without launching the game.
- The marker includes runtime contract-summary fields:
  `contracts=<n> implemented=<n> native_hooks=<n>`.
- The dylib constructs `MacOsRuntime` around `EopRuntime<MacOsFeralBackend>` on
  load and writes `runtime_ready ... backend=macos-feral`. Calls routed to the
  macOS backend currently log `native_hook_required ... hook=scriptCommand ...`
  or `hook=callConsole ...` and return `NativeHookRequired`; do not treat this
  as a real game hook.
- `MacOsHookProbe` and `tools/m2tw-macos-probe` scan the Feral Mach-O without
  launching the game. The current local probe found x86_64, all required
  command anchors, all structural hook anchors, and verdict
  `ReadyForAddressMapping`.
- The Mach-O probe now parses `LC_SEGMENT_64`, `section_64`, and
  `LC_FUNCTION_STARTS`. It reports string anchor file offsets, unslid VM
  addresses, candidate x86_64 RIP-relative xrefs, nearest function-start
  ranges, and conservative instruction classification. Current representative
  installed-Feral string anchors:
  - `set_event_counter`: `file_offset=0x1c7e19c`, `unslid_vmaddr=0x101c7e19c`
  - `console_command`: `file_offset=0x1c7d653`, `unslid_vmaddr=0x101c7d653`
  - `N6SCRIPT17SET_EVENT_COUNTERE`: `file_offset=0x1b68a52`, `unslid_vmaddr=0x101b68a52`
  - `N6SCRIPT15CONSOLE_COMMANDE`: `file_offset=0x1b6f8d2`, `unslid_vmaddr=0x101b6f8d2`
  Current representative candidate code-section xrefs with function and
  instruction context:
  - `set_event_counter`: `Lea`, reg `rsi`, instruction `0x100118711`, displacement `0x100118714`, function range `0x100118160..0x100118c10`, offset `0x5b4`
  - `reset_display`: `Lea`, reg `rax`, instruction `0x1004db59a`, displacement `0x1004db59d`, function range `0x1004da410..0x1004dd0e0`, offset `0x118d`
  - `message_collation_set`: `Lea`, reg `rax`, instruction `0x1004db9f5`, displacement `0x1004db9f8`, function range `0x1004da410..0x1004dd0e0`, offset `0x15e8`
  - `disable_shortcuts`: `Lea`, reg `rsi`, instruction `0x1006f12e5`, displacement `0x1006f12e8`, function range `0x1006f0e50..0x1006f1480`, offset `0x498`
  - `call_object_shortcut`: `Lea`, reg `rsi`, instruction `0x1006f1297`, displacement `0x1006f129a`, function range `0x1006f0e50..0x1006f1480`, offset `0x44a`
  - `documentation/console_commands.txt`: `Lea`, reg `rsi`, instruction `0x1000fb19e`, displacement `0x1000fb1a1`, function range `0x1000fa3e0..0x1000fb460`, offset `0xdc1`
  Current nearby `call rel32` target groups after those xrefs:
  - `0x1002bf6b0`: 20 hits across `add_money`, `create_unit`,
    `set_event_counter`, `disable_shortcuts`, and `call_object_shortcut`. This
    is the strongest current command-name registration-helper candidate.
  - `0x1004c27a0`: 5 hits across `add_money`, `create_unit`, `kill_faction`,
    `reset_display`, and `message_collation_set`. This is the strongest current
    console/table-entry registration-helper candidate.
  - `0x1004c2bc0`: reached from `documentation/console_commands.txt` and
    bridges to the function containing `## MedievalShell console command listing ##`.
  Current helper-body summaries:
  - `0x1002bf6b0`: range `0x1002bf6b0..0x1002bf780`, file offset
    `0x2bf6b0`, byte length `0xd0`, string xrefs `0`, internal relative calls
    `5`, register moves `8`, argument memory accesses `0`. Representative
    moves include `rbx<-rdx` and `r15<-rsi`.
  - `0x1004c27a0`: range `0x1004c27a0..0x1004c2940`, file offset
    `0x4c27a0`, byte length `0x1a0`, string xrefs `0`, internal relative calls
    `4`, register moves `9`, argument/alias memory accesses `15`.
    `/tmp/m2tw-macos-probe-helper-body-report.txt` shows `rbx<-rdi`, direct
    read `arg1/rdi+0xc`, direct read `arg2/rsi+8`, and later reads/writes
    through `rbx` as the tracked `arg1` alias.
  - `0x1004c2bc0`: range `0x1004c2bc0..0x1004c2de0`, file offset
    `0x4c2bc0`, byte length `0x220`, string xrefs `battle`, `campaign`,
    `battle_ed`, `campaign_ed`; helper-body scanner also sees repeated `rbx`
    reads after `rbx<-rdi`.
  Current argument-flow summaries (`/tmp/m2tw-macos-probe-signature-report.txt`):
  - `0x1002bf6b0`: direct argument evidence exists. The command-name string is
    loaded into `rsi` (`arg2`) and a handler/code target is loaded into `rdx`
    (`arg3`) before the helper call; examples include `set_event_counter`,
    `create_unit`, `add_money`, `disable_shortcuts`, and
    `call_object_shortcut`. Later table registrations also show `rdi` (`arg1`)
    as a `__DATA,__common` slot.
  - `0x1004c27a0`: direct argument scanner reports `direct_args=0`, but the
    helper-call setup and staged/table-entry scanner now record conservative
    command-table evidence: `rdi` (`arg1`) usually moves from `rbx`; `rsi`
    (`arg2`) points at a nearby `__DATA,__common` table-base slot; command
    string is at `field+0`, description at `field+8`, adjacent
    numeric/register fields follow, then the helper call. Current
    installed-binary examples:
    - `reset_display`: call `0x4db5ca`, `arg1=rdi<-rbx`,
      `arg2=rsi->0x103a84c20`, base `0x103a84c28`, `+0` command, `+8`
      description, `+0x10` `rax=-4294967281`.
    - `message_collation_set`: call `0x4dba28`, `arg1=rdi<-rbx`,
      `arg2=rsi->0x103a84dc0`, base `0x103a84dc8`, `+0` command, `+8`
      description, immediates `+0xc=3`, `+0x10=-1`.
    - `kill_faction`: call `0x4dc2c7`, `arg1=rdi<-rbx`,
      `arg2=rsi->0x103a850e8`, base `0x103a850f0`, `+0` command, `+8`
      description, immediates `+0xc=2`, `+0x10=-1`.
    - `add_money`: call `0x4da848`, `arg1=rdi<-rbx`, `arg2=rsi<-rbx`,
      `arg3=rdx<-r14`, base `0x103a846c8`, `+0` command, `+8` description,
      `+0x10` `r15=-4294967278`.
    - `create_unit`: call `0x4da99c`, `arg1=rdi<-rbx`,
      `arg2=rsi->0x103a84740`, base `0x103a84748`, `+0` command, `+8`
      description, `+0x10` `r15` with no local constant in the current scan.
    The scanner invalidates stale register evidence when a later `lea`/load into
    the same register cannot be previewed as a safe C string.
  The probe now turns those static anchors into a non-patching native hook plan
  (`/tmp/m2tw-macos-probe-hook-plan-report.txt`) with status
  `ReadyForShimDesign`:
  - `0x1002bf6b0`: `CommandRegistration`, high confidence, args `rdi`
    registration context, `rsi` command-name C string, `rdx` handler/function
    target.
  - `0x1004c27a0`: `ConsoleTableRegistration`, high confidence, args `rdi`
    console context, `rsi` table base/cursor, optional `rdx` variant payload.
  The dry-run patch plan (`/tmp/m2tw-macos-probe-dry-run-patch-report.txt`)
  validates a 12-byte `movabs rax, imm64; jmp rax` overwrite window for both
  helper families without patching:
  - `0x1002bf6b0`: file offset `0x2bf6b0`, overwrite length `15`, relocated
    whole-instruction count `7`.
  - `0x1004c27a0`: file offset `0x4c27a0`, overwrite length `12`, relocated
    whole-instruction count `6`.
  The trampoline plan (`/tmp/m2tw-macos-probe-trampoline-report.txt`) is
  `ReadyForRuntimeShimResolution` and builds relocation bytes without writing
  process memory:
  - `0x1002bf6b0`: return `0x1002bf6bf`, trampoline length `27`.
  - `0x1004c27a0`: return `0x1004c27ac`, trampoline length `24`.
  Unit tests also cover a no-op shim harness planner that materializes
  NOP-padded patch previews only after all runtime shim addresses are supplied.
  A disposable macOS allocation/protection test copies trampoline bytes into
  anonymous local-process memory and changes protection from read/write to
  read/execute with RAII cleanup, without patching or executing game code.
  The runtime shim resolver exports distinct family-specific no-op shim symbols
  and the guarded install planner pairs those addresses with caller-supplied
  trampoline call-through addresses before declaring `ReadyForGuardedInstall`.
  The shims now support unsafe per-family call-through state and unit tests prove
  the exported shim entrypoints invoke typed void-style original-helper callbacks
  after both trampoline addresses are configured.
  `/tmp/m2tw-macos-helper-callsite-return-report.txt` records representative
  installed-binary callsites where helper returns are not consumed immediately.
  Treat these as static string/data anchors, `lea` instructions, candidate
  function ranges, argument setup rows, staged table slots, nearby helper-call
  targets, shim contract evidence, dry-run patch windows, trampoline byte plans,
  local allocation/protection evidence, exported shim symbols, guarded
  call-through plans, and callsite return-use evidence. `FeralInlinePatch` now
  validates local patch/restore mechanics in disposable anonymous memory (RX ->
  RW, write NOP-padded x86_64 absolute jump bytes, RW -> RX, restore original
  bytes on drop). `FeralLocalGuardedHookHarness` now wires those pieces together
  in disposable local mappings: allocate trampoline memory, protect it RX,
  configure exported shim call-throughs, patch local targets to exported shims,
  and restore/clear on drop. It rejects missing or too-short local patch targets.
  The macOS injection script now has `--dry-run-hooks` and `--runtime-check`,
  which build the runtime, verify distinct exported shim symbols, run the static
  installed-binary hook/trampoline probe, write a report, and collect injected
  no-memory-patched readiness markers. Runtime-check mode logs immediate
  `hook_script_command_readiness`, `hook_catalog_data_mapping`, and
  `hook_address_mapping` markers; when the real Feral image is loaded it also
  starts a non-blocking read-only `hook_script_command_readiness_poll` so dyld
  load-time registry emptiness does not force repeated launcher runs. They are
  still evidence collectors, not live hook implementations or playable EOP.
- Sparse live evidence so far: `DYLD_INSERT_LIBRARIES` loads the Rust dylib; a
  no-patching runtime-check batch observed ready data/address seams in the Feral
  process, but immediate script readiness was `RuntimeRegistryPlanNotReady`
  because the live global registry pointer was empty at mod-init. The async
  poller later observed a populated registry, script-class slot, dynamic class
  pointer, and slid handler factory; the poll timed out because the older Rust
  contract compared the dynamic class-pointer value to the registration-context
  address. Source fix: upstream `scriptCommand` copies `[*scriptClass]`, so the
  Rust lookup now reads the live registration-context qword and compares the
  registry entry against that value. Latest no-launch verification after that
  fix passed 150 `m2tweop-macos` tests, macOS/probe clippy, x86_64 release
  build, script syntax, disposable x86_64 smoke runtime-check, and touched-file
  `git diff --check`. Future live Feral/launcher checks should be sparse and
  batched; prefer unit tests, contract audits, build inspection, and disposable
  x86_64 smoke hosts until several live assertions are ready.

Do not assume a dependency can be dropped just because Rust has an alternative crate. First identify what EOP/AGO observes, then implement that observable contract.

### Phase 6 — Lua binding/runtime integration

Do not guess the Lua runtime. Determine what AGO/EOP requires:

- Lua version expectations from EOP scripts/docs.
- Whether LuaJIT semantics are required.
- How EOP tables/userdata are exposed.
- How Rust should bind exact `M2TWEOP`, `M2TWEOPDU`, `M2TW.*`, and `EOP_*` surfaces.

Only after this source-backed investigation, choose a Rust Lua binding and add it behind tests.

### Phase 7 — Platform hooks

Work platform-by-platform, behind the backend trait:

1. macOS/Feral first for validation.
2. Windows compatibility next/parallel when source hook behavior is well understood.
3. Linux support split into native/Feral OpenGL-style and Proton D3D9→DXVK paths.

Never patch or modify the user’s Steam install destructively. Use read-only inspection and isolated test fixtures unless explicitly authorized.

### Phase 8 — AGO launch validation

Only attempt a playable AGO launch after the audit-required API surface is implemented or safely classified.

Success requires:

- Contract tests pass.
- AGO audit still reports the expected surface.
- The launcher can invoke the native game path.
- AGO reaches real gameplay without the EOP-related crash.

Until then, report progress as implementation readiness, not a complete native port.

## Required verification

Use external target dirs:

```sh
CARGO_TARGET_DIR=/tmp/m2tweop-rs-target cargo test --manifest-path crates/m2tweop-rs/Cargo.toml
CARGO_TARGET_DIR=/tmp/m2tweop-rs-target cargo clippy --manifest-path crates/m2tweop-rs/Cargo.toml --all-targets -- -D warnings
CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo test --manifest-path crates/m2tweop-macos/Cargo.toml
CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo clippy --manifest-path crates/m2tweop-macos/Cargo.toml --all-targets -- -D warnings
CARGO_TARGET_DIR=/tmp/m2tweop-macos-target cargo build --manifest-path crates/m2tweop-macos/Cargo.toml --target x86_64-apple-darwin --release
./scripts/m2tweop-macos-inject.sh --smoke
CARGO_TARGET_DIR=/tmp/m2tw-macos-probe-target cargo test --manifest-path tools/m2tw-macos-probe/Cargo.toml
CARGO_TARGET_DIR=/tmp/ago-eop-contract-target cargo test --manifest-path tools/ago-eop-contract/Cargo.toml
CARGO_TARGET_DIR=/tmp/ago-extractor-target cargo test --manifest-path tools/ago-extractor/Cargo.toml
bash -n scripts/m2tweop-macos-inject.sh
git diff --check
```

If Buck2 targets exist, add:

```sh
buck2 test //...
```

Also run stale-name checks when touching docs:

```sh
grep -R "d[e]eop\\|ago[-]d[e]eop\\|crates/ago[-]eop\\|ago[-]eop-rust-port" \
  -n --exclude-dir=target docs tools crates README.md 2>/dev/null || true
```

## Completion report format

End every session with:

```text
Mode/skills used:
Changed files:
Source evidence:
Verification:
Current implemented API slice:
Native-hook blockers:
Next best slice:
Known risks:
```

Do not claim "native EOP port complete" until real launch/gameplay validation passes.
