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

        # The examples in other languages: GTK with Python, Qt with C++.
        examples = pkgs.symlinkJoin {
          name = "app-actions-examples";
          paths = [
            (pkgs.stdenv.mkDerivation {
              name = "example-timer";
              src = self;
              sourceRoot = "source/examples/gtk";
              nativeBuildInputs = with pkgs; [
                gobject-introspection
                wrapGAppsHook4
              ];
              buildInputs = [
                pkgs.gtk4
                (pkgs.python3.withPackages (python: [ python.pygobject3 ]))
              ];
              makeFlags = [ "PREFIX=$(out)" ];
            })
            (pkgs.stdenv.mkDerivation {
              name = "example-shrink";
              src = self;
              sourceRoot = "source/examples/qt";
              nativeBuildInputs = with pkgs; [
                cmake
                ninja
                qt6.wrapQtAppsHook
              ];
              buildInputs = [ pkgs.qt6.qtbase ];
            })
          ];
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

        # What the tests of the examples in other languages need.
        examples = pkgs.mkShell {
          inputsFrom = [ self.devShells.${pkgs.stdenv.hostPlatform.system}.default ];
          packages = with pkgs; [
            gobject-introspection
            (python3.withPackages (python: [ python.pygobject3 ]))
            xvfb-run
          ];
        };
      });

      nixosModules.default = import ./nix/module.nix self;
    };
}
