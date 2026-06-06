package utils

import (
	"bufio"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

const m2tweopExecutable = "M2TWEOP_GUI.exe"

func nativeMedieval2Command(exeDir, exeName string) (*exec.Cmd, error) {
	if !strings.EqualFold(exeName, m2tweopExecutable) {
		return nil, fmt.Errorf("no native fallback for %s", exeName)
	}

	modPath, err := modPathFromTATW(filepath.Join(exeDir, "TATW.cfg"))
	if err != nil {
		return nil, err
	}

	gameApp, err := medieval2AppPath()
	if err != nil {
		return nil, err
	}

	return exec.Command("open", "-n", gameApp, "--args", "--features.mod="+modPath), nil
}

func modPathFromTATW(path string) (string, error) {
	file, err := os.Open(path)
	if err != nil {
		return "", fmt.Errorf("could not open TATW.cfg for native macOS launch: %w", err)
	}
	defer file.Close()

	modPath, err := modPathFromConfigScanner(bufio.NewScanner(file))
	if err != nil {
		return "", fmt.Errorf("could not read native macOS mod path from %s: %w", path, err)
	}
	return modPath, nil
}

func modPathFromConfigScanner(scanner *bufio.Scanner) (string, error) {
	inFeatures := false

	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" || strings.HasPrefix(line, ";") || strings.HasPrefix(line, "#") {
			continue
		}

		if strings.HasPrefix(line, "[") && strings.HasSuffix(line, "]") {
			inFeatures = strings.EqualFold(strings.Trim(line, "[]"), "features")
			continue
		}

		if !inFeatures {
			continue
		}

		key, value, ok := strings.Cut(line, "=")
		if !ok || !strings.EqualFold(strings.TrimSpace(key), "mod") {
			continue
		}

		value = strings.Trim(strings.TrimSpace(value), `"'`)
		if value == "" {
			return "", errors.New("[features] mod is empty")
		}
		return value, nil
	}

	if err := scanner.Err(); err != nil {
		return "", err
	}
	return "", errors.New("[features] mod entry not found")
}

func medieval2AppPath() (string, error) {
	if configured := os.Getenv("MEDIEVAL2_APP"); configured != "" {
		if _, err := os.Stat(configured); err != nil {
			return "", fmt.Errorf("MEDIEVAL2_APP does not exist: %w", err)
		}
		return configured, nil
	}

	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}

	candidates := []string{
		filepath.Join(home, "Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval II Total War.app"),
	}

	for _, candidate := range candidates {
		if _, err := os.Stat(candidate); err == nil {
			return candidate, nil
		}
	}

	return "", fmt.Errorf("Medieval II Total War.app not found; set MEDIEVAL2_APP to the app bundle path")
}
