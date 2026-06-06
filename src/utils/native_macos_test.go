package utils

import (
	"bufio"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestModPathFromConfigScannerReadsFeaturesMod(t *testing.T) {
	cfg := `
[features]
editor = true
; The name of the mod we want to launch.
mod    = mods/AGO_V3

[video]
windowed = true
`

	got, err := modPathFromConfigScanner(bufio.NewScanner(strings.NewReader(cfg)))
	if err != nil {
		t.Fatalf("modPathFromConfigScanner returned error: %v", err)
	}

	if got != "mods/AGO_V3" {
		t.Fatalf("modPathFromConfigScanner() = %q, want %q", got, "mods/AGO_V3")
	}
}

func TestModPathFromConfigScannerRequiresFeaturesMod(t *testing.T) {
	cfg := `
[video]
mod = mods/not_a_feature_mod
`

	_, err := modPathFromConfigScanner(bufio.NewScanner(strings.NewReader(cfg)))
	if err == nil {
		t.Fatal("modPathFromConfigScanner returned nil error without [features] mod")
	}
}

func TestNativeMedieval2CommandForcesNewLaunchWithModArgument(t *testing.T) {
	exeDir := t.TempDir()
	gameApp := filepath.Join(t.TempDir(), "Medieval II Total War.app")
	if err := os.MkdirAll(gameApp, 0o755); err != nil {
		t.Fatalf("MkdirAll game app: %v", err)
	}

	t.Setenv("MEDIEVAL2_APP", gameApp)

	cfg := `
[features]
mod = mods/AGO_V3
`
	if err := os.WriteFile(filepath.Join(exeDir, "TATW.cfg"), []byte(cfg), 0o644); err != nil {
		t.Fatalf("WriteFile TATW.cfg: %v", err)
	}

	cmd, err := nativeMedieval2Command(exeDir, "M2TWEOP_GUI.exe")
	if err != nil {
		t.Fatalf("nativeMedieval2Command returned error: %v", err)
	}

	want := []string{"open", "-n", gameApp, "--args", "--features.mod=mods/AGO_V3"}
	if strings.Join(cmd.Args, "\x00") != strings.Join(want, "\x00") {
		t.Fatalf("cmd.Args = %#v, want %#v", cmd.Args, want)
	}
}
