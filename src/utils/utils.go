package utils

import (
	"errors"
	"log"
	"math/rand"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"

	"fyne.io/fyne/v2"
)

var (
	LoggerVar *log.Logger
)

func init() {
	setupLogger()
}

func Logger() *log.Logger {
	return LoggerVar
}

func setupLogger() {
	exePath, err := os.Executable()
	var logFilePtr *os.File
	if err == nil {
		logFilePath := filepath.Join(RuntimeDirFromExecutablePath(exePath), "AGO_Launcher.log")
		logFilePtr, err = os.OpenFile(logFilePath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0666)
	}
	if err != nil {
		log.Printf("Failed to open log file: %v\n", err)
		LoggerVar = log.New(os.Stdout, "", log.Ldate|log.Ltime|log.Lshortfile)
	} else {
		LoggerVar = log.New(logFilePtr, "", log.Ldate|log.Ltime|log.Lshortfile)
	}
	if exePath != "" {
		dir := RuntimeDirFromExecutablePath(exePath)
		Logger().Println("[Utils] Running from directory:", dir)
	}
}

func RandomElement[T any](slice []T) (T, error) {
	var zero T
	if len(slice) == 0 {
		return zero, errors.New("no elements available")
	}
	return slice[rand.Intn(len(slice))], nil
}

// Run executable relative to the location of the running executable
func RunExecutable(exeName string) {
	var app = fyne.CurrentApp()
	Logger().Println("=== Running Local Executable ===")

	exeDir, err := RuntimeDir()
	if err != nil {
		Logger().Printf("Error getting runtime path: %v\n", err)
		return
	}

	targetExePath := filepath.Clean(filepath.Join(exeDir, exeName))

	Logger().Printf("[Utils] Attempting to run: %s\n", targetExePath)
	Logger().Printf("[Utils] Executable directory: %s\n", exeDir)
	Logger().Printf("[Utils] Target executable name: %s\n", exeName)

	if runtime.GOOS == "darwin" && strings.EqualFold(exeName, m2tweopExecutable) {
		cmd, nativeErr := nativeMedieval2Command(exeDir, exeName)
		if nativeErr == nil {
			startExecutableCommand(app, cmd)
			return
		}
		Logger().Printf("[Utils] Native macOS fallback unavailable: %v\n", nativeErr)
	}

	// Check if file exists
	if _, err := os.Stat(targetExePath); os.IsNotExist(err) {
		Logger().Printf("[Utils] Executable not found: %s\n", targetExePath)
		return
	}

	cmd, err := executableCommand(exeDir, exeName, targetExePath)
	if err != nil {
		Logger().Println("Error preparing executable command:", err)
		if app != nil {
			app.SendNotification(&fyne.Notification{
				Title:   "Launch Error",
				Content: err.Error(),
			})
		}
		return
	}

	startExecutableCommand(app, cmd)
}

func startExecutableCommand(app fyne.App, cmd *exec.Cmd) {
	err := cmd.Start()
	if err != nil {
		msg := "Error running executable: " + err.Error()
		Logger().Println(msg)
		if app != nil {
			app.SendNotification(&fyne.Notification{
				Title:   "Permission Error",
				Content: "Try running launcher as Administrator, install Wine/CrossOver on macOS, or check antivirus settings",
			})
		}
		Logger().Println("[Utils] *** PERMISSION ERROR - Try running as Administrator, install Wine/CrossOver on macOS, or check antivirus settings ***")
	} else {
		Logger().Println("[Utils] Executable started successfully")
		if app != nil {
			app.Quit()
		}
	}
}

func executableCommand(exeDir, exeName, targetExePath string) (*exec.Cmd, error) {
	switch runtime.GOOS {
	case "windows":
		return exec.Command("cmd", "/c", "start", "/D", exeDir, "", exeName), nil
	case "darwin":
		if strings.EqualFold(filepath.Ext(exeName), ".exe") {
			wine, err := findWine()
			if err != nil {
				return nil, err
			}
			cmd := exec.Command(wine, targetExePath)
			cmd.Dir = exeDir
			return cmd, nil
		}
		return exec.Command("open", targetExePath), nil
	default:
		if strings.EqualFold(filepath.Ext(exeName), ".exe") {
			wine, err := findWine()
			if err != nil {
				return nil, err
			}
			cmd := exec.Command(wine, targetExePath)
			cmd.Dir = exeDir
			return cmd, nil
		}
		cmd := exec.Command(targetExePath)
		cmd.Dir = exeDir
		return cmd, nil
	}
}

func findWine() (string, error) {
	if wine, err := exec.LookPath("wine"); err == nil {
		return wine, nil
	}
	if wine64, err := exec.LookPath("wine64"); err == nil {
		return wine64, nil
	}
	return "", errors.New("running Windows .exe files on macOS/Linux requires Wine or CrossOver")
}
