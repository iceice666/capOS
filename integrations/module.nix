{ packages }:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.capos;
  files = import ./home-manager.nix {
    caposBin = cfg.binary;
    inherit (cfg) package;
  };
in
{
  options.programs.capos = {
    enable = lib.mkEnableOption "capOS and its direnv integration";
    package = lib.mkOption {
      type = lib.types.package;
      default = packages.${pkgs.stdenv.hostPlatform.system}.capos;
      defaultText = lib.literalExpression "inputs.capos.packages.${pkgs.stdenv.hostPlatform.system}.capos";
      description = "Package providing bin/capos. Set binary to use an external installation instead.";
    };
    binary = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "/.+");
      default = null;
      example = "/opt/capos/bin/capos";
      description = "Absolute path to a trusted capos executable outside the project. Takes precedence over package.";
    };
    enableZshIntegration = lib.mkEnableOption "automatic capOS shell entry in interactive zsh";
    enableFishIntegration = lib.mkEnableOption "automatic capOS shell entry in interactive fish";
  };

  config = lib.mkIf cfg.enable (lib.mkMerge [
    (files { inherit config; })
    {
      assertions = [
        {
          assertion = cfg.binary != "${config.home.homeDirectory}/.local/bin/capos";
          message = "Set programs.capos.binary to the original executable to avoid a symlink loop.";
        }
      ];
      home.packages = lib.optional (cfg.binary == null) cfg.package;
      home.sessionPath = lib.optional (cfg.binary != null) "${config.home.homeDirectory}/.local/bin";
    }
    # Load after direnv. Entry replaces the shell, so keep each hook opt-in.
    (lib.mkIf cfg.enableZshIntegration {
      programs.zsh.initContent = lib.mkOrder 2000 ''
        source ${./capos.zsh}
      '';
    })
    (lib.mkIf cfg.enableFishIntegration {
      programs.fish.interactiveShellInit = lib.mkOrder 2000 ''
        source ${./capos.fish}
      '';
    })
  ]);
}
