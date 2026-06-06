<h1 align="center" style="color:#bf6f00;">
  <a href="https://www.divide-and-conquer-ago.com">Divide and Conquer: AGO Launcher</a>
</h1>

<div align="center">
  <a href="https://discord.gg/yVHm7kBTAY">
    <img src="https://img.shields.io/discord/759414542240972840?style=for-the-badge&label=Discord&color=bf6f00" >
  </a>
  <div>
    <img src="docs/img/image-5.png" >
    <img src="docs/img/image-4.png" >
    <img src="docs/img/image-6.png" >
    <img src="docs/img/image-3.png" >
  </div>
</div>

-----------------
## Development
0. Install [Go](https://go.dev/doc/install) and [Fyne](https://docs.fyne.io/started/)
1. Install `air` for hot reload support

```shell
go install github.com/air-verse/air@latest
```

2. Start the project

```shell
cd src 
air
```

This will build the binary (AGO_Launcher.exe) and run it from `resources/mods/ago_beta` where there are various config files and example folders to use

If you want to test it on an actual mod folder in it's packaged state, you can run

```shell
cd src
fyne package -release -os windows && xcopy /Y "AGO_Launcher.exe" "E:\Steam\steamapps\common\Medieval II Total War\mods\ago_beta\AGO_Launcher.exe" &&"E:\Steam\steamapps\common\Medieval II Total War\mods\ago_beta\AGO_Launcher.exe"
```

On macOS, use the helper script instead of `xcopy` and Windows paths:

```shell
./scripts/package-run-macos.sh /Users/jasonlee/Downloads/AGO_V3_Installer
```

When passed `/Users/jasonlee/Downloads/AGO_V3_Installer`, the script builds the
local Rust extractor in `tools/ago-extractor`, extracts the multi-part installer
payload into the macOS Steam `Medieval2Data/mods/AGO_V3` folder, packages
`AGO_Launcher.app`, copies it into the mod folder, and opens it.

If you already have an extracted mod folder, pass that folder directly:

```shell
./scripts/package-run-macos.sh "$HOME/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3"
```

Use `--no-open` to package and copy without launching:

```shell
./scripts/package-run-macos.sh --no-open /Users/jasonlee/Downloads/AGO_V3_Installer
```
