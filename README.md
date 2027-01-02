# Wind-Ios

Makes the Windows 11 desktop look and feel like the iOS home screen.

![The same desktop in five looks: default, dark, Liquid Glass and two tinted ones](docs/looks.gif)

## What it does

### iOS folders

Real folders on the desktop with 3×3 mini icons. They open as a glass panel that grows out of the icon. To make one, drop an icon onto another; several selected icons work, too.

![An icon is dropped onto another one and makes a folder, which takes in a third icon and opens](docs/folders.gif)

### Widgets

A folder can stay open on the desktop. With large icons it lines up with their grid. Hold an app over a full widget and it grows by a row; take the app away and it shrinks again. Apps stay where you drop them, the others make room, and icons under the new row move to free cells.

![A widget grows while an app is held over it, takes it in, and is rearranged](docs/widgets.gif)

### Now Playing

A widget with the song from Spotify, a browser or any other player that works with the media keys of Windows. The glass takes on the colors of the cover (you can turn that off), bars dance while music plays, and long titles run. Pause, skip, or drag the line to seek. Drag its right edge, or right-click it, to make it as wide as a folder with three, four or five columns. Turn it on in the settings.

![The Now Playing widget changes songs, pauses, seeks, and is dragged to three widths](docs/player.gif)

### Smooth dragging

An icon lifts, follows the mouse and lands softly in its cell. A live wallpaper keeps moving underneath. A folder with one app left turns into that app, and an empty one disappears. Widgets, and new folders that never held two things, stay.

![Icons are moved, and a folder turns into the last app in it](docs/moving.gif)

### Opening animation

The icon grows into a card that turns into the window of the app.

![An icon grows into the window of its app](docs/opening.gif)

### iOS icons and settings

Rounded tiles without borders and shortcut arrows: default, dark, Liquid Glass or tinted. The glass gently darkens over bright wallpapers, so logos stay readable. The settings app shows every look before you apply it.

<img src="docs/settings.gif" width="420" alt="Looks and colors are tried out in the settings app">

### Large icons without names

The layout is remembered for every screen resolution. It comes back after games that change the resolution, and the former one returns when you turn this off.

<sub>The animations are drawn by the program's own code, on a sample wallpaper and with made-up apps and songs.</sub>

## About

One file of about two megabytes, written in Rust. It needs no .NET or other libraries, and uses no CPU while idle. While music plays, the Now Playing widget is drawn only when you can see it.

> [!NOTE]
> Tested on one Windows 11 26H2 PC with a single monitor at 100 % scaling. Several monitors and higher scaling are hardly tested.

## Install

