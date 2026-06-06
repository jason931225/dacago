#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: ./scripts/m2tweop-macos-inject.sh [--smoke] [--dry-run-hooks] [--launch-game] [--mod mods/AGO_V3] [--log /tmp/file.log]

Builds the Rust M2TWEOP macOS runtime as an x86_64-apple-darwin dylib.
By default this does NOT launch Medieval II; live Feral/launcher testing should
be batched sparingly. Hook dry-run mode records process-local readiness markers
without patching game memory.

Options:
  --smoke              Inject into a disposable x86_64 test host and verify load marker.
  --dry-run-hooks      Run static helper/trampoline probe against the installed Feral Mach-O.
  --runtime-check      In an injected process, verify slid helper addresses/prologues without patching.
  --hook-report PATH   Dry-run hook report path. Default: /tmp/m2tw-macos-probe-trampoline-report.txt
  --enable-live-hooks  Run the gated live no-op install/restore check; requires dry-run/runtime-check launch.
  --enable-live-data-seam
                       Run the gated live data-seam same-bytes write/restore check;
                       requires dry-run/runtime-check launch.
  --enable-live-script-command-smoke
                       Run one gated script-command smoke call after
                       read-only readiness becomes ready; requires dry-run/runtime-check launch.
                       Diagnostic only: game-thread dispatch is not proven.
  --script-command CMD Command for --enable-live-script-command-smoke. Default uses the
                       existing setScriptCounter -> set_event_counter diagnostic path.
  --script-args ARGS   Args string for --script-command. Default: empty string.
  --launch-game        Launch Feral Medieval II with DYLD_INSERT_LIBRARIES. Use sparingly.
  --wait-runtime-check SECONDS
                       After --launch-game, wait for fresh hook_script_command_readiness,
                       hook_script_command_readiness_poll, hook_catalog_data_mapping,
                       and hook_address_mapping markers.
  --mod PATH           Feral --features.mod value. Default: mods/AGO_V3
  --log PATH           Runtime load log path. Default: /tmp/m2tweop-macos-runtime.log
  --help               Show this help.
USAGE
}

smoke=0
dry_run_hooks=0
runtime_check=0
enable_live_hooks=0
enable_live_data_seam=0
enable_live_script_command_smoke=0
launch_game=0
wait_runtime_check=0
mod_path="mods/AGO_V3"
log_path="/tmp/m2tweop-macos-runtime.log"
hook_report="/tmp/m2tw-macos-probe-trampoline-report.txt"
script_command=""
script_args=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --smoke)
      smoke=1
      shift
      ;;
    --dry-run-hooks)
      dry_run_hooks=1
      shift
      ;;
    --runtime-check)
      runtime_check=1
      shift
      ;;
    --hook-report)
      hook_report="${2:?--hook-report requires a value}"
      shift 2
      ;;
    --enable-live-hooks)
      enable_live_hooks=1
      shift
      ;;
    --enable-live-data-seam)
      enable_live_data_seam=1
      shift
      ;;
    --enable-live-script-command-smoke)
      enable_live_script_command_smoke=1
      shift
      ;;
    --script-command)
      script_command="${2:?--script-command requires a value}"
      shift 2
      ;;
    --script-args)
      script_args="${2:?--script-args requires a value}"
      shift 2
      ;;
    --launch-game)
      launch_game=1
      shift
      ;;
    --wait-runtime-check)
      wait_runtime_check="${2:?--wait-runtime-check requires seconds}"
      shift 2
      ;;
    --mod)
      mod_path="${2:?--mod requires a value}"
      shift 2
      ;;
    --log)
      log_path="${2:?--log requires a value}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "This script must run on macOS." >&2
  exit 1
fi

if ! [[ "$wait_runtime_check" =~ ^[0-9]+$ ]]; then
  echo "--wait-runtime-check requires a non-negative integer seconds value." >&2
  exit 2
fi
if [[ "$wait_runtime_check" -gt 0 && "$runtime_check" -ne 1 ]]; then
  echo "--wait-runtime-check requires --runtime-check." >&2
  exit 2
