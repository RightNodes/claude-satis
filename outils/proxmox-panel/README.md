# proxmox-panel

Page web en lecture seule : sur-provisionnement CPU/RAM/disque par nœud, VM/CT surdimensionnées, sauvegardes.
Un binaire de quelques Mo, aucune donnée stockée (rien à sauvegarder côté panel).

Token Proxmox et toutes les options : lancer le binaire sans variables, ou voir `proxmox-panel.env.exemple`.

## Docker compose

    cp proxmox-panel.env.exemple proxmox-panel.env && chmod 600 proxmox-panel.env   # remplir PVE_HOST, PVE_TOKEN
    scp root@pve:/etc/pve/pve-root-ca.pem .
    docker compose up -d --build

Puis http://127.0.0.1:8080 (tunnel SSH depuis un autre poste : `ssh -L 8080:127.0.0.1:8080 hôte`).

## NixOS

`imports = [ ./claude-satis/outils/proxmox-panel/module.nix ];`, détails en tête de `module.nix`.

## Binaire

    cargo build --release && PVE_HOST=... PVE_TOKEN=... PVE_CA=pve-root-ca.pem target/release/proxmox-panel
