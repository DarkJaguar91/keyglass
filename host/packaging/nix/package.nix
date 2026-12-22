# Keyglass Studio, keyglassd and fluxctl for Nix, laid out like the .deb:
#
#   bin/                         keyglass-studio, keyglassd, fluxctl, and the
#                                keyglass-ffmpeg and keyglass-ffprobe media
#                                tools, side by side as the daemon and Studio
#                                expect them
#   lib/keyglass-studio/         the bundled assets and core modules
#                                ($RESOURCE in host/packaging/README.md)
#   lib/udev/rules.d/            70-keyglass.rules
#   lib/systemd/user/            keyglassd.service
#
# Studio and the daemon find each other and these files relative to their own
# executables, so the package needs no patches. The keyboard bundle for
# offline conversion is not included; the daemon downloads keyboard software
# when it needs it.
#
# Cargo and npm dependencies are read from Cargo.lock and
# host/studio/package-lock.json, so dependency updates need no hash changes
# here.
{
  lib,
  rustPlatform,
  importNpmLock,
  nodejs,
  pkg-config,
  wrapGAppsHook3,
  copyDesktopItems,
  makeDesktopItem,
  imagemagick,
  glib-networking,
  gst_all_1,
  libayatana-appindicator,
  openssl,
  systemdLibs,
  webkitgtk_4_1,
  ffmpeg-headless,
  makeWrapper,
  xdotool,
  xkb-switch,
  zenity,
  curl,
  git,
  gnutar,
  unzip,
}:

let
  root = ../../..;
  workspace = (lib.importTOML (root + "/Cargo.toml")).workspace.package;
in
rustPlatform.buildRustPackage {
  pname = "keyglass-studio";
  inherit (workspace) version;

  # Only what the build reads, so edits to docs, CI or these Nix files don't
  # rebuild the package.
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/compat.toml")
      (root + "/factory-reference.toml")
      (root + "/assets")
      (root + "/crates")
      (root + "/keyboard")
      (root + "/modules")
      (root + "/host/daemon")
      (root + "/host/studio")
      (root + "/host/packaging/linux")
    ];
  };

  cargoLock.lockFile = root + "/Cargo.lock";

  npmRoot = "host/studio";
  npmDeps = importNpmLock { npmRoot = root + "/host/studio"; };

  nativeBuildInputs = [
    importNpmLock.npmConfigHook
    nodejs
    pkg-config
    wrapGAppsHook3
    makeWrapper
    copyDesktopItems
    imagemagick
  ];

  buildInputs = [
    glib-networking
    libayatana-appindicator
    openssl
    systemdLibs
    webkitgtk_4_1
  ]
  # Video backgrounds and previews play in Studio's web view.
  ++ (with gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-libav
  ]);

  # The Studio crate embeds the built web UI, so it has to exist to compile.
  preBuild = ''
    npm run build --prefix host/studio
  '';

  # As build-sidecars.sh: release builds refuse placeholder update keys.
  cargoBuildFlags = [
    "-p"
    "keyglass-studio"
    "-p"
    "keyglassd"
    "-p"
    "fluxctl"
    "--features"
    "keyglass-update/production-keys"
  ];

  # The CI workflow runs the tests; several need a keyboard or the network.
  doCheck = false;

  postInstall = ''
    # The media tools the daemon looks for next to its executable.
    ln -s ${lib.getExe' ffmpeg-headless "ffmpeg"} $out/bin/keyglass-ffmpeg
    ln -s ${lib.getExe' ffmpeg-headless "ffprobe"} $out/bin/keyglass-ffprobe

    res=$out/lib/keyglass-studio
    mkdir -p $res/assets
    cp -r assets/bundled_fonts assets/default_backgrounds assets/weather_icons assets/shortcuts $res/assets/
    cp -r modules $res/modules

    install -Dm644 host/packaging/linux/70-keyglass.rules -t $out/lib/udev/rules.d
    install -Dm644 host/packaging/linux/keyglassd.service -t $out/lib/systemd/user
    substituteInPlace $out/lib/systemd/user/keyglassd.service \
      --replace-fail /usr/bin/keyglassd $out/bin/keyglassd

    for size in 32 128 256 512; do
      mkdir -p $out/share/icons/hicolor/''${size}x''${size}/apps
      magick host/studio/src-tauri/icons/icon.png -resize ''${size}x''${size} \
        $out/share/icons/hicolor/''${size}x''${size}/apps/keyglass-studio.png
    done
  '';

  desktopItems = [
    (makeDesktopItem {
      name = "keyglass-studio";
      desktopName = "Keyglass Studio";
      comment = "Configure the Flux keyboard";
      exec = "keyglass-studio";
      icon = "keyglass-studio";
      startupWMClass = "keyglass-studio";
      categories = [
        "Utility"
        "Settings"
      ];
    })
  ];

  # Only Studio needs the GTK environment; fluxctl stays a plain executable.
  #
  # The daemon runs desktop tools by name: xdotool (the active window, for
  # automatic profiles), xkb-switch (the keyboard layout) and zenity (the tray
  # icon). They go first in its PATH. The tools it installs modules with go
  # last, so the user's own versions win.
  dontWrapGApps = true;
  postFixup = ''
    wrapGApp $out/bin/keyglass-studio
    wrapProgram $out/bin/keyglassd \
      --prefix PATH : ${
        lib.makeBinPath [
          xdotool
          xkb-switch
          zenity
        ]
      } \
      --suffix PATH : ${
        lib.makeBinPath [
          curl
          git
          gnutar
          unzip
        ]
      }
  '';

  meta = {
    description = "Open-source firmware and desktop software for the Flux keyboard";
    homepage = "https://github.com/keyglass-dev/keyglass";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "keyglass-studio";
    platforms = lib.platforms.linux;
  };
}
