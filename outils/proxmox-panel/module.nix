# Module NixOS : importer ce fichier suffit à installer et lancer le panel.
#   imports = [ ./claude-satis/outils/proxmox-panel/module.nix ];
# Secrets hors du store Nix (lisible par tous) : /etc/proxmox-panel.env, en chmod 600 :
#   PVE_HOST=pve.lan:8006
#   PVE_TOKEN=panel@pve!lecture=<uuid>
#   PVE_CA=/etc/pve-root-ca.pem
# + options facultatives (TITRE, THEME, CSS, SEUIL_*…) : voir proxmox-panel.env.exemple
{ pkgs, lib, ... }:
let
  panel = pkgs.rustPlatform.buildRustPackage {
    pname = "proxmox-panel";
    version = "0.1.0";
    src = lib.sourceByRegex ./. [ "Cargo\\..*" "src" "src/.*" ];
    cargoLock.lockFile = ./Cargo.lock;
  };
in
{
  environment.systemPackages = [ panel ];
  systemd.services.proxmox-panel = {
    wantedBy = [ "multi-user.target" ];
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    serviceConfig = {
      ExecStart = "${panel}/bin/proxmox-panel";
      EnvironmentFile = "/etc/proxmox-panel.env";
      DynamicUser = true;
      Restart = "always";
      RestartSec = 10;
    };
  };
}
