{
  description = "App Actions: reference broker, MCP bridge and KRunner runner";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forAllSystems =
        build:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (
          system: build nixpkgs.legacyPackages.${system}
        );
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "app-actions";
          version = "0.1.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          # The tests start a private bus. zbus itself needs no C library.
          nativeCheckInputs = [ pkgs.dbus ];
          postInstall = ''
            install -Dm644 -t $out/share/krunner/dbusplugins krunner/*.desktop
            install -Dm644 -t $out/share/dbus-1/services krunner/*.service
            install -Dm644 -t $out/share/dbus-1/services broker/*.service
            substituteInPlace $out/share/dbus-1/services/*.service --replace-fail /usr/bin $out/bin
          '';
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            clippy
            dbus
            rustc
            rustfmt
          ];
        };
      });

      nixosModules.default = import ./nix/module.nix self;
    };
}
