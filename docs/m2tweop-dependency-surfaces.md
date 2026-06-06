# M2TWEOP Dependency Compatibility Surfaces

## Purpose
The Rust EOP/M2TWEOP runtime will likely need to reimplement or adapt key upstream dependency surfaces, not just EOP's own Lua functions. Treat these dependencies as source-backed compatibility contracts whose observable behavior must be preserved while the implementation becomes OS-appropriate.

## Source references
- EOP source: `https://github.com/EOP-Labs/M2TWEOP-library`
- D3D9 wrapper reference: `https://github.com/elishacloud/DirectX-Wrappers`
- GUI library: `https://github.com/ocornut/imgui`
- Lua binding: `https://github.com/ThePhD/sol2`
- ImGui Lua binding: `https://github.com/MSeys/sol2_ImGui_Bindings`

## Porting rule
Do not port dependency internals blindly. First identify what EOP or AGO can observe:

1. Lua API names, parameters, overloads, return values, errors, and userdata shape.
2. GUI behavior and event/input behavior visible to scripts or players.
3. Renderer hook points and texture/draw-list behavior needed by overlays.
4. Game-process hook behavior needed for campaign/battle/runtime state.
5. File/system side effects.

Then implement the smallest Rust/backend surface that preserves those observations.

## Dependency matrix

| Upstream dependency | What upstream uses it for | Cross-platform Rust direction |
| --- | --- | --- |
| DirectX-Wrappers / `d3d9.dll` proxy | Windows DLL proxy/interception around DirectX/Direct3D calls for overlays and injected behavior. | Model as a renderer/hook backend. Windows may use a D3D9 proxy backend; macOS/Linux must use OS/game-appropriate hook/render backends instead of assuming `d3d9.dll` exists. |
| Dear ImGui | Immediate-mode GUI and overlay widgets. | Preserve EOP-visible ImGui behavior. Use or implement platform/renderer backends per OS; do not bake in Win32/D3D9 assumptions. |
| sol2 | C++ binding layer that exposes C++ functions/types to Lua. | Rust does not need C++ template parity, but must reproduce the Lua table/userdata/overload/error contracts that sol2 exposed to EOP scripts. |
| sol2_ImGui_Bindings | ImGui Lua API surface based on sol2. | Treat as a Lua contract source for ImGui names, overloads, enums, and return behavior; implement a Rust Lua binding that mirrors the observable Lua API. |

## Renderer/backend decision checkpoint

Current direction:

| Target | Renderer/hook direction | Confidence | Challenge / failure mode |
| --- | --- | --- | --- |
| macOS Steam/Feral Medieval II | **Metal-first** `MacMetalBackend`. | High for the installed Feral app. Local probe shows `Metal.framework`, `MetalPerformanceShaders.framework`, `MetalFX.framework`, `feral.metallib`, and many `CMetal*` symbols. | The installed game binary is **Mach-O x86_64**, not arm64. On Apple Silicon the launcher/tools can be native/universal, but any in-process hook/dylib must match the game process architecture (`x86_64-apple-darwin`) unless a native arm64 game binary exists. |
| Windows classic Medieval II | **D3D9/proxy-first** `WindowsD3D9Backend`. | High for EOP lineage. DirectX-Wrappers is explicitly a DirectX/Direct3D DLL proxy, including `d3d9.dll`. | Do not let D3D9 shapes leak into the generic runtime; Windows EOP hook addresses/assembly are not portable to Feral macOS. |
| Linux native/Feral | **OpenGL/SDL-style native backend candidate** (`LinuxFeralOpenGlBackend`) after binary/runtime inspection. | Medium. The Feral Linux readme confirms a Linux port and lists Mesa-era graphics-driver requirements plus SDL/Mojoshader attributions; user-provided runtime knowledge says this path uses OpenGL wrappers. | Native Feral ports may diverge from Windows game behavior and can be weaker for heavily modded installs. Do not assume this is the first Linux validation path for AGO/EOP. |
| Linux Proton/Wine | **D3D9 interception first, DXVK/Vulkan underneath** (`LinuxProtonD3D9DxvkBackend`). | High for mod compatibility direction, pending actual Linux test host. M2TW was originally D3D9 and Proton/DXVK translates D3D9 to Vulkan after the Windows API boundary. | A pure Vulkan overlay/hook may be too late or not source-faithful for EOP because scripts/overlays expect the Windows D3D9-era interception semantics before DXVK translation. |

Local macOS evidence captured on the Steam install:

```text
Medieval II Total War.app/Contents/MacOS/Medieval II Total War: Mach-O 64-bit executable x86_64
otool -L: Metal.framework, MetalPerformanceShaders.framework, QuartzCore.framework, MetalFX.framework
resources: Contents/Resources/feral.metallib
strings: CMetalDevice, CMacMetalDevice, CMetalImGUI, CMetalRenderPipelineCache, using namespace metal
codesign: hardened runtime enabled, but entitlements include allow-dyld-environment-variables,
          allow-unsigned-executable-memory, and disable-library-validation
```

Interpretation: macOS should target Metal, but "native on Apple Silicon" cannot mean an arm64 in-process runtime for this installed game binary. The first macOS hook build should be x86_64 and Rosetta-compatible, with arm64/universal only for out-of-process tooling and launchers.

Current Rust macOS boundary:

- `crates/m2tweop-macos` produces `libm2tweop_macos.dylib` for `x86_64-apple-darwin`.
- The dylib exports C ABI probe symbols and writes a dyld load marker.
- The dylib now constructs a `MacOsRuntime` with `EopRuntime<MacOsFeralBackend>` on load and records a `runtime_ready` marker. Script-command calls through this backend are logged as native-hook-required attempts until a real Feral script-command hook is mapped.
- `crates/m2tweop-macos::MacOsHookProbe` plus `tools/m2tw-macos-probe` provide a read-only static hook-anchor check. The current installed Feral Mach-O is x86_64 and contains all required command/script anchors, so the next hook step is call-site/symbol-reference mapping around those anchors, not more launch probing.
- The probe now parses `LC_SEGMENT_64` load commands plus `section_64` entries and prints file offsets, unslid VM addresses, and candidate x86_64 RIP-relative xrefs for string anchors. Current representative anchors:
  - `set_event_counter`: `file_offset=0x1c7e19c`, `unslid_vmaddr=0x101c7e19c`
  - `console_command`: `file_offset=0x1c7d653`, `unslid_vmaddr=0x101c7d653`
  - `N6SCRIPT17SET_EVENT_COUNTERE`: `file_offset=0x1b68a52`, `unslid_vmaddr=0x101b68a52`
  - `N6SCRIPT15CONSOLE_COMMANDE`: `file_offset=0x1b6f8d2`, `unslid_vmaddr=0x101b6f8d2`
  Current representative code-section xrefs with `LC_FUNCTION_STARTS` and instruction context:
  - `set_event_counter`: `Lea`, reg `rsi`, instruction `0x100118711`, function range `0x100118160..0x100118c10`, offset `0x5b4`
  - `reset_display`: `Lea`, reg `rax`, instruction `0x1004db59a`, function range `0x1004da410..0x1004dd0e0`, offset `0x118d`
  - `message_collation_set`: `Lea`, reg `rax`, instruction `0x1004db9f5`, function range `0x1004da410..0x1004dd0e0`, offset `0x15e8`
  - `disable_shortcuts`: `Lea`, reg `rsi`, instruction `0x1006f12e5`, function range `0x1006f0e50..0x1006f1480`, offset `0x498`
  - `call_object_shortcut`: `Lea`, reg `rsi`, instruction `0x1006f1297`, function range `0x1006f0e50..0x1006f1480`, offset `0x44a`
  - `documentation/console_commands.txt`: `Lea`, reg `rsi`, instruction `0x1000fb19e`, function range `0x1000fa3e0..0x1000fb460`, offset `0xdc1`
  Nearby `call rel32` grouping after those xrefs now points at two high-value
  helper candidates:
  - `0x1002bf6b0` has 20 hits across `add_money`, `create_unit`,
    `set_event_counter`, `disable_shortcuts`, and `call_object_shortcut`; this
    is the strongest current command-name registration-helper candidate.
  - `0x1004c27a0` has 5 hits across `add_money`, `create_unit`,
    `kill_faction`, `reset_display`, and `message_collation_set`; this is the
    strongest current console/table-entry registration-helper candidate.
  - `0x1004c2bc0` is reached from `documentation/console_commands.txt` and
    immediately bridges to the function containing
    `## MedievalShell console command listing ##`.
  The probe now also summarizes helper bodies:
  - `0x1002bf6b0`: range `0x1002bf6b0..0x1002bf780`, file offset
    `0x2bf6b0`, byte length `0xd0`, no direct helper-body string xrefs, 5
    internal relative calls, 8 register moves, and no direct arg-register memory
    accesses in the current conservative scanner. Representative moves include
    `rbx<-rdx` and `r15<-rsi`.
  - `0x1004c27a0`: range `0x1004c27a0..0x1004c2940`, file offset
    `0x4c27a0`, byte length `0x1a0`, no direct helper-body string xrefs, 4
    internal relative calls, 9 register moves, and 15 arg-register/alias memory
    accesses. `/tmp/m2tw-macos-probe-helper-body-report.txt` shows
    `rbx<-rdi`, direct read `arg1/rdi+0xc`, direct read `arg2/rsi+8`, and
    later reads/writes through `rbx` as a tracked `arg1` alias.
  - `0x1004c2bc0`: range `0x1004c2bc0..0x1004c2de0`, file offset
    `0x4c2bc0`, byte length `0x220`, with direct string xrefs to `battle`,
    `campaign`, `battle_ed`, and `campaign_ed`, plus repeated `rbx` memory
    reads after `rbx<-rdi`.
  The argument-flow pass is intentionally conservative and uses Apple’s x86_64
  psABI rule for ordinary function calls. Current report: `/tmp/m2tw-macos-probe-signature-report.txt`.
  - Calls into `0x1002bf6b0` load the command-name string into `rsi` (`arg2`)
    and a handler/code target into `rdx` (`arg3`) before the helper call; later
    table registrations also show `rdi` (`arg1`) as a `__DATA,__common` slot.
    Examples include `set_event_counter`, `create_unit`, `add_money`,
    `disable_shortcuts`, and `call_object_shortcut`.
  - Calls into `0x1004c27a0` still show no direct argument-register string load,
    but the helper-call setup is now visible: `rdi` (`arg1`) is moved from
    `rbx`; `rsi` (`arg2`) points at a nearby `__DATA,__common` table-base slot
    for `reset_display`, `message_collation_set`, `kill_faction`, and
    `create_unit`; the `add_money` variant uses `rsi<-rbx` and `rdx<-r14`.
    The staged/table-entry pass captures the table content: `lea rax,
    [rip+cstring]`, `mov [rip+slot], rax`, adjacent description/numeric/register
    fields, then the helper call. Current installed-binary evidence includes:
    - `reset_display` (`0x4db5ca`): `arg1=rdi<-rbx`, `arg2=rsi->0x103a84c20`,
      base `0x103a84c28`, command at `+0`, description at `+8`, packed
      register field `rax=-4294967281` at `+0x10`.
    - `message_collation_set` (`0x4dba28`): `arg1=rdi<-rbx`,
      `arg2=rsi->0x103a84dc0`, base `0x103a84dc8`, command at `+0`,
      description at `+8`, immediates `+0xc=3`, `+0x10=-1`.
    - `kill_faction` (`0x4dc2c7`): `arg1=rdi<-rbx`, `arg2=rsi->0x103a850e8`,
      base `0x103a850f0`, command at `+0`, description at `+8`, immediates
      `+0xc=2`, `+0x10=-1`.
    - `add_money` (`0x4da848`): `arg1=rdi<-rbx`, `arg2=rsi<-rbx`,
      `arg3=rdx<-r14`, base `0x103a846c8`, command at `+0`, description at
      `+8`, packed register field `r15=-4294967278` at `+0x10`.
    - `create_unit` (`0x4da99c`): `arg1=rdi<-rbx`, `arg2=rsi->0x103a84740`,
      base `0x103a84748`, command at `+0`, description at `+8`, register
      field `r15` at `+0x10` with no local constant in the current scan window.
  These are static string/data anchors, `lea` instructions, candidate function
  ranges, argument setup rows, staged table slots, and nearby helper-call
  targets. The probe now combines them into a non-patching native hook plan
  (`/tmp/m2tw-macos-probe-hook-plan-report.txt`) with status
  `ReadyForShimDesign`:
  - `0x1002bf6b0` classified as `CommandRegistration`, high confidence, with
    `rdi` registration context, `rsi` command-name C string, and `rdx`
    handler/function target.
  - `0x1004c27a0` classified as `ConsoleTableRegistration`, high confidence,
    with `rdi` console context, `rsi` table base/cursor, and optional `rdx`
    variant payload.
  The dry-run patch plan (`/tmp/m2tw-macos-probe-dry-run-patch-report.txt`)
  is also `ReadyForDryRunOnly` for a 12-byte absolute-jump encoding:
  - `0x1002bf6b0`: file offset `0x2bf6b0`, overwrite length `15`, 7 whole
    prologue instructions to relocate.
  - `0x1004c27a0`: file offset `0x4c27a0`, overwrite length `12`, 6 whole
    prologue instructions to relocate.
  The trampoline plan (`/tmp/m2tw-macos-probe-trampoline-report.txt`) is
  `ReadyForRuntimeShimResolution` and relocates those exact prologue bytes into
  non-patching trampoline byte plans: command helper return `0x1002bf6bf`,
  trampoline length `27`; console/table helper return `0x1004c27ac`, trampoline
  length `24`. Unit tests also cover a no-op shim harness planner that refuses
  to produce patch previews unless every helper family has a resolved runtime
  shim address. A disposable macOS allocation/protection test now copies one
  trampoline byte plan into anonymous local-process memory and changes it from
  read/write to read/execute with RAII cleanup; it does not patch or execute game
  code. The runtime shim resolver now exports distinct family-specific no-op shim
  entrypoints and a guarded install planner pairs those shim addresses with
  caller-supplied trampoline call-through addresses before producing
  `ReadyForGuardedInstall`. The exported shims can now be configured with unsafe
  per-family call-through trampoline addresses and tests prove they invoke typed
  void-style original-helper callbacks. `/tmp/m2tw-macos-helper-callsite-return-report.txt`
  records representative installed-binary callsites where the helper return value
  is not consumed immediately after return. `FeralInlinePatch` now validates the
  local patch/restore mechanics in disposable anonymous memory: RX -> RW, write
  NOP-padded x86_64 absolute jump bytes, RW -> RX, and restore original bytes on
  drop. `FeralLocalGuardedHookHarness` now wires those pieces together in
  disposable local mappings: allocate per-family trampoline memory, protect it
  RX, configure exported shim call-through addresses, patch local target mappings
  to the exported shims, and restore/clear on drop. It rejects missing or too-short
  local targets. The macOS injection script now has `--dry-run-hooks`, which
  builds the runtime, verifies distinct exported shim symbols, runs the static
  installed-binary hook/trampoline probe, writes a report, and states that no
  process memory was patched. `--enable-live-hooks` exits with status `2` and
  refuses live hook patching in this build. They are still not live hook
  implementations. The next native-hook slice is a runtime-only dry-run marker
  inside the injected dylib, so a batched Feral launch can confirm the dylib sees
  hook readiness without patching.
