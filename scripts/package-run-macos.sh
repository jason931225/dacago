#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: ./scripts/package-run-macos.sh [--no-open] [--dry-run] <target-dir-or-installer-dir>

macOS replacement for:
  fyne package -release -os windows && xcopy /Y AGO_Launcher.exe <mod-dir>\AGO_Launcher.exe && <mod-dir>\AGO_Launcher.exe

Examples:
  ./scripts/package-run-macos.sh /Users/jasonlee/Downloads/AGO_V3_Installer
  ./scripts/package-run-macos.sh "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"
  ./scripts/package-run-macos.sh --no-open /Users/jasonlee/Downloads/AGO_V3_Installer

Notes:
  - Copies AGO_Launcher.app into an extracted target mod folder.
  - If you pass the AGO_V3_Installer directory, this script builds and uses the
    local Rust ago-extractor first, then falls back to external Inno extractors.
  - Does not run Windows .exe files natively.
USAGE
}

open_app=1
dry_run=0
target_dir=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-open)
      open_app=0
      shift
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [[ -n "$target_dir" ]]; then
        echo "Only one target directory is supported." >&2
        usage >&2
        exit 2
      fi
      target_dir="$1"
      shift
      ;;
  esac
done

if [[ -z "$target_dir" ]]; then
  echo "Missing target directory." >&2
  usage >&2
  exit 2
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "This script packages the macOS .app build and must be run on macOS." >&2
  exit 1
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"
src_dir="$repo_root/src"
target_dir="$(cd "$(dirname "$target_dir")" && pwd)/$(basename "$target_dir")"
app_name="AGO_Launcher.app"
installer_exe="$target_dir/Divide and Conquer AGO V3.exe"
default_mod_dir="$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"
extractor_manifest="$repo_root/tools/ago-extractor/Cargo.toml"

if command -v fyne >/dev/null 2>&1; then
  fyne_cmd=(fyne)
else
  fyne_cmd=(go run fyne.io/tools/cmd/fyne@latest)
fi

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  if [[ "$dry_run" -eq 0 ]]; then
    "$@"
  fi
}

try_local_rust_extractor() {
  local installer_dir="$1"
  local destination="$2"
  local cargo_target_dir="${AGO_EXTRACTOR_TARGET_DIR:-${CARGO_TARGET_DIR:-/tmp/ago-extractor-target}}"
  local extractor_bin="$cargo_target_dir/release/ago-extractor"

  if [[ ! -f "$extractor_manifest" ]]; then
    return 1
  fi

  if [[ "$dry_run" -eq 1 ]]; then
    echo "Would build local Rust extractor from: $extractor_manifest"
    echo "Would extract native macOS layout to: $destination"
    return 0
  fi

  if ! command -v cargo >/dev/null 2>&1; then
    echo "Rust cargo is not available; cannot use local ago-extractor." >&2
    return 1
  fi

  run env CARGO_TARGET_DIR="$cargo_target_dir" cargo build --manifest-path "$extractor_manifest" --release
  run "$extractor_bin" \
    --installer-dir "$installer_dir" \
    --output "$destination" \
    --skip-windows-binaries \
    --macos-native-layout \
    --allow-large-buffers \
    --decoder auto
}

try_extract_installer_dir() {
  local installer_dir="$1"
  local destination="$2"
  local setup_exe="$installer_dir/Divide and Conquer AGO V3.exe"
  local tmp_extract

  if [[ ! -f "$setup_exe" ]]; then
    return 1
  fi

  if try_local_rust_extractor "$installer_dir" "$destination"; then
    return 0
  fi

  if ! command -v innex >/dev/null 2>&1 && ! command -v innoextract >/dev/null 2>&1; then
    cat >&2 <<EOF
Detected an AGO installer directory, but no native extractor is available.
Install the mod with Windows/Wine, then rerun this script with the extracted mod folder:
  $0 "$default_mod_dir"
EOF
    return 1
  fi

  tmp_extract="$(mktemp -d)"
  if command -v innex >/dev/null 2>&1; then
    local probe_extract
    probe_extract="$(mktemp -d)"
    if ! run innex "$setup_exe" --extract "$probe_extract" --filter 'AGO\.cfg|TATW\.cfg|uiCfg\.json|gameCfg\.json|battlesCfg\.json'; then
      rm -rf "$probe_extract" "$tmp_extract"
      return 1
    fi
    rm -rf "$probe_extract"

    if ! run innex "$setup_exe" --extract "$tmp_extract"; then
      rm -rf "$tmp_extract"
      return 1
    fi
  else
    if ! run innoextract --output-dir "$tmp_extract" "$setup_exe"; then
      rm -rf "$tmp_extract"
      return 1
    fi
  fi

  local tatw_path
  local mod_root
  tatw_path="$(find "$tmp_extract" -type f -name TATW.cfg -print -quit)"
  if [[ -z "$tatw_path" ]]; then
    echo "Could not find TATW.cfg in extracted installer payload." >&2
    rm -rf "$tmp_extract"
    return 1
  fi
  mod_root="$(dirname "$tatw_path")"

  run mkdir -p "$destination"
  run ditto "$mod_root" "$destination"
  rm -rf "$tmp_extract"
}

if [[ -f "$installer_exe" && ! -f "$target_dir/TATW.cfg" ]]; then
  echo "Detected installer directory: $target_dir"
  echo "Native launcher target: $default_mod_dir"
  if try_extract_installer_dir "$target_dir" "$default_mod_dir"; then
    target_dir="$default_mod_dir"
  else
    cat >&2 <<EOF
Could not extract the downloaded AGO installer with native macOS tools.
The .bin files are installer payload data, not runnable native macOS binaries.

Next workable options:
  1. Install/extract the AGO installer in Windows or Wine/CrossOver.
  2. Copy the resulting mod folder into:
     $default_mod_dir
  3. Rerun:
     $0 "$default_mod_dir"
EOF
    exit 1
  fi
fi

if [[ ! -f "$target_dir/TATW.cfg" ]]; then
  if [[ "$dry_run" -eq 1 ]]; then
    echo "Would require extracted mod config at: $target_dir/TATW.cfg"
  else
    cat >&2 <<EOF
Target does not look like an extracted AGO mod folder:
  $target_dir

Expected to find:
  $target_dir/TATW.cfg

Pass a fully extracted mod folder, or pass /Users/jasonlee/Downloads/AGO_V3_Installer
so the script can attempt extraction first.
EOF
    exit 1
  fi
fi

run mkdir -p "$target_dir"

(
  cd "$src_dir"
  run "${fyne_cmd[@]}" package -release -os darwin -icon icon.png
)

run rm -rf "$target_dir/$app_name"
run ditto "$src_dir/$app_name" "$target_dir/$app_name"

echo "Packaged launcher: $target_dir/$app_name"

if [[ "$open_app" -eq 1 ]]; then
  run open "$target_dir/$app_name"
fi