fi
if [[ "$wait_runtime_check" -gt 0 && "$launch_game" -ne 1 ]]; then
  echo "--wait-runtime-check requires --launch-game." >&2
  exit 2
fi
if [[ "$enable_live_hooks" -eq 1 ]]; then
  if [[ "$dry_run_hooks" -ne 1 || "$runtime_check" -ne 1 || "$launch_game" -ne 1 || "$wait_runtime_check" -le 0 ]]; then
    echo "--enable-live-hooks currently requires --dry-run-hooks --runtime-check --launch-game --wait-runtime-check SECONDS." >&2
    echo "This gate performs only a no-op install/restore check; real EOP behavior is still not enabled." >&2
    exit 2
  fi
fi
if [[ "$enable_live_data_seam" -eq 1 ]]; then
  if [[ "$enable_live_hooks" -eq 1 ]]; then
    echo "--enable-live-data-seam cannot be combined with --enable-live-hooks; batch one live write family per launcher run." >&2
    exit 2
  fi
  if [[ "$enable_live_script_command_smoke" -eq 1 ]]; then
    echo "--enable-live-data-seam cannot be combined with --enable-live-script-command-smoke; batch one live write/call family per launcher run." >&2
    exit 2
  fi
  if [[ "$dry_run_hooks" -ne 1 || "$runtime_check" -ne 1 || "$launch_game" -ne 1 || "$wait_runtime_check" -le 0 ]]; then
    echo "--enable-live-data-seam currently requires --dry-run-hooks --runtime-check --launch-game --wait-runtime-check SECONDS." >&2
    echo "This gate performs only a same-bytes data-seam write/restore check; real EOP behavior is still not enabled." >&2
    exit 2
  fi
fi
if [[ "$enable_live_script_command_smoke" -eq 1 ]]; then
  if [[ "$enable_live_hooks" -eq 1 ]]; then
    echo "--enable-live-script-command-smoke cannot be combined with --enable-live-hooks; batch one live write/call family per launcher run." >&2
    exit 2
  fi
  if [[ "$dry_run_hooks" -ne 1 || "$runtime_check" -ne 1 || "$launch_game" -ne 1 || "$wait_runtime_check" -le 0 ]]; then
    echo "--enable-live-script-command-smoke currently requires --dry-run-hooks --runtime-check --launch-game --wait-runtime-check SECONDS." >&2
    echo "This gate performs one script-command smoke call only; real EOP behavior is still not enabled." >&2
    exit 2
  fi
fi
if [[ -n "$script_command" && "$enable_live_script_command_smoke" -ne 1 ]]; then
  echo "--script-command requires --enable-live-script-command-smoke." >&2
  exit 2
fi
if [[ -n "$script_args" && -z "$script_command" ]]; then
  echo "--script-args requires --script-command." >&2
  exit 2
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"
manifest="$repo_root/crates/m2tweop-macos/Cargo.toml"
target_dir="${M2TWEOP_MACOS_TARGET_DIR:-/tmp/m2tweop-macos-target}"
dylib="$target_dir/x86_64-apple-darwin/release/libm2tweop_macos.dylib"
game_app="${MEDIEVAL2_APP:-$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval II Total War.app}"
game_bin="$game_app/Contents/MacOS/Medieval II Total War"
probe_manifest="$repo_root/tools/m2tw-macos-probe/Cargo.toml"
probe_target_dir="${M2TW_MACOS_PROBE_TARGET_DIR:-/tmp/m2tw-macos-probe-target}"
hook_mode="disabled"
if [[ "$enable_live_script_command_smoke" -eq 1 ]]; then
  hook_mode="live-script-command-smoke-check"
elif [[ "$enable_live_data_seam" -eq 1 ]]; then
  hook_mode="live-data-seam-noop-restore-check"
elif [[ "$enable_live_hooks" -eq 1 ]]; then
  hook_mode="live-noop-restore-check"
elif [[ "$runtime_check" -eq 1 ]]; then
  hook_mode="runtime-check"
elif [[ "$dry_run_hooks" -eq 1 ]]; then
  hook_mode="dry-run"
fi

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  "$@"
}

