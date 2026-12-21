{
  description = "Keyglass: open-source firmware and desktop software for the Flux keyboard";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        keyglass-studio = pkgs.callPackage ./host/packaging/nix/package.nix { };
        default = keyglass-studio;
      });

      nixosModules.default =
        { pkgs, ... }:
        {
          imports = [ ./host/packaging/nix/module.nix ];
          programs.keyglass.package =
            nixpkgs.lib.mkDefault
              self.packages.${pkgs.stdenv.hostPlatform.system}.keyglass-studio;
        };

      overlays.default = final: _prev: {
        keyglass-studio = final.callPackage ./host/packaging/nix/package.nix { };
      };

      checks = forAllSystems (pkgs: {
        inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) keyglass-studio;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.keyglass-studio ];
          packages = with pkgs; [
            cargo-tauri
            clippy
            rustfmt
            rust-analyzer
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
