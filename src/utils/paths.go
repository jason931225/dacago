package utils

import (
	"os"
	"path/filepath"
	"strings"
)

// RuntimeDir returns the directory that launcher data files should be loaded
// from. For normal binaries this is the executable directory. For macOS app
// bundles it is the directory containing AGO_Launcher.app, so the same
// side-by-side mod files work for both Windows .exe and macOS .app packaging.
func RuntimeDir() (string, error) {
	exePath, err := os.Executable()
	if err != nil {
		return "", err
	}
	return RuntimeDirFromExecutablePath(exePath), nil
}

func RuntimeDirFromExecutablePath(exePath string) string {
	exePath = filepath.Clean(exePath)
	exeDir := filepath.Dir(exePath)

	parts := strings.Split(filepath.ToSlash(exeDir), "/")
	if len(parts) >= 3 &&
		parts[len(parts)-2] == "Contents" &&
		parts[len(parts)-1] == "MacOS" &&
		strings.HasSuffix(parts[len(parts)-3], ".app") {
		return filepath.Dir(filepath.Dir(filepath.Dir(exeDir)))
	}

	return exeDir
}

func RuntimePath(path string) (string, error) {
	if filepath.IsAbs(path) {
		return filepath.Clean(path), nil
	}

	runtimeDir, err := RuntimeDir()
	if err != nil {
		return "", err
	}

	return filepath.Join(runtimeDir, path), nil
}
