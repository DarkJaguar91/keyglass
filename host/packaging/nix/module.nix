# NixOS module: what the .deb sets up. Installs Keyglass Studio, the udev
# rules that let the logged-in user reach the keyboard and its RP2040 boot
# loader without root, and the keyglassd systemd user service, started at
# login for every user.
#
#   programs.keyglass.enable = true;
#
# A user can opt out of the service with
# `systemctl --user mask --now keyglassd.service`.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.keyglass;
in
{
  options.programs.keyglass = {
    enable = lib.mkEnableOption "Keyglass Studio and the keyglassd service for the Flux keyboard";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "keyglass.packages.\${system}.default";
      description = "The Keyglass package to use.";
    };

    service.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Whether to start keyglassd at login for every user. Without it, Keyglass
        Studio starts the daemon when it opens.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    services.udev.packages = [ cfg.package ];

    systemd.packages = lib.mkIf cfg.service.enable [ cfg.package ];
    systemd.user.services.keyglassd = lib.mkIf cfg.service.enable {
      wantedBy = [ "default.target" ];
      # zenity shows the daemon's notification area icon.
      path = [ pkgs.zenity ];
    };
  };
}
