# proxmox-panel

Page web en lecture seule : sur-provisionnement CPU/RAM/disque par paliers, VM/CT surdimensionnées, conseils,
sauvegardes, plusieurs clusters, mise à jour en direct. Binaire Rust statique, image Docker ~4 Mo.

Ce dossier se suffit à lui-même (pas de sous-module, aucune clé) : on peut le copier tel quel dans un autre dépôt.

## Déploiement par un panel (Dockerfile seul)

Contexte de build : `https://github.com/RightNodes/claude-satis.git#claude/stoic-euler-a763dm:outils/proxmox-panel`

| | |
|---|---|
| Build | `Dockerfile` multi-étapes (rust:1-alpine → scratch), compile sans `.env` ni secret, dépendances figées (`--locked`) |
| Port | **8080/tcp** (HTTP, `EXPOSE 8080`), écoute sur `0.0.0.0` dans l'image |
| Santé | `HEALTHCHECK` intégré : `/proxmox-panel --sante` vérifie que le port répond (ne dépend pas de Proxmox) |
| Arrêt | sort en code 0 sur SIGTERM (et SIGINT), immédiatement |
| Utilisateur | non root : `65534:65534` (nobody) ; compatible système de fichiers en lecture seule et `cap_drop: ALL` |
| Données | **aucune** à garder : pas de `VOLUME`, le conteneur peut être recréé à tout moment |
| Config | uniquement par variables d'environnement, lues au démarrage (tableau ci-dessous) |

Une erreur de config (token manquant, CA invalide, section inconnue…) arrête le programme au démarrage avec
le message dans les logs du conteneur.

La page n'a **pas de mot de passe** : la publier derrière le reverse proxy / l'authentification du panel,
pas directement sur Internet.

## Variables d'environnement

Une variable vide compte comme absente (valeur par défaut).

| Variable | Obligatoire | Défaut | Rôle |
|---|---|---|---|
| `PVE_HOST` | **oui** | — | API Proxmox `hôte:port`, ex. `pve.lan:8006` (sans port : 443) |
| `PVE_TOKEN` | **oui** (secret) | — | token API `user@realm!id=uuid`, ex. `panel@pve!lecture=…` |
| `PVE_CA_FILE` | non | — | chemin du CA du cluster (`/etc/pve/pve-root-ca.pem`), ex. `/run/secrets/pve_ca` |
| `PVE_CA_PEM` | non | — | **ou** contenu PEM du CA ; `\n` accepté à la place des retours à la ligne. Pas les deux à la fois |
| `PVE_NOM` | non | l'hôte | nom de l'onglet du cluster |
| `PVE_INSECURE` | non | — | `1` = pas de vérification TLS (déconseillé ; sans CA ni ceci, seuls les certificats publics passent) |
| `PVE1_…` à `PVE99_…` | non | — | clusters en plus : mêmes 6 variables (`PVE2_HOST`, `PVE2_TOKEN`, `PVE2_CA_PEM`…), un onglet chacun |
| `ECOUTE` | non | `0.0.0.0:8080` (image) | adresse d'écoute ; hors Docker le défaut est `127.0.0.1:8080` |
| `TITRE` | non | `Proxmox` | titre de la page |
| `THEME` | non | `auto` | `auto`, `clair` ou `sombre` (le bouton de la page le change) |
| `CSS` | non | — | CSS ajouté après le style intégré, ex. `:root{--fond:#fdf6e3}` |
| `CSS_FILE` | non | — | **ou** chemin d'un fichier CSS |
| `RAFRAICHIR` | non | `10` | secondes entre deux mises à jour en direct de la page |
| `CACHE` | non | `300` | secondes de cache des configs VM, sauvegardes et historiques 7 jours (CPU/RAM toujours relus) |
| `MASQUER` | non | — | sections à cacher : `tuiles,noeuds,overhead,stockage,vms,sauvegardes,conseils` |
| `SEUIL_CPU` | non | `2,3,4` | paliers du ratio vCPU ÷ threads (autant que voulu, ex. `1,1.2,2,3,4`) |
| `SEUIL_MEM` | non | `0.8,1` | paliers du ratio RAM allouée ÷ physique |
| `SEUIL_DISK` | non | `0.8,1` | paliers du ratio disque provisionné ÷ capacité |
| `SOUS_UTIL` | non | `50` | % de RAM utilisée sous lequel une VM allumée est « surdimensionnée » |

Paliers : vert sous le premier, du jaune à l'orange entre, rouge au-dessus du dernier ; une seule valeur `v` = `0.8×v,v`.

## Réseau sortant

| Destination | Port | Pourquoi |
|---|---|---|
| chaque `PVE*_HOST` | celui de la variable, en général **8006/tcp** (HTTPS) | API Proxmox, lecture seule |
| résolveur DNS du conteneur | 53/udp et tcp | seulement si `PVE*_HOST` est un nom et non une IP |

Rien d'autre à l'exécution (aucune télémétrie, aucune mise à jour). Au **build** seulement : Docker Hub
(`rust:1-alpine`), `dl-cdn.alpinelinux.org` (musl-dev), `index.crates.io` et `static.crates.io` (crates Rust), en 443/tcp.

## Token Proxmox (une fois par cluster, en root sur un nœud)

    pveum role add PanelLecture --privs "Sys.Audit VM.Audit Datastore.Audit"
    pveum user add panel@pve
    for p in /nodes /vms /storage; do pveum acl modify $p --users panel@pve --roles PanelLecture; done
    pveum acl modify / --users panel@pve --roles PanelLecture --propagate 0   # sauvegardes
    pveum user token add panel@pve lecture --privsep 0                       # → PVE_TOKEN=panel@pve!lecture=<uuid>

CA du cluster pour `PVE_CA_PEM` : `cat /etc/pve/pve-root-ca.pem` sur un nœud.

## Docker compose (en local, sans panel)

    git clone -b claude/stoic-euler-a763dm https://github.com/RightNodes/claude-satis.git
    cd claude-satis/outils/proxmox-panel
    cp .env.exemple .env && chmod 600 .env        # remplir PVE_HOST, PVE_TOKEN (+ PVE2_… si besoin)
    mkdir certs && scp root@pve:/etc/pve/pve-root-ca.pem certs/pve.pem
    docker compose up -d --build

Puis http://127.0.0.1:8080 (`PORT` dans `.env` pour changer le port publié).

## NixOS

`imports = [ ./chemin/vers/proxmox-panel/module.nix ];` et les mêmes variables dans `/etc/proxmox-panel.env`
(chmod 600). Détails en tête de `module.nix`.

## Binaire

    cargo build --release && PVE_HOST=... PVE_TOKEN=... PVE_CA_FILE=pve-root-ca.pem target/release/proxmox-panel