- `scripts/m2tweop-macos-inject.sh --smoke` verifies injection into a disposable x86_64 host.
- A single Feral-process probe confirmed `DYLD_INSERT_LIBRARIES` can load the dylib and write the marker before the known AGO crash. Do not repeat live Feral/launcher probes for one-off checks; batch them after multiple static/native-hook assertions are ready.

## OS adjustment strategy

### Windows
- Preserve the original D3D9/proxy-hook compatibility path where needed.
- Keep Windows-specific code behind a `WindowsBackend`.
- Do not let Windows proxy assumptions define the generic runtime API.

### macOS
- Treat the Feral/native Medieval II process as the first validation target.
- Use a Metal renderer backend for the current Steam/Feral app, while keeping renderer discovery explicit for future app variants.
- Build in-process hook artifacts for the actual process architecture (`x86_64` for the current Feral Steam app), not the host CPU architecture.
- Do not emulate `d3d9.dll`; implement the equivalent overlay/hook contract for the native process.
- Keep live launcher/game tests batched and sparse; use local x86_64 smoke hosts for repeated injection checks.

### Linux
- Treat Linux as two distinct targets, not one renderer:
  - **Native/Feral Linux:** likely OpenGL-wrapper path; validate with the actual Linux binary before implementing.
  - **Proton/Wine:** D3D9 interception remains the likely source-faithful API boundary, with DXVK translating to Vulkan underneath.
