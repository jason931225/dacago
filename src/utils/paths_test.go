package utils

import (
	"path/filepath"
	"testing"
)

func TestRuntimeDirFromExecutablePathUsesExecutableDirectory(t *testing.T) {
	exePath := filepath.Join("tmp", "ago_beta", "AGO_Launcher.exe")

	got := RuntimeDirFromExecutablePath(exePath)
	want := filepath.Join("tmp", "ago_beta")

	if got != want {
		t.Fatalf("RuntimeDirFromExecutablePath(%q) = %q, want %q", exePath, got, want)
	}
}

func TestRuntimeDirFromExecutablePathUsesAppBundleParent(t *testing.T) {
	exePath := filepath.Join(
		"tmp",
		"ago_beta",
		"AGO_Launcher.app",
		"Contents",
		"MacOS",
		"AGO_Launcher",
	)

	got := RuntimeDirFromExecutablePath(exePath)
	want := filepath.Join("tmp", "ago_beta")

	if got != want {
		t.Fatalf("RuntimeDirFromExecutablePath(%q) = %q, want %q", exePath, got, want)
	}
}