wait_for_runtime_check_marker() {
  local deadline="$1"
  local waited=0

  while [[ "$waited" -le "$deadline" ]]; do
    if [[ "$enable_live_script_command_smoke" -eq 1 && -f "$log_path" ]]; then
      if grep -q "hook_script_command_smoke status=executed" "$log_path"; then
        run grep -q "memory_written=true" "$log_path"
        run grep -q "native_called=true" "$log_path"
        echo "Live script-command smoke marker observed after ${waited}s:"
        grep "hook_script_command_readiness\\|hook_script_command_smoke\\|hook_catalog_data_mapping\\|hook_address_mapping" "$log_path"
        return 0
      fi
      if grep -q "hook_script_command_smoke status=failed\\|hook_script_command_smoke status=skipped\\|hook_script_command_smoke status=spawn_failed" "$log_path"; then
        echo "Live script-command smoke gate did not execute:" >&2
        grep "hook_script_command_readiness\\|hook_script_command_smoke\\|hook_catalog_data_mapping\\|hook_address_mapping" "$log_path" >&2
        return 1
      fi
    fi
    if [[ "$enable_live_data_seam" -eq 1 && -f "$log_path" ]]; then
      if grep -q "hook_catalog_data_noop status=restored" "$log_path" && grep -q "hook_address_mapping " "$log_path"; then
        run grep -q "memory_patched=true" "$log_path"
        echo "Live data-seam no-op write/restore marker observed after ${waited}s:"
        grep "hook_catalog_data_mapping\\|hook_catalog_data_noop\\|hook_address_mapping" "$log_path"
        return 0
      fi
      if grep -q "hook_catalog_data_noop status=failed\\|hook_catalog_data_noop status=skipped" "$log_path"; then
        echo "Live data-seam no-op gate did not reach restored state:" >&2
        grep "hook_catalog_data_mapping\\|hook_catalog_data_noop\\|hook_address_mapping" "$log_path" >&2
        return 1
      fi
    fi
    if [[ "$enable_live_hooks" -eq 1 && -f "$log_path" ]]; then
      if grep -q "hook_live_noop status=restored" "$log_path"; then
        run grep -q "memory_restored=true" "$log_path"
        echo "Live no-op install/restore marker observed after ${waited}s:"
        grep "hook_inline_patch_protection\\|hook_catalog_data_mapping\\|hook_address_mapping\\|hook_live_noop" "$log_path"
        return 0
      fi
      if grep -q "hook_live_noop status=install_failed\\|hook_live_noop status=skipped" "$log_path"; then
        echo "Live no-op gate did not reach restored state:" >&2
        grep "hook_inline_patch_protection\\|hook_catalog_data_mapping\\|hook_address_mapping\\|hook_live_noop" "$log_path" >&2
        return 1
      fi
    fi
    if [[ -f "$log_path" ]] && grep -q "hook_address_mapping " "$log_path"; then
      if [[ "$enable_live_hooks" -eq 1 ]]; then
        sleep 1
        waited=$((waited + 1))
        continue
      fi
      if [[ "$enable_live_script_command_smoke" -eq 1 ]]; then
        sleep 1
        waited=$((waited + 1))
        continue
      fi
      if ! grep -q "hook_script_command_readiness " "$log_path"; then
        sleep 1
        waited=$((waited + 1))
        continue
      fi
      if ! grep -q "hook_script_command_readiness_poll " "$log_path"; then
        sleep 1
        waited=$((waited + 1))
        continue
      fi
      if grep -q "hook_script_command_readiness_poll status=spawn_failed" "$log_path"; then
        echo "Runtime-check readiness poll failed to spawn:" >&2
        grep "hook_script_command_readiness\\|hook_catalog_data_mapping\\|hook_address_mapping" "$log_path" >&2
        return 1
      fi
      run grep -q "no_memory_patched=true" "$log_path"
      run grep -q "hook_script_command_readiness " "$log_path"
      run grep -q "hook_script_command_readiness_poll " "$log_path"
      echo "Runtime-check marker observed after ${waited}s:"
      grep "hook_script_command_readiness\\|hook_catalog_data_mapping\\|hook_address_mapping" "$log_path"
      return 0
    fi
    sleep 1
    waited=$((waited + 1))
  done

  echo "Timed out after ${deadline}s waiting for runtime-check readiness/address markers in $log_path" >&2
  if [[ -f "$log_path" ]]; then
    echo "--- $log_path tail ---" >&2
    tail -40 "$log_path" >&2
  fi
  return 1
}

