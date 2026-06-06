package gui

import (
	"ago-launcher/config"
	"ago-launcher/news"
	"ago-launcher/quotes"
	"ago-launcher/updater"
	"ago-launcher/utils"
	"runtime"

	"fyne.io/fyne/v2"
	"fyne.io/fyne/v2/canvas"
	"fyne.io/fyne/v2/container"
	"fyne.io/fyne/v2/theme"
	fynetooltip "github.com/dweymouth/fyne-tooltip"
)

func InitGUI(app fyne.App, splashWindow fyne.Window, updater *updater.Updater, configurator *config.Configurator, quoter *quotes.Qouter, newsReader *news.NewsReader) {
	app.SetIcon(ResourceFaviconIco)

	// Set the theme
	app.Settings().SetTheme(&AgoTheme{})

	// Create the default window
	myWindow := app.NewWindow("AGO Launcher")

	// Set the size and focus
	myWindow.SetMaster()
	myWindow.SetFixedSize(true)
	myWindow.Resize(fyne.NewSize(1155, 500))
	myWindow.CenterOnScreen()

	// Render the main toolbar
	RenderToolbar(myWindow, splashWindow, updater, configurator, quoter, newsReader)
}

func RenderToolbar(mainWindow fyne.Window, splashWindow fyne.Window, updater *updater.Updater, configurator *config.Configurator, quoter *quotes.Qouter, newsReader *news.NewsReader) {
	tabs := container.NewAppTabs(
		container.NewTabItemWithIcon("Home", theme.HomeIcon(), getHomeContent(updater, quoter)),
		container.NewTabItemWithIcon("Settings", theme.SettingsIcon(), getSettingsContent(configurator)),
		container.NewTabItemWithIcon("Updates", theme.DownloadIcon(), getUpdateContent(mainWindow, updater)),
		container.NewTabItemWithIcon("News", theme.DocumentIcon(), getNewsContent(newsReader)),
		container.NewTabItemWithIcon("About", theme.ComputerIcon(), getAboutContent()),
	)

	bg := canvas.NewImageFromResource(resourceBackgroundPng)
	bg.FillMode = canvas.ImageFillStretch // or ImageFillContain

	content := container.NewStack(
		bg,
		tabs,
	)

	tabs.SetTabLocation(container.TabLocationTop)
	mainWindow.SetContent(fynetooltip.AddWindowToolTipLayer(content, mainWindow.Canvas()))
	mainWindow.RequestFocus()

	if runtime.GOOS == "windows" {
		// LAA Check
		laaApplied, err := utils.IsLargeAddressAware("../../medieval2.exe")
		if err != nil {
			utils.Logger().Println("[Utils] Error checking for LAA:", err)
		} else {
			utils.Logger().Println("[Utils] LAA applied:", laaApplied)
			if !laaApplied {
				utils.SetLargeAddressAware("../../medieval2.exe")
			}
		}
	} else {
		utils.Logger().Println("[Utils] Skipping Windows Large Address Aware check on", runtime.GOOS)
	}

	// if splashWindow != nil {
	// 	splashWindow.Close()
	// }

	mainWindow.ShowAndRun()
}
