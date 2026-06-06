# Spec: macOS package/copy/run workflow

## Objective
Provide a macOS equivalent for the Windows development command that packages the AGO launcher, copies it to a target folder, and opens it.

## Commands
- macOS package/copy/open from an extracted mod folder: `./scripts/package-run-macos.sh "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"`
- macOS package/copy only: `./scripts/package-run-macos.sh --no-open "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"`
- Attempt to use the downloaded installer payload: `./scripts/package-run-macos.sh /Users/jasonlee/Downloads/AGO_V3_Installer`
- Verify code: `cd src && go test ./...`
- Verify extractor: `CARGO_TARGET_DIR=/tmp/ago-extractor-target cargo test --manifest-path tools/ago-extractor/Cargo.toml`

## Project Structure
- `src/` contains the Go/Fyne application.
- `src/resources/mods/ago_beta/` contains a minimal local mod fixture used for development.
- `scripts/package-run-macos.sh` is the macOS replacement for the Windows `fyne package && xcopy && exe` command.
- `tools/ago-extractor/` is a Rust extractor for AGO's multi-part Inno installer payload. It reads the external `Divide and Conquer AGO V3-*.bin` slices directly because generic Inno extractors do not handle this installer layout reliably.

## Code Style
Keep platform handling explicit and small:

```go
runtimeDir, err := utils.RuntimeDir()
if err != nil {
    utils.Logger().Fatalf("could not resolve runtime directory: %v", err)
}
```

## Testing Strategy
- Unit-test runtime path normalization so `.app/Contents/MacOS` resolves to the folder containing the app bundle.
- Run `go test ./...` after code changes.
- Run `cargo test --manifest-path tools/ago-extractor/Cargo.toml` after extractor changes.
- Run the macOS script with `--no-open` to prove packaging and copy work without launching the GUI.

## Boundaries
- Always: preserve the existing Windows command behavior.
- Always: require a real extracted mod folder before packaging the native launcher into it.
- Always: for the downloaded installer directory, prefer the local Rust extractor over Windows/Wine execution.
- Never: install Homebrew packages without user approval.
- Never: assume a Windows `.exe` can run natively on macOS.

## Success Criteria
- macOS users can run one shell command with a normal Unix path instead of `xcopy` and `E:\...`.
- `AGO_Launcher.app` can read mod config files from the target folder that contains the app bundle.
- The script works even when the `fyne` binary is not preinstalled, by falling back to `go run fyne.io/tools/cmd/fyne@latest`.
- The launcher falls back to the native macOS Medieval II app with `--features.mod=<mod>` when `M2TWEOP_GUI.exe` is not present.
- Passing `/Users/jasonlee/Downloads/AGO_V3_Installer` extracts AGO data into the macOS Steam `Medieval2Data/mods/AGO_V3` folder and routes installer entries under `Medieval II Total War/` to the macOS `Medieval2Data` root.

## Known Limits
- The installer is one solid LZMA stream, so extraction is intentionally one sequential pass; file-level parallel extraction would duplicate decompression work.
- The native path skips Windows-only binaries (`.exe`, `.dll`, `.bat`, `.cmd`, `.pdb`). EOP/M2TWEOP-specific Windows behavior is not made native by this workflow.