if ! rustup target list --installed | grep -qx 'x86_64-apple-darwin'; then
  run rustup target add x86_64-apple-darwin
fi

run env CARGO_TARGET_DIR="$target_dir" cargo build --manifest-path "$manifest" --target x86_64-apple-darwin --release
run file "$dylib"
symbols="$(nm -gU "$dylib")"
printf '%s\n' "$symbols"
grep -q "_m2tweop_macos_runtime_abi_version" <<< "$symbols"
grep -q "_m2tweop_macos_runtime_loaded" <<< "$symbols"
grep -q "_m2tweop_macos_runtime_name" <<< "$symbols"
grep -q "_m2tweop_macos_runtime_target_triple" <<< "$symbols"
grep -q "_m2tweop_macos_noop_command_registration_shim" <<< "$symbols"
grep -q "_m2tweop_macos_noop_console_table_registration_shim" <<< "$symbols"
command_shim_addr="$(awk '/_m2tweop_macos_noop_command_registration_shim$/ {print $1}' <<< "$symbols")"
console_shim_addr="$(awk '/_m2tweop_macos_noop_console_table_registration_shim$/ {print $1}' <<< "$symbols")"
if [[ -z "$command_shim_addr" || -z "$console_shim_addr" || "$command_shim_addr" == "$console_shim_addr" ]]; then
  echo "Expected distinct no-op shim entrypoints, got command=$command_shim_addr console=$console_shim_addr" >&2
  exit 1
fi

if [[ "$smoke" -eq 1 ]]; then
  host_dir="$(mktemp -d)"
  host_c="$host_dir/host.c"
  host_bin="$host_dir/host-x86_64"
  cat > "$host_c" <<'C_EOF'
int main(int argc, char **argv) { (void)argc; (void)argv; return 0; }
C_EOF
  run clang -target x86_64-apple-macosx10.12 "$host_c" -o "$host_bin"
  rm -f "$log_path"
  run env \
    M2TWEOP_MACOS_LOG="$log_path" \
    M2TWEOP_MACOS_HOOK_MODE="$hook_mode" \
    M2TWEOP_MACOS_HOOK_REPORT="$hook_report" \
    M2TWEOP_MACOS_GAME_BIN="$game_bin" \
    M2TWEOP_MACOS_SCRIPT_COMMAND="$script_command" \
    M2TWEOP_MACOS_SCRIPT_ARGS="$script_args" \
    DYLD_INSERT_LIBRARIES="$dylib" \
    "$host_bin" "--features.mod=$mod_path"
  run grep -q "loaded name=m2tweop-macos abi=1 target=x86_64-apple-darwin mod=$mod_path" "$log_path"
  run grep -q "hook_runtime mode=$hook_mode" "$log_path"
  run grep -q "live_patching=false" "$log_path"
  run grep -q "no_memory_patched=true" "$log_path"
  if [[ "$dry_run_hooks" -eq 1 ]]; then
    run grep -q "report=$hook_report" "$log_path"
  fi
  if [[ "$runtime_check" -eq 1 ]]; then
    run grep -q "hook_address_mapping " "$log_path"
    if [[ -f "$game_bin" ]]; then
      run grep -q "hook_script_command_readiness " "$log_path"
      run grep -q "hook_catalog_data_seam " "$log_path"
      run grep -q "hook_catalog_data_mapping " "$log_path"
    fi
    run grep -q "no_memory_patched=true" "$log_path"
  fi
  cat "$log_path"
fi

