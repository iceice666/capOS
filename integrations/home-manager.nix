# Import (import ./integrations/home-manager.nix { caposBin = "/absolute/path/to/capos"; }).
# Keep the private catalog and approvals outside the Nix store.
{ caposBin, package ? null }:
{ config, ... }:
{
  programs.direnv.enable = true;
  # The hooks invoke this fixed path even if a project changes PATH.
  home.file.".local/bin/capos".source =
    if caposBin == null then "${package}/bin/capos" else config.lib.file.mkOutOfStoreSymlink caposBin;
  xdg.configFile."direnv/lib/capos.sh".source = ./direnv/capos.sh;
  xdg.configFile."capos-hooks/capos.zsh".source = ./capos.zsh;
  xdg.configFile."capos-hooks/capos.fish".source = ./capos.fish;
}
