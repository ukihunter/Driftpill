# Dynamic Island for Windows

A small iPhone-style "Dynamic Island" that sits at the top center of your screen. It shows the date and time, expands into a control panel, and pops down notification banners. It is written in Rust with egui and runs from the system tray.

## Features

- **Clock island**: a compact pill with the date, time and a pulsing status dot.
- **Control panel**: click the island to expand it.
  - Media controls for Spotify, YouTube in the browser, VLC and any player that appears in the Windows volume flyout: cover art, title, artist, previous, play/pause, next.
  - Volume slider (Windows master volume).
  - Brightness slider for laptop screens and desktop monitors.
  - Wi-Fi on/off toggle.
  - Night light and Focus buttons (they open the matching Windows settings page).
- **Notification banners**: new Windows notifications drop down from the top center and disappear after about 4.5 seconds.
- **Per-app filter**: choose which apps are allowed to show banners. Your choices are saved.
- **Tray icon**: right-click for Show / Hide and Quit.
- **Low memory use**: only two small system fonts are loaded, the app redraws slowly when idle, and unused memory is returned to Windows every 10 seconds.

## How to use it

| Action                              | How                                                               |
| ----------------------------------- | ----------------------------------------------------------------- |
| Open or close the control panel     | Hold**Ctrl** and click the island                                 |
| Close the panel                     | Click the island again, or move the mouse away for about a second |
| Dismiss a notification banner early | Ctrl-click it                                                     |
| Hide or quit                        | Right-click the tray icon                                         |

The island is click-through by default, so it never blocks things underneath it, such as the close button on browser tabs. Holding Ctrl makes it clickable while the cursor is over it.

## Build

You need Windows 10 or 11 and the Rust toolchain for MSVC (https://rustup.rs). SQLite is compiled from source, so the Visual Studio C++ build tools must be installed too.

```powershell
cargo build --release
```

The exe is at `target\release\dynamic_island.exe`. It is a single file with no console window. To start it with Windows, press `Win + R`, type `shell:startup`, and put a shortcut to the exe in that folder.

## How it works

| Part                    | Technology                                                                        |
| ----------------------- | --------------------------------------------------------------------------------- |
| Window and drawing      | `eframe` / `egui` (transparent, borderless, always on top)                        |
| Tray icon               | `tray-icon`                                                                       |
| Media info and controls | Windows media session API (`GlobalSystemMediaTransportControls`)                  |
| Cover art               | Decoded with the`image` crate and shown as a texture                              |
| Volume                  | Windows Core Audio (`IAudioEndpointVolume`)                                       |
| Brightness              | DDC/CI for desktop monitors; WMI through a hidden PowerShell for laptop panels    |
| Wi-Fi                   | Windows Radio API                                                                 |
| Notifications           | Reads a copy of Windows' notification database (`wpndatabase.db`) with `rusqlite` |

## Known limitations

- **Notifications read an undocumented database.** The file belongs to Windows, and a Windows update could change its layout and break banners. The app only reads a temporary copy, never the original.
- **Windows still shows its own banner.** If you see duplicates, turn off banners for that app in Settings > System > Notifications.
- **An app appears in the filter list only after it has sent a notification.**
- **Night light and Focus are buttons, not toggles.** Windows has no public API for them, so they open the settings page.
- **Brightness depends on hardware.** Some monitors have DDC/CI turned off; enable it in the monitor's own menu. If neither method works, the slider shows "n/a".
- **Laptop brightness is slow** because it goes through PowerShell.
- **The volume slider changes the Windows master volume**, not an individual app's volume.
- **Fonts:** only Segoe UI and Consolas are loaded, so Sinhala, Tamil, CJK and emoji text shows as boxes.
- **The island is positioned for the primary monitor.**
- Windows only.

## Customizing

All sizes and colors are in `main.rs`:

- `W0`, `H0`: compact island size.
- `PW`, `PH`: control panel size.
- `NW`, `NH`: notification banner size.
- `FLARE`: the concave top-corner curve.
- `top_c` and `bot_c` inside the body drawing code: glass gradient colors and transparency.
- To use Alt instead of Ctrl to make the island clickable, change `VK_CONTROL` to `VK_MENU`.

## Files

- `main.rs`: the whole application.
- `Cargo.toml`: dependencies and release build settings.
- `%APPDATA%\dynamic_island_blocked.txt`: created at runtime; lists the apps you turned off.