- Do not implement a generic "Linux Vulkan" backend until the runtime path proves that Vulkan is the correct hook layer.
- Keep Linux renderer/process hooks behind explicit `LinuxFeralOpenGlBackend` and `LinuxProtonD3D9DxvkBackend`-style modules once implementation begins.
- Validate against the actual Linux runtime target before exposing a playable path.

## Interface seams to create

- `RendererBackend` — render hook, texture upload, draw list submission, frame lifecycle.
- `PlatformInputBackend` — mouse, keyboard, focus, cursor, clipboard.
- `LuaBindingBackend` — Lua state, table registration, userdata, overload resolution, error conventions.
- `GameHookBackend` — memory hooks, campaign/battle state, script commands, event counters.
- `HostIo` — trusted filesystem side effects such as `M2TWEOP.copyFile`.

These seams should be source-faithful but not dependency-shaped when the original dependency is OS-specific. For example, `RendererBackend` should not be named `D3D9Backend` in the generic runtime.

## Verification expectations

- Add contract tests for Lua-visible APIs before implementing bindings.
- Add backend-agnostic tests for runtime dispatch and error behavior.
- Add per-OS backend smoke tests only when the OS-specific hook path exists.
- Keep Cargo tests as canonical until Buck2 reproduces them.
- Do not claim dependency compatibility until source-backed tests cover the observable surface.
