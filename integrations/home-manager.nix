# Import (import ./integrations/home-manager.nix { caposBin = "/absolute/path/to/capos"; }).
# Keep the private catalog and approvals outside the Nix store.
{ caposBin }:
{ config, ... }:
{
  programs.direnv.enable = true;
  home.file.".local/bin/capos".source = config.lib.file.mkOutOfStoreSymlink caposBin;
  xdg.configFile."direnv/lib/capos.sh".source = ./direnv/capos.sh;
}