1. Download [**Wind-Ios-Setup.exe**](https://github.com/killua-krytoi/Wind-Ios/releases/latest/download/Wind-Ios-Setup.exe) from the [latest release](https://github.com/killua-krytoi/Wind-Ios/releases/latest). You need Windows 11 on a 64-bit PC.
2. Run it and confirm. The program goes into your user profile, without administrator rights, and the settings open.

The setup file is not signed, so Windows may show “Windows protected your PC”. Compare its SHA-256 with the one in the release notes, then choose “More info” → “Run anyway”, or build it yourself.

To update, run the setup file of a newer release. Your folders and settings stay.

To open the settings later, use Start → **Wind-Ios**, or right-click the desktop → “Show more options” → “Wind-Ios settings”.

To uninstall, go to Settings → Apps → **Wind-Ios**. Your folders and files stay, and your former icons, arrows and layout come back. The arrows appear the next time Explorer starts.

### Build it yourself

You need a recent [Rust](https://rustup.rs) (tested with 1.101, MSVC toolchain) and the Visual Studio Build Tools with “Desktop development with C++”.

```powershell
git clone https://github.com/killua-krytoi/Wind-Ios.git
cd Wind-Ios
cargo build --release
.\target\release\IosFolders.exe
```

This file is the setup file, too. Build from the project folder: the settings in `.cargo\config.toml` only apply there.

## What it changes in the system

| What | Where | When |
|---|---|---|
| Menu entries, autostart, uninstall entry | `HKCU` | on install |
| The program, its settings, tiles and layouts | `%LOCALAPPDATA%\Programs\IosFolders` | on install and while running |
| The icon inside `.lnk` shortcuts; the former one is kept | desktop | iOS icons |
| `.url` shortcuts are replaced by `.lnk` files with the same link, because Explorer sometimes shows a small framed icon for `.url`. The original is kept and restored | desktop | iOS icons |
| New shortcuts that installers put on the desktop of all users move to your own, if Windows lets you delete them there. Other users of the PC no longer see them | desktop | iOS icons |
| Icons of the recycle bin and of the file types on the desktop | `HKCU` | iOS icons |
| `desktop.ini` in ordinary folders | desktop | iOS icons |
| Pictures of the shortcut arrow and the administrator shield, for all users. The administrator prompt itself stays | `HKLM\…\Explorer\Shell Icons` | iOS icons, with administrator rights |
| Tile pictures of shared shortcuts; you get the right to change only these | `C:\ProgramData\IosFolders` | iOS icons, with administrator rights |
| Icon size, names and grid | desktop | Large icons |

It makes no network connections and collects no data.

## Known limits

- The icon of a file such as `.zip` is set for the whole file type, so it also changes in Explorer windows.
- When you uninstall a program, its shortcut may stay behind: those of Steam games, and those that came from the desktop of all users.
- Dropping any file or plain folder onto another icon makes an iOS folder. To open a file with a program instead, as Windows does, hold Ctrl while you drop it.
- Dragging looks as usual in Windows if large icons are off, if Windows animations are off, or with more than 16 icons at once.
- Windows moves shortcuts of all users into a folder only with administrator rights, and asks for them itself.
- Explorer sometimes gets stuck with small pictures, and all icons look blurry. Settings → “Fix blurry icons” restarts it.
- A live wallpaper stands still under an open folder and under widgets.
- The bars of the Now Playing widget move by themselves, not with the sound.

## How it works

Everything is in `src`. `build.rs` adds the icon and the manifest to the program. [SPEC.md](SPEC.md) describes the behaviour in detail, [DESIGN.md](DESIGN.md) the structure and the decisions.

| File | What it does |
|---|---|
| `main.rs`, `lib.rs`, `commands.rs` | entry point, modules, commands; a second start hands its command to the first |
| `app.rs` | the background process: what it hears from Windows and what follows from that |
| `bulk.rs` | child processes for many icons, and the part with administrator rights |
| `install.rs` | installing and uninstalling, registry |
| `folder.rs` | an iOS folder on disk: its icon, order and settings in `desktop.ini` |
| `panel.rs`, `contents.rs`, `frames.rs`, `menu.rs`, `widget.rs` | open folders and widgets: window, layout, drawing, menu, files |
| `media.rs`, `scene.rs`, `player.rs` | the Now Playing widget: what Windows says is playing, drawing and motion, window |
| `tile.rs`, `sign.rs`, `style.rs`, `ico.rs` | drawing tiles, analysing the source icon, styles, `.ico` files |
| `tiles.rs`, `store.rs` | putting tiles on shortcuts, refreshing and restoring them |
| `backdrop.rs` | how bright the wallpaper is under each icon |
| `better.rs` | finding a large icon in the folder of a Steam or Epic game |
| `desk.rs`, `desktop.rs`, `layout.rs`, `grid.rs` | large icons, their grid and saved layouts |
| `combine.rs`, `flight.rs`, `veil.rs` | dragging: making and dissolving folders, flying icons, hiding the real ones meanwhile |
| `restart.rs`, `bags.rs` | restarting Explorer, and the icon places it finds when it starts |
| `launch.rs`, `card.rs` | the opening animation |
| `settings.rs`, `controls.rs` | the settings app and its controls |
| `ui.rs`, `access.rs` | windows, tasks, timers, frames; screen readers |
| `explorer.rs`, `shell.rs`, `system.rs`, `place.rs` | questions to Explorer with a time limit, Windows calls, folders of the program |
| `gfx.rs`, `glass.rs` | drawing in memory, refraction of the glass |

Run the tests with `cargo test`. They work in temporary folders and change neither your desktop nor your registry. Do not run all ignored tests at once: some of them use the real desktop and recycle bin.

## License

[MIT](LICENSE). Not affiliated with Apple or Microsoft.
