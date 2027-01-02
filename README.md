# Enoia EQ

A system-wide equalizer for macOS 14.2 or later, written in Rust. It has three modes (Basic, Advanced and Expert), presets, Spatial Audio for headphones, a peak limiter, a spectrum display and a balance control.

![Enoia EQ in Expert mode](docs/screenshots/expert-light.png)

## Install
Open Terminal, paste this line and press Return. It needs a Mac with Apple silicon.

```bash
curl -fsSL https://raw.githubusercontent.com/kydanhtran/Enoia-EQ/main/scripts/install.sh | bash
```

[The script](scripts/install.sh) downloads the latest release, checks that it is undamaged, puts it in Applications and opens it. Run the same line to update; presets and settings are kept. macOS shows no warning this way, because only files from a browser are marked as downloaded from the internet.

Or by hand:
1. Download `Enoia-EQ-<version>.dmg` from [Releases](https://github.com/kydanhtran/Enoia-EQ/releases). It needs a Mac with Apple silicon.
2. Open it and drag Enoia EQ into Applications.
3. The app is not notarized by Apple, so macOS may block it the first time. If you trust this source, open System Settings > Privacy & Security, scroll down to Security and click "Open Anyway".

## Spatial Audio
Places a stereo recording in a room: a light headphone crossfeed, early reflections and a room tail, with four spaces and one Amount slider. A fifth space, Surround, also plays the sides of the mix from six virtual loudspeakers beside, behind and above you, using a model of the head; the centred voice stays where it is. On speakers Spatial Audio only adds the room. It does not do head tracking or Dolby Atmos, because the app receives the finished stereo mix.

## Clear voice
Under Settings > Effects, for films and podcasts: raises the centre of the mix between about 0.8 and 4 kHz, where speech is, and lowers the sides there (Low or High). It works on speakers and headphones and does not need Spatial Audio. A recording in mono only gets the lift in that band, because nothing separates the voice from the rest.

## Night mode
Also under Effects: raises quiet passages and lowers loud ones (Low or High), so a film can be followed at a low volume. Pauses and hiss are not raised.

Spatial Audio, Clear voice and Night mode are remembered for each output device, so headphones can use Surround while the speakers stay plain. They are also in the menu of the menu bar icon.

## Presets: import and export
The "…" menu next to the preset exports one preset or all of yours as text, and imports that text again. It also accepts a parametric EQ in the Equalizer APO format, which is what [AutoEq](https://github.com/jaakkopasanen/AutoEq) offers for many headphones: paste the contents of its `ParametricEQ.txt`, or drop the file on the window. The same menu has Undo and Redo (⌘Z and ⇧⌘Z).

## How it works
Enoia EQ uses the CoreAudio Process Tap API (`CATapDescription`) with a private aggregate device. It does not install a virtual audio driver. It follows the macOS default output, so the hardware volume keys, Control Center and Bluetooth devices keep working as usual. It changes that default only when you choose another device in the app, or when the current one is a virtual device or has auto-select turned off.

- The tap mutes the original sound only while the app is processing it. If the app is turned off, switches devices or quits, macOS plays the original sound again.
- A connection supervisor groups device and sample rate changes (for example when Bluetooth connects), watches for a stalled audio stream and reconnects with increasing delays.
- Virtual output devices (other equalisers' drivers, for example) are not listed and are never chosen as the output.

## Closing the app
Closing the window, or choosing Quit in the Dock, leaves the equalizer running with its icon in the menu bar. To end it, choose Quit Enoia EQ in the menu of that icon (right-click it) or press ⌘Q.

## Permission
Enoia EQ needs the System Audio Recording permission. macOS asks the first time you open the app. You can change it later in System Settings > Privacy & Security > System Audio Recording. Without it there is no sound to process, and the app shows a banner with a button to open Settings.

## Build
```bash
./build_app.sh            # writes target/bundle.noindex/Enoia EQ.app (or give another folder: ./build_app.sh /path/to/folder)
cargo test
"./target/bundle.noindex/Enoia EQ.app/Contents/MacOS/enoia-eq" --self-test
```
`scripts/make_dmg.sh` builds the app, verifies it and writes `dist/Enoia-EQ-<version>.dmg` without opening any window.

Icon: `assets/icon/AppIcon.iconset` holds the ten PNG files, and `build_app.sh` turns them into `AppIcon.icns` with `iconutil`. After a change to the icon, run `python3 scripts/generate_icon.py` by hand (needs Pillow).

## Licence
Enoia EQ is free software under the GNU General Public License, version 3 (file `LICENSE`). Third-party code, fonts and icons, with their licences and the changes made, are listed in `THIRD-PARTY.txt`; the texts of the LGPL-2.1 and Apache-2.0 licences are in `LICENSES/`.
The Enoia name and logo (including the app icon) are not covered by the GPL. The GPL gives no right to use them for a modified version or another product.
The app bundle, and so the disk image, carries `LICENSE`, `THIRD-PARTY.txt`, the LGPL-2.1 and Apache-2.0 texts and the font licence in `Contents/Resources/Licenses`. Unmodified copies of the official release may be shared with the Enoia name and logo in place.
