# proxmox-panel

Page web en lecture seule : sur-provisionnement CPU/RAM/disque par nœud, VM/CT surdimensionnées, sauvegardes.
Un binaire de quelques Mo (image Docker ~4 Mo), aucune donnée stockée. Un ou plusieurs clusters (un onglet chacun).

Ce dossier se suffit à lui-même : on peut le copier tel quel dans un autre dépôt.

## Token Proxmox (une fois par cluster, en root sur un nœud)

    pveum role add PanelLecture --privs "Sys.Audit VM.Audit Datastore.Audit"
    pveum user add panel@pve
    for p in /nodes /vms /storage; do pveum acl modify $p --users panel@pve --roles PanelLecture; done
    pveum acl modify / --users panel@pve --roles PanelLecture --propagate 0   # sauvegardes
    pveum user token add panel@pve lecture --privsep 0                       # → PVE_TOKEN=panel@pve!lecture=<uuid>

## Docker compose

    git clone -b claude/stoic-euler-a763dm git@github.com:RightNodes/claude-satis.git
    cd claude-satis/outils/proxmox-panel
    cp .env.exemple .env && chmod 600 .env        # remplir PVE_HOST, PVE_TOKEN (+ PVE2_… si besoin)
    mkdir certs && scp root@pve:/etc/pve/pve-root-ca.pem certs/pve.pem
    docker compose up -d --build

Puis http://127.0.0.1:8080 (depuis un autre poste : `ssh -L 8080:127.0.0.1:8080 hôte`).
Mise à jour : `git pull && docker compose up -d --build`. Logs : `docker compose logs -f`.

Tout se règle dans `.env` (détails dans `.env.exemple`) :

| Variable | Défaut | Rôle |
|---|---|---|
| `PVE_HOST`, `PVE_TOKEN` | — | cluster principal (obligatoire) |
| `PVE_CA`, `PVE_INSECURE`, `PVE_NOM` | —, —, l'hôte | certificat, vérif TLS coupée si `1`, nom de l'onglet |
| `PVE1_…` à `PVE99_…` | — | clusters en plus, mêmes 5 variables |
| `TITRE`, `THEME`, `CSS` | Proxmox, auto, — | apparence |
| `RAFRAICHIR`, `CACHE` | 10, 300 | secondes : mise à jour en direct, cache des configs et sauvegardes |
| `MASQUER` | — | sections à cacher : `tuiles,noeuds,overhead,stockage,vms,sauvegardes,conseils` |
| `SEUIL_CPU`, `SEUIL_MEM`, `SEUIL_DISK` | 2,3,4 · 0.8,1 · 0.8,1 | paliers du ratio alloué ÷ physique, autant que voulu (ex. `1,1.2,2,3,4`) |
| `SOUS_UTIL` | 50 | % de RAM utilisée sous lequel une VM est surdimensionnée |
| `PORT` | 127.0.0.1:8080 | compose seulement ; `0.0.0.0:8080` ouvre au réseau (pas de mot de passe) |

Une erreur de configuration (token manquant, section inconnue, CA illisible) arrête le conteneur
avec le message dans `docker compose logs`.

## NixOS

`imports = [ ./chemin/vers/proxmox-panel/module.nix ];` et les mêmes variables dans `/etc/proxmox-panel.env`
(chmod 600, chemins de CA absolus). Détails en tête de `module.nix`.

## Binaire

    cargo build --release && PVE_HOST=... PVE_TOKEN=... PVE_CA=pve-root-ca.pem target/release/proxmox-panel
