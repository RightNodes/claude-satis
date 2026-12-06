# satis — galerie de jeux

- `index.html` : galerie
- `audio/ambiances.html` : mélangeur d'ambiances sonores (pluie, océan, feu…), sons synthétisés en direct
- `jeux/` : un fichier autonome par jeu — billes, tranche, bulles, sable, mandala, dominos, lavage, gelée, marbre
- `outils/proxmox-panel/` : panel Proxmox en lecture seule (sur-provisionnement CPU/RAM/disque), binaire Rust ~2 Mo, ~5 Mo de RAM, token à droits minimaux (Sys.Audit, VM.Audit, Datastore.Audit). Sous NixOS : importer `outils/proxmox-panel/module.nix` — `cargo build --release`, usage et création du token : lancer le binaire sans variables

Ouvrir `index.html` dans un navigateur suffit, aucun build.

## Ajouter un jeu
1. Déposer `jeux/mon-jeu.html`.
2. Copier une carte `<a class="card">` dans `index.html`.

## Héberger en le gardant privé
GitHub Pages sur un dépôt public est visible par tout le monde.
Pour un accès réservé à soi : Cloudflare Pages + Cloudflare Access (connexion par e-mail), ou Netlify/Vercel avec protection par mot de passe.
