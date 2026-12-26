# NixOS module: the broker, which D-Bus starts when a client needs it, the MCP bridge and
# the KRunner runner.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.app-actions;
in
{
  options.programs.app-actions = {
    enable = lib.mkEnableOption "App Actions, what the installed apps can do for other programs";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "app-actions.packages.\${system}.default";
      description = "The App Actions package to install.";
    };

    allowed = lib.mkOption {
      type = lib.types.listOf (lib.types.strMatching "[A-Za-z0-9_.-]+");
      default = [ ];
      example = [ "org.example.Notes" ];
      description = ''
        The IDs of the apps that are allowed from the start. What each person chooses, in
        a question of the broker or in the settings, wins over it.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    # Where the packages of the apps install their manifests.
    environment.pathsToLink = [ "/share/app-actions" ];
    services.dbus.packages = [ cfg.package ];
    environment.etc."xdg/app-actions/allowed" = lib.mkIf (cfg.allowed != [ ]) {
      text = lib.concatLines cfg.allowed;
    };
  };
}