if [[ "$dry_run_hooks" -eq 1 ]]; then
  if [[ ! -f "$game_bin" ]]; then
    echo "Game binary not found for hook dry-run: $game_bin" >&2
    exit 1
  fi
  run env CARGO_TARGET_DIR="$probe_target_dir" cargo run --manifest-path "$probe_manifest" -- "$game_bin" > "$hook_report"
  run grep -q "native hook plan: status=ReadyForShimDesign helper_signatures=2" "$hook_report"
  run grep -q "dry-run patch plan: status=ReadyForDryRunOnly function_patches=2" "$hook_report"
  run grep -q "trampoline plan: status=ReadyForRuntimeShimResolution function_trampolines=2" "$hook_report"
  run grep -q "function_trampoline: target=0x1002bf6b0 kind=CommandRegistration" "$hook_report"
  run grep -q "function_trampoline: target=0x1004c27a0 kind=ConsoleTableRegistration" "$hook_report"
  cat <<HOOK_EOF

Hook install dry-run report:
  $hook_report

Dry-run only: no process memory was patched. Real EOP hook behavior remains
refused; live gates are limited to explicit batched diagnostics.
HOOK_EOF
fi

cat <<INFO_EOF

Built runtime dylib:
  $dylib

Hook mode:
  dry-run report: $([[ "$dry_run_hooks" -eq 1 ]] && printf '%s' "$hook_report" || printf 'not requested')
  runtime check: $([[ "$runtime_check" -eq 1 ]] && printf 'requested' || printf 'not requested')
  live no-op restore: $([[ "$enable_live_hooks" -eq 1 ]] && printf 'requested' || printf 'not requested')
  live data-seam no-op restore: $([[ "$enable_live_data_seam" -eq 1 ]] && printf 'requested' || printf 'not requested')
  live script-command smoke: $([[ "$enable_live_script_command_smoke" -eq 1 ]] && { if [[ -n "$script_command" ]]; then printf 'requested command=%s args=%s' "$script_command" "$script_args"; else printf 'requested default=set_event_counter'; fi; } || printf 'not requested')
  real EOP behavior: not enabled in this build

INFO_EOF
if [[ "$enable_live_script_command_smoke" -eq 1 ]]; then
  cat <<SCRIPT_SMOKE_WARNING
WARNING: live script-command smoke is a crash-capable diagnostic. It waits for
readiness and calls one guarded script-command path, but a source-complete
game-thread dispatch seam is not proven yet. Command: $([[ -n "$script_command" ]] && printf '%s' "$script_command" || printf 'set_event_counter(default)')

SCRIPT_SMOKE_WARNING
fi

printf '\nBatched live launch command (not run unless --launch-game was supplied):\n  open -n'
printf ' --env %q' "M2TWEOP_MACOS_LOG=$log_path"
printf ' --env %q' "M2TWEOP_MACOS_HOOK_MODE=$hook_mode"
printf ' --env %q' "M2TWEOP_MACOS_HOOK_REPORT=$hook_report"
printf ' --env %q' "M2TWEOP_MACOS_GAME_BIN=$game_bin"
printf ' --env %q' "M2TWEOP_MACOS_SCRIPT_COMMAND=$script_command"
printf ' --env %q' "M2TWEOP_MACOS_SCRIPT_ARGS=$script_args"
printf ' --env %q' "DYLD_INSERT_LIBRARIES=$dylib"
printf ' %q --args %q\n' "$game_app" "--features.mod=$mod_path"

if [[ "$launch_game" -eq 1 ]]; then
  if [[ ! -d "$game_app" ]]; then
    echo "Game app not found: $game_app" >&2
    exit 1
  fi
  if [[ "$wait_runtime_check" -gt 0 ]]; then
    rm -f "$log_path"
  fi
  run open -n \
    --env "M2TWEOP_MACOS_LOG=$log_path" \
    --env "M2TWEOP_MACOS_HOOK_MODE=$hook_mode" \
    --env "M2TWEOP_MACOS_HOOK_REPORT=$hook_report" \
    --env "M2TWEOP_MACOS_GAME_BIN=$game_bin" \
    --env "M2TWEOP_MACOS_SCRIPT_COMMAND=$script_command" \
    --env "M2TWEOP_MACOS_SCRIPT_ARGS=$script_args" \
    --env "DYLD_INSERT_LIBRARIES=$dylib" \
    "$game_app" --args "--features.mod=$mod_path"
  if [[ "$wait_runtime_check" -gt 0 ]]; then
    wait_for_runtime_check_marker "$wait_runtime_check"
  fi
fi
