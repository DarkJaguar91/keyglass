# Installing Keyglass

Keyglass for your computer is released as **host** releases, tagged
`host-vX.Y.Z` on the project's
[GitHub Releases](https://github.com/keyglass-dev/keyglass/releases) page.
Each installer contains Keyglass Studio, the background service `keyglassd`,
and the newest stable keyboard software at the time of the release, so a
keyboard can be set up without an internet connection.

`keyglassd` runs in the background for your user from login (with the
AppImage, from when Studio first opens in a session). It keeps the
keyboard's live information (system load, media, weather, the active
application) up to date even while Studio is closed.

After installing, open Keyglass Studio and connect the keyboard. If the
keyboard is not running Keyglass yet, Studio offers to convert it; see
[converting-a-keyboard.md](converting-a-keyboard.md).

## Checking a download

Every release lists the SHA-256 of its files in `SHA256SUMS`. Download it
into the same folder as the installer, then run:

```sh
# macOS
shasum -a 256 --check --ignore-missing SHA256SUMS

# Linux
sha256sum --check --ignore-missing SHA256SUMS
```

Each file you downloaded is listed with `OK`. On Windows, in PowerShell:

```powershell
Get-FileHash .\keyglass-studio_<version>_x64-setup.exe
```

The `Hash` it prints must match the installer's line in `SHA256SUMS`
(letter case doesn't matter).

The installers are also signed with the project's release key; maintainers
check those signatures as described in
[releasing.md](releasing.md#published-files).

## Before uninstalling

A keyboard is returned to its factory software from Keyglass Studio. If you
want that, [reset the keyboard](converting-a-keyboard.md#reset-to-factory-software)
before removing Keyglass.

## macOS

Requires macOS 13 or later, on Apple silicon or Intel.

1. Download `keyglass-studio_<version>_universal.dmg` from the release.
2. Open it and drag **Keyglass Studio** to **Applications**.
3. Open Keyglass Studio. On first launch it registers `keyglassd` to start at
   login. It appears in **System Settings > General > Login Items** under the
   app's name, where you can turn it off.

The app is signed and notarized.

**Updates.** Studio checks for updates and installs them when you choose
to; the background service restarts from the updated app.

**Uninstalling.** Choose **Quit Keyglass Daemon** from the Keyglass icon in
the menu bar, turn off Keyglass Studio in **System Settings > General >
Login Items**, then move Keyglass Studio from Applications to the Trash. Your
settings stay in `~/Library/Application Support/dev.keyglass.studio` and
`~/.local/share/keyglass` until you delete them.

## Windows

Requires 64-bit Windows 10 or later.

1. Download `keyglass-studio_<version>_x64-setup.exe` from the release.
2. Run it. It installs for your user, without administrator rights, into
   `%LOCALAPPDATA%\Keyglass Studio`, and starts `keyglassd` at sign-in.

**Updates.** Studio checks for updates and installs them with the setup
program when you choose to.

**Uninstalling.** Open **Settings > Apps**, select Keyglass Studio and
choose Uninstall. Selecting **Delete the application data** removes Studio's
own settings in `%APPDATA%\dev.keyglass.studio`. The daemon's data in
`%LOCALAPPDATA%\keyglass` is kept until you delete it.

Installers and the uninstaller wait while Keyglass is working on the
keyboard (for example installing a keyboard update) and continue once it
has finished.

## Linux

Packages are published for x86_64 and aarch64 (`amd64` and `arm64` in `.deb`
file names). They run on distributions with the C library of Ubuntu 22.04 or
newer. Use the `.deb` on Debian, Ubuntu and their derivatives, and the
AppImage on other distributions.

If `zenity` is installed, the daemon shows an icon while it runs; without
it, the daemon runs the same, with no icon.

### Debian, Ubuntu and derivatives (`.deb`)

```sh
sudo apt install ./keyglass-studio_<version>_<arch>.deb
```

The package installs:

- udev rules (`/usr/lib/udev/rules.d/70-keyglass.rules`) that let the
  logged-in user use the keyboard and its boot loader without root;
- a systemd user service, `keyglassd.service`, enabled for every user.

The service is enabled system-wide, so `systemctl --user disable` doesn't
stop it from starting. To stop it and keep it from starting for your user:

```sh
systemctl --user mask --now keyglassd.service
```

`systemctl --user unmask keyglassd.service` undoes this; the service then
starts again at your next login.

**Updates.** Studio tells you when a release is available and links to
its package; install it the same way.

**Uninstalling.** `sudo apt remove keyglass-studio`. Your data in
`~/.local/share/keyglass` is kept.

### AppImage

1. Download `keyglass-studio_<version>_<arch>.AppImage` and make it
   executable:

   ```sh
   chmod +x keyglass-studio_*.AppImage
   ```

2. Once per computer, install the udev rules the AppImage carries. They let
   you use the keyboard without root:

   ```sh
   ./keyglass-studio_*.AppImage --appimage-extract usr/share/keyglass/70-keyglass.rules
   sudo cp squashfs-root/usr/share/keyglass/70-keyglass.rules /etc/udev/rules.d/
   sudo udevadm control --reload-rules && sudo udevadm trigger
   rm -rf squashfs-root
   ```

   If the keyboard was already plugged in and Studio can't reach it,
   unplug it and plug it in again.

3. Run it:

   ```sh
   ./keyglass-studio_*.AppImage
   ```

The AppImage installs nothing else on the system. Studio starts `keyglassd`
from the AppImage whenever it opens, and the daemon then runs until your
session ends; it does not start at login by itself.

**Updates.** Studio replaces the AppImage in place when you choose to
update.

**Uninstalling.** Delete the AppImage, and
`/etc/udev/rules.d/70-keyglass.rules` if you installed it. Your data in
`~/.local/share/keyglass` is kept.

### NixOS and Nix

The repository is a Nix flake, built from source for x86_64 and aarch64
Linux. On NixOS, add it to your system flake and enable the module:

```nix
{
  inputs.keyglass.url = "github:keyglass-dev/keyglass";

  outputs = { nixpkgs, keyglass, ... }: {
    nixosConfigurations.<host> = nixpkgs.lib.nixosSystem {
      modules = [
        keyglass.nixosModules.default
        { programs.keyglass.enable = true; }
      ];
    };
  };
}
```

The module installs the same things as the `.deb`: Keyglass Studio,
`keyglassd` and `fluxctl`, the udev rules, and the `keyglassd.service` user
service, started at login for every user. Set
`programs.keyglass.service.enable = false` to leave the service out; Studio
then starts the daemon when it opens.

To try Studio without installing it (the keyboard needs the udev rules, as
in step 2 of the AppImage section, from `result/lib/udev/rules.d/`):

```sh
nix run github:keyglass-dev/keyglass
```

To follow a release rather than `main`, pin the input to its tag, for
example `github:keyglass-dev/keyglass/v2.0.6`. Releases made before the
flake was added have no Nix files.

The Nix package does not include the keyboard software for offline
conversion; the daemon downloads it when you convert a keyboard.

**Updates.** Update the flake input (`nix flake update keyglass`) and
rebuild. Studio announces new releases but does not install them.

**Uninstalling.** Remove the module (or the package) and rebuild. Your data
in `~/.local/share/keyglass` is kept.

## Updates and versions

Studio's **Updates** page (in the sidebar, with a count when something is
out of date) shows the installed and newest version of Keyglass on this
computer, of the keyboard's software and of every installed module, with a
button to update each. Studio checks when it opens and every few hours, and
tells you once about each new version. **Device & About** shows the installed
versions too. Every release is a normal release: there is no beta channel to
choose. See [compatibility.md](compatibility.md#releases).

## Using one keyboard with several computers

Your setup (modules, their settings, profiles, shortcuts and media) is synced
to the keyboard, so it keeps working when you move it to another computer.
When the keyboard holds a setup another computer synced that this one
hasn't copied, Studio says so as soon as the keyboard connects: choose **Copy
setup from keyboard** to use it here, **Keep this computer's setup** to have
the next **Sync to Keyboard** replace it, or **Not now**. `fluxctl keyboard
origin`, `fluxctl keyboard adopt` and `fluxctl keyboard keep-local` do the
same from the command line.

## Building from source

See [CONTRIBUTING.md](../CONTRIBUTING.md). Builds made on your own machine
are unsigned and update only by rebuilding.
