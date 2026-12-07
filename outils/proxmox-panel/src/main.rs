//! Panel Proxmox en lecture seule : vCPU, RAM et disque alloués vs physique (sur-provisionnement), sauvegardes.
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::cell::RefCell;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::env;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const USAGE: &str = "\
  PVE_HOST=pve.lan:8006 PVE_TOKEN='panel@pve!lecture=<uuid>' PVE_CA_FILE=pve-root-ca.pem proxmox-panel
  puis ouvrir http://127.0.0.1:8080
Plusieurs clusters : PVE1_HOST, PVE1_TOKEN, PVE2_HOST… (jusqu'à PVE99), un onglet chacun.
  Par cluster : _HOST, _TOKEN, _CA_FILE ou _CA_PEM, _INSECURE, _NOM (nom de l'onglet, défaut : l'hôte).
Token en lecture seule, droits minimaux (en root sur un nœud) :
  pveum role add PanelLecture --privs \"Sys.Audit VM.Audit Datastore.Audit\"
  pveum user add panel@pve          # sans mot de passe : ne peut pas se connecter
  for p in /nodes /vms /storage; do pveum acl modify $p --users panel@pve --roles PanelLecture; done
  pveum acl modify / --users panel@pve --roles PanelLecture --propagate 0   # sauvegardes
  pveum user token add panel@pve lecture --privsep 0
CA = /etc/pve/pve-root-ca.pem du cluster : chemin dans PVE_CA_FILE (ex. /run/secrets/pve_ca)
  ou contenu dans PVE_CA_PEM (\\n accepté à la place des retours à la ligne).
PVE_INSECURE=1 coupe la vérification TLS (déconseillé).
Une variable vide compte comme absente.
Options (variable=défaut) :
  ECOUTE=127.0.0.1:8080  adresse d'écoute (0.0.0.0:8080 dans l'image Docker) ; la page n'a pas de mot de passe
  TITRE=Proxmox          titre de la page
  THEME=auto             auto, clair ou sombre
  CSS=  CSS_FILE=        CSS ajouté après le style intégré, en contenu ou par chemin, ex. :root{--fond:#fdf6e3}
  RAFRAICHIR=10          secondes entre deux mises à jour en direct de la page (Proxmox actualise toutes les 10 s)
  CACHE=300              secondes de cache des configs VM et sauvegardes (CPU/RAM toujours relus)
  SEUIL_CPU=2,3,4  SEUIL_MEM=0.8,1  SEUIL_DISK=0.8,1
                         paliers du ratio alloué/physique : vert sous le 1er, du jaune à l'orange entre,
                         rouge au-dessus du dernier ; une seule valeur v = paliers 0.8×v,v
  SOUS_UTIL=50           VM allumée sous ce % de RAM utilisée : marquée surdimensionnée
  MASQUER=               sections à cacher, ex. stockage,sauvegardes ; choix :
                         tuiles,noeuds,overhead,stockage,vms,sauvegardes,conseils (moins d'appels API)";
const SECTIONS: [&str; 7] = ["tuiles", "noeuds", "overhead", "stockage", "vms", "sauvegardes", "conseils"];
const GIB: f64 = 1073741824.0;

struct Conf {
    titre: String,
    theme: String,
    css: String,
    rafraichir: u32,
    cache: u64,
    cpu: Vec<f64>,
    mem: Vec<f64>,
    disk: Vec<f64>,
    sous_util: f64,
    masquer: Vec<String>,
}
impl Conf {
    fn voir(&self, section: &str) -> bool {
        !self.masquer.iter().any(|m| m == section)
    }
    fn lire(var: impl Fn(&str) -> Option<String>) -> Conf {
        let nb = |k: &str, d: f64| var(k).map_or(d, |v| v.parse().unwrap_or_else(|_| panic!("{k}={v} : nombre attendu")));
        let paliers = |k: &str, d: &str| {
            let v = var(k).unwrap_or(d.into());
            let p: Vec<f64> = v.split(',').map(|x| x.trim().parse().unwrap_or_else(|_| panic!("{k}={v} : nombres séparés par des virgules attendus"))).collect();
            assert!(p[0] > 0.0 && p.windows(2).all(|w| w[0] < w[1]), "{k}={v} : valeurs positives et croissantes attendues");
            if p.len() == 1 { vec![0.8 * p[0], p[0]] } else { p }
        };
        Conf {
            titre: var("TITRE").unwrap_or("Proxmox".into()),
            theme: var("THEME").unwrap_or_default(),
            css: fichier(&var, "CSS_FILE", "CSS").unwrap_or_default(),
            rafraichir: (nb("RAFRAICHIR", 10.0) as u32).max(1),
            cache: nb("CACHE", 300.0) as u64,
            cpu: paliers("SEUIL_CPU", "2,3,4"),
            mem: paliers("SEUIL_MEM", "0.8,1"),
            disk: paliers("SEUIL_DISK", "0.8,1"),
            sous_util: nb("SOUS_UTIL", 50.0),
            masquer: var("MASQUER").unwrap_or_default().split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty())
                .inspect(|m| assert!(SECTIONS.contains(&m.as_str()), "MASQUER : « {m} » inconnu, choix : {}", SECTIONS.join(",")))
                .collect(),
        }
    }
}

// fichier donné par chemin (ex. /run/secrets/…) ou par contenu ; \n littéraux acceptés pour les panels sans variable multiligne
fn fichier(var: &impl Fn(&str) -> Option<String>, chemin: &str, contenu: &str) -> Option<String> {
    match (var(chemin), var(contenu)) {
        (Some(_), Some(_)) => panic!("{chemin} et {contenu} sont définis : n'en garder qu'un"),
        (Some(f), None) => Some(std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{chemin}={f} : {e}"))),
        (None, c) => c.map(|c| c.replace("\\n", "\n")),
    }
}

struct Pve {
    nom: String,
    host: String,
    token: String,
    ca: Option<String>, // contenu PEM
    insecure: bool,
}
// PVE_* puis PVE1_* … PVE99_* ; les trous sont permis (commenter PVE3_HOST retire ce cluster)
fn lire_pve(var: impl Fn(&str) -> Option<String>) -> Vec<Pve> {
    std::iter::once("PVE".to_string()).chain((1..100).map(|i| format!("PVE{i}"))).filter_map(|p| {
        let host = var(&format!("{p}_HOST"))?;
        assert!(var(&format!("{p}_CA")).is_none(), "{p}_CA est remplacé par {p}_CA_FILE (chemin) ou {p}_CA_PEM (contenu)");
        Some(Pve {
            nom: var(&format!("{p}_NOM")).unwrap_or_else(|| host.split(':').next().unwrap_or_default().to_string()),
            token: var(&format!("{p}_TOKEN")).unwrap_or_else(|| panic!("{p}_HOST défini sans {p}_TOKEN")),
            ca: fichier(&var, &format!("{p}_CA_FILE"), &format!("{p}_CA_PEM")),
            insecure: var(&format!("{p}_INSECURE")).as_deref() == Some("1"),
            host,
        })
    }).collect()
}

fn n(v: &Value, k: &str) -> f64 {
    v[k].as_f64().unwrap_or(0.0)
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("?")
}
fn esc(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
fn gib(x: f64) -> String {
    format!("{:.0} Gio", x / GIB)
}
fn il_y_a(sec: f64) -> String {
    let m = (sec / 60.0).max(0.0) as u64;
    match m { 0..=59 => format!("il y a {m} min"), 60..=2879 => format!("il y a {} h", m / 60), _ => format!("il y a {} j", m / 1440) }
}
// 2 décimales au plus, sans zéros inutiles : 3.2000000000000006 → 3.2
fn x(v: f64) -> String {
    format!("{}", (v * 100.0).round() / 100.0)
}
// palier k sur n : 0 vert, n rouge, entre les deux du jaune vers l'orange → (classe, style)
fn teinte(k: usize, n: usize) -> (&'static str, String) {
    match k {
        0 => ("o", String::new()),
        _ if k >= n => ("a", String::new()),
        _ => ("w", format!("--c:hsl({:.0} 95% 45%)", 50.0 - 30.0 * (k - 1) as f64 / (n - 1).max(1) as f64)),
    }
}
fn palier(r: f64, p: &[f64]) -> usize {
    p.iter().filter(|&&x| r > x).count()
}
fn rouge(alloue: f64, phys: f64, p: &[f64]) -> bool {
    phys > 0.0 && palier(alloue / phys, p) == p.len()
}
fn cellule(alloue: f64, phys: f64, p: &[f64]) -> String {
    if phys == 0.0 {
        return "<td>?</td>".into();
    }
    let r = alloue / phys;
    let (e, c) = teinte(palier(r, p), p.len());
    format!("<td class={e} style=\"--p:{:.0}%;{c}\">{}{r:.2}×</td>", (r / p[p.len() - 1] * 100.0).min(100.0), if e == "a" { "⚠ " } else { "" })
}
fn tuile(titre: &str, alloue: f64, phys: f64, p: &[f64], detail: &str) -> String {
    if phys == 0.0 {
        return format!("<div class=tuile><span>{titre}</span><b>?</b></div>");
    }
    let (r, n) = (alloue / phys, p.len());
    let k = palier(r, p);
    let (e, c) = teinte(k, n);
    let lib = match k {
        0 => format!("✓ sous {}×", x(p[0])),
        _ if k == n => format!("⚠ au-dessus du seuil ({}×)", x(p[n - 1])),
        _ => format!("palier {k}/{n} : entre {}× et {}×", x(p[k - 1]), x(p[k])),
    };
    format!("<div class=tuile><span>{titre}</span><b>{r:.2}×</b><div class=jauge><i class={e} style=\"width:{:.0}%;{c}\"></i></div>\
             <small>{detail}<br>{lib}</small></div>", (r / p[n - 1] * 100.0).min(100.0))
}
fn legende(nom: &str, p: &[f64]) -> String {
    let n = p.len();
    let cases: String = (0..=n).map(|k| {
        let (e, c) = teinte(k, n);
        let lib = match k { 0 => format!("≤ {}×", x(p[0])), _ if k == n => format!("&gt; {}×", x(p[n - 1])), _ => format!("{}–{}×", x(p[k - 1]), x(p[k])) };
        format!("<span class=\"pastille {e}\" style=\"{c}\">{lib}</span>")
    }).collect();
    format!("<div class=legende>{nom}{cases}</div>")
}
// un stockage partagé n'est compté qu'une fois
fn cle(st: &Value) -> String {
    if n(st, "shared") > 0.0 { s(st, "storage") } else { s(st, "id") }.to_string()
}
fn somme(gs: &[&Value], k: &str, actifs: bool) -> f64 {
    gs.iter().filter(|g| !actifs || s(g, "status") == "running").map(|g| n(g, k)).fold(0.0, |a, x| a + x) // sum() d'une liste vide donne -0
}
// ligne de config VM/CT « scsi0: local-lvm:vm-100-disk-0,size=32G » → (stockage, octets) ; CD-ROM et montages ignorés
fn disque<'a>(k: &str, v: &'a str) -> Option<(&'a str, f64)> {
    let bus = k.trim_end_matches(|c: char| c.is_ascii_digit());
    if !matches!(bus, "scsi" | "virtio" | "sata" | "ide" | "efidisk" | "tpmstate" | "rootfs" | "mp") || v.contains("media=cdrom") {
        return None;
    }
    let (stockage, _) = v.split_once(':')?;
    let taille = v.split(',').find_map(|p| p.strip_prefix("size="))?;
    let (nb, unite) = taille.split_at(taille.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(taille.len()));
    let mult = match unite { "" => 1.0, "K" => 1024.0, "M" => 1048576.0, "G" => GIB, "T" => GIB * 1024.0, _ => return None };
    Some((stockage, nb.parse::<f64>().ok()? * mult))
}

// Disque provisionné lu dans la config des VM/CT (VM.Audit) : le contenu des stockages
// masque les disques de VM sans VM.Config.Disk, un droit d'écriture.
fn collecter(api: &dyn Fn(&str) -> Result<Value, String>, c: &Conf) -> Result<String, String> {
    let res = api("/cluster/resources")?;
    let res = res.as_array().ok_or("réponse inattendue")?;
    let (mut prov, mut par_vm, mut illisibles) = (HashMap::new(), HashMap::new(), 0);
    let disques = ["tuiles", "stockage", "vms", "conseils"].iter().any(|x| c.voir(x));
    // templates inclus : leurs disques occupent le stockage
    for g in res.iter().filter(|g| disques && matches!(s(g, "type"), "qemu" | "lxc")) {
        let Ok(conf) = api(&format!("/nodes/{}/{}/{}/config", s(g, "node"), s(g, "type"), g["vmid"])) else {
            illisibles += 1;
            continue;
        };
        for (k, v) in conf.as_object().into_iter().flatten() {
            let Some((nom, octets)) = disque(k, v.as_str().unwrap_or("")) else { continue };
            *par_vm.entry(g["vmid"].to_string()).or_insert(0.0) += octets;
            if let Some(st) = res.iter().find(|r| s(r, "type") == "storage" && s(r, "node") == s(g, "node") && s(r, "storage") == nom) {
                *prov.entry(cle(st)).or_insert(0.0) += octets;
            }
        }
    }
    // sauvegardes : Sys.Audit sur / ; sans ce droit la section le dit au lieu de bloquer la page
    let sauv = c.voir("sauvegardes");
    let sans_job: Option<HashSet<String>> = sauv.then(|| api("/cluster/backup-info/not-backed-up").ok()).flatten()
        .map(|v| v.as_array().into_iter().flatten().map(|g| g["vmid"].to_string()).collect());
    let taches = if sauv { api("/cluster/tasks").unwrap_or_default() } else { Value::Null };
    // pics CPU (vCPU) et RAM sur 7 jours des invités allumés, pour des conseils stables ; sans données : pas de conseil
    let mut pics = HashMap::new();
    for g in res.iter().filter(|g| c.voir("conseils") && matches!(s(g, "type"), "qemu" | "lxc") && s(g, "status") == "running") {
        let Ok(rrd) = api(&format!("/nodes/{}/{}/{}/rrddata?timeframe=week&cf=MAX", s(g, "node"), s(g, "type"), g["vmid"])) else { continue };
        let points = rrd.as_array().into_iter().flatten();
        let pic = points.fold((0.0f64, 0.0f64), |(cpu, mem), p| (cpu.max(n(p, "cpu") * n(g, "maxcpu")), mem.max(n(p, "mem"))));
        if pic.1 > 0.0 {
            pics.insert(g["vmid"].to_string(), pic);
        }
    }
    let maintenant = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    Ok(rendre(res, &prov, &par_vm, &pics, illisibles, sans_job.as_ref(), &taches, maintenant, c))
}

// v = [threads, vCPU actives, vCPU toutes, RAM physique, RAM actives, RAM toutes]
fn ligne_over(nom: &str, v: [f64; 6], classe: &str, c: &Conf) -> String {
    let [cpu, cr, ct, mem, mr, mt] = v;
    format!(
        "<tr{classe}><td>{nom}</td><td>{cr} / {ct} sur {cpu}</td>{}{}<td>{:+}</td>\
         <td>{} / {} sur {}</td>{}{}<td>{:+.0} Gio</td></tr>",
        cellule(cr, cpu, &c.cpu), cellule(ct, cpu, &c.cpu), ct - cpu,
        gib(mr), gib(mt), gib(mem), cellule(mr, mem, &c.mem), cellule(mt, mem, &c.mem), (mt - mem) / GIB)
}

// (tuile de synthèse, section) des sauvegardes ; sans_job = None si le droit Sys.Audit sur / manque
type Conseils = Vec<(usize, String)>; // (priorité 0 = urgent … 3 = info, texte)

fn sauvegardes(invites: &[&Value], sans_job: Option<&HashSet<String>>, taches: &Value, maintenant: f64) -> (String, String, Conseils) {
match sans_job {
    None => ("<div class=tuile><span>Sauvegardes</span><b>?</b><small>droit Sys.Audit sur / manquant</small></div>".into(),
             "<p class=hs>⚠ Sauvegardes illisibles : il manque Sys.Audit sur / (commande pveum acl … --propagate 0).</p>".into(),
             vec![(1, "Donner Sys.Audit sur / au token (pveum acl modify / … --propagate 0) pour suivre les sauvegardes.".into())]),
    Some(sj) => {
        let manquants: Vec<String> = invites.iter().filter(|g| sj.contains(&g["vmid"].to_string()))
            .map(|g| format!("{} {}", g["vmid"], esc(s(g, "name")))).collect();
        let resume = if manquants.is_empty() {
            "<p>✓ Toutes les VM/CT sont dans un job de sauvegarde.</p>".to_string()
        } else {
            format!("<p class=hs>⚠ {} VM/CT dans aucun job de sauvegarde : {}</p>", manquants.len(), manquants.join(", "))
        };
        // un job lance une tâche vzdump par nœud : on garde la plus récente de chaque nœud
        let mut derniere: HashMap<&str, &Value> = HashMap::new();
        for t in taches.as_array().into_iter().flatten().filter(|t| s(t, "type") == "vzdump") {
            let d = derniere.entry(s(t, "node")).or_insert(t);
            if n(t, "starttime") > n(d, "starttime") { *d = t; }
        }
        let mut derniere: Vec<&Value> = derniere.into_values().collect();
        derniere.sort_by_key(|t| s(t, "node"));
        let en_erreur = |t: &&&Value| t["status"].as_str().is_some_and(|x| x != "OK" && !x.starts_with("WARNINGS"));
        let erreur = derniere.iter().any(|t| en_erreur(&t));
        let mut conseils: Conseils = derniere.iter().filter(en_erreur).map(|t| (0, format!(
            "Dernière sauvegarde en erreur sur {} ({}) : ouvrir la tâche dans Proxmox (nœud → Historique des tâches).",
            esc(s(t, "node")), esc(s(t, "status"))))).collect();
        if !manquants.is_empty() {
            conseils.push((1, format!("Ajouter à un job de sauvegarde (Datacenter → Sauvegarde) : {}.", manquants.join(", "))));
        }
        let (ok, total) = (invites.len() - manquants.len(), invites.len());
        let (e, lib) = match (manquants.len(), erreur) {
            (0, false) => ("o", "✓ tout est couvert".to_string()),
            (0, true) => ("a", "⚠ dernière sauvegarde en erreur".to_string()),
            (m, _) => ("a", format!("⚠ {m} sans job")),
        };
        let tuile = format!("<div class=tuile><span>Sauvegardes</span><b>{ok}/{total}</b><div class=jauge><i class={e} style=width:{:.0}%></i></div>\
            <small>VM/CT dans un job<br>{lib}</small></div>", if total > 0 { ok as f64 / total as f64 * 100.0 } else { 100.0 });
        let lignes: String = derniere.iter().map(|t| {
            let (debut, fin) = (n(t, "starttime"), n(t, "endtime"));
            let resultat = match t["status"].as_str() {
                None => "en cours".to_string(),
                Some("OK") => "✓ OK".to_string(),
                Some(x) if x.starts_with("WARNINGS") => format!("<span class=sd>⚠ {}</span>", esc(x)),
                Some(x) => format!("<span class=hs>⚠ {}</span>", esc(x)),
            };
            let duree = if fin > 0.0 { format!("{:.0} min", (fin - debut) / 60.0) } else { "—".into() };
            format!("<tr><td>{}</td><td>{}</td><td>{duree}</td><td>{resultat}</td></tr>", esc(s(t, "node")), il_y_a(maintenant - debut))
        }).collect();
        let section = if lignes.is_empty() {
            resume + "<p>Aucune sauvegarde dans les tâches récentes du cluster.</p>"
        } else {
            resume + "<div class=boite><table><tr><th>Nœud</th><th>Dernière sauvegarde</th><th>Durée</th><th>Résultat</th></tr>" + &lignes + "</table></div>"
        };
        (tuile, section, conseils)
    }
}
}

#[allow(clippy::too_many_arguments)]
fn rendre(res: &[Value], prov: &HashMap<String, f64>, par_vm: &HashMap<String, f64>, pics: &HashMap<String, (f64, f64)>, illisibles: usize,
          sans_job: Option<&HashSet<String>>, taches: &Value, maintenant: f64, c: &Conf) -> String {
    let invites: Vec<&Value> = res.iter()
        .filter(|g| matches!(s(g, "type"), "qemu" | "lxc") && n(g, "template") == 0.0).collect();
    let mut noeuds: Vec<&Value> = res.iter().filter(|r| s(r, "type") == "node").collect();
    noeuds.sort_by_key(|r| s(r, "node"));
    let (mut lignes_base, mut lignes_over, mut tot) = (String::new(), String::new(), [0.0; 6]);
    let mut conseils = Conseils::new();
    let plusieurs = noeuds.len() > 1;
    for nd in noeuds {
        let gs: Vec<&Value> = invites.iter().copied().filter(|g| s(g, "node") == s(nd, "node")).collect();
        let actifs = gs.iter().filter(|g| s(g, "status") == "running").count();
        let (cpu, mem) = (n(nd, "maxcpu"), n(nd, "maxmem"));
        let v = [cpu, somme(&gs, "maxcpu", true), somme(&gs, "maxcpu", false), mem, somme(&gs, "maxmem", true), somme(&gs, "maxmem", false)];
        let en_ligne = s(nd, "status") == "online";
        lignes_base += &format!(
            "<tr><td>{}</td><td>{}</td><td>{actifs}/{}</td><td>{cpu}</td><td>{:.0}%</td><td>{}</td><td>{} ({:.0}%)</td></tr>",
            esc(s(nd, "node")), if en_ligne { "✓ en ligne".into() } else { format!("<span class=hs>⚠ {}</span>", esc(s(nd, "status"))) },
            gs.len(), n(nd, "cpu") * 100.0, gib(mem), gib(n(nd, "mem")), if mem > 0.0 { n(nd, "mem") / mem * 100.0 } else { 0.0 });
        lignes_over += &ligne_over(&esc(s(nd, "node")), v, "", c);
        let nom = esc(s(nd, "node"));
        if !en_ligne {
            conseils.push((0, format!("Nœud {nom} hors ligne ({}) : ses VM/CT ne tournent pas.", esc(s(nd, "status")))));
        }
        let [_, cr, ct, _, mr, mt] = v;
        let seuil = |p: &[f64]| x(p[p.len() - 1]);
        if rouge(mr, mem, &c.mem) {
            conseils.push((0, format!("Nœud {nom} : les VM/CT allumées ont déjà {} de RAM pour {} physiques ({:.2}×, seuil {}×) : \
                risque de swap ou de VM arrêtées. Réduire les VM surdimensionnées ou en migrer.", gib(mr), gib(mem), mr / mem, seuil(&c.mem))));
        } else if rouge(mt, mem, &c.mem) {
            conseils.push((1, format!("Nœud {nom} : {} de RAM allouée pour {} physiques ({:.2}×, seuil {}×). Si toutes les VM/CT démarrent : \
                {:+.0} Gio par rapport à la RAM physique. Réduire les VM surdimensionnées ou supprimer les VM éteintes inutiles.",
                gib(mt), gib(mem), mt / mem, seuil(&c.mem), (mt - mem) / GIB)));
        }
        if rouge(cr, cpu, &c.cpu) || rouge(ct, cpu, &c.cpu) {
            let (a, quoi) = if rouge(cr, cpu, &c.cpu) { (cr, "allumées") } else { (ct, "toutes VM/CT") };
            conseils.push((1, format!("Nœud {nom} : {a} vCPU ({quoi}) pour {cpu} threads ({:.2}×, seuil {}×) : lenteurs possibles quand \
                plusieurs VM calculent en même temps. Réduire les vCPU des VM peu chargées.", a / cpu, seuil(&c.cpu))));
        }
        tot.iter_mut().zip(v).for_each(|(t, x)| *t += x);
    }
    if plusieurs {
        lignes_over += &ligne_over("Cluster", tot, " class=t", c);
    }

    // shortcut: CPU et RAM instantanés (pas de moyenne), lire rrddata si les pics faussent le verdict
    let mut vms = invites.clone();
    let libre = |g: &Value| if s(g, "status") == "running" { n(g, "maxmem") - n(g, "mem") } else { -1.0 };
    vms.sort_by(|a, b| libre(b).total_cmp(&libre(a)));
    let mut lignes_vm = String::new();
    for g in vms {
        let (actif, mm, m) = (s(g, "status") == "running", n(g, "maxmem"), n(g, "mem"));
        let pm = if mm > 0.0 { m / mm * 100.0 } else { 0.0 };
        let conso = if actif {
            format!("<td>{:.1} ({:.0}%)</td><td>{}</td><td class=o style=--p:{pm:.0}%>{} ({pm:.0}%)</td><td>{}</td>",
                n(g, "cpu") * n(g, "maxcpu"), n(g, "cpu") * 100.0, gib(mm), gib(m), gib((mm - m).max(0.0)))
        } else {
            format!("<td>—</td><td>{}</td><td>—</td><td>—</td>", gib(mm))
        };
        let id = g["vmid"].to_string();
        let nom = format!("{} {}", g["vmid"], esc(s(g, "name")));
        if let Some(&(pic_cpu, pic_mem)) = pics.get(&id).filter(|_| actif) {
            // cible : pic de RAM à ~70 %, pic de vCPU + 25 % ; seulement si le gain est net
            let mut a = vec![];
            let cible = (pic_mem / 0.7 / GIB).ceil().max(1.0);
            if pic_mem / mm * 100.0 < c.sous_util && cible * GIB < mm {
                a.push(format!("RAM {} au plus sur {} → environ {cible} Gio", gib(pic_mem), gib(mm)));
            }
            let vc = (pic_cpu * 1.25).ceil().max(1.0);
            if vc <= n(g, "maxcpu") / 2.0 {
                a.push(format!("vCPU {pic_cpu:.1} au plus sur {} → {vc}", n(g, "maxcpu")));
            }
            if !a.is_empty() {
                conseils.push((2, format!("Réduire {nom} : {}.", a.join(" ; "))));
            }
        } else if s(g, "status") == "stopped" {
            conseils.push((3, format!("{nom} est éteinte mais réserve {} de RAM{} : la supprimer (après sauvegarde) si elle ne sert plus.",
                gib(mm), par_vm.get(&id).map_or(String::new(), |&d| format!(" et {} de disque", gib(d))))));
        }
        let sauv = match sans_job {
            _ if !c.voir("sauvegardes") => "",
            None => "<td>?</td>",
            Some(sj) if sj.contains(&id) => "<td><span class=hs>⚠ aucun job</span></td>",
            _ => "<td>✓ job</td>",
        };
        lignes_vm += &format!(
            "<tr><td>{} {}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>{conso}<td>{}</td><td>{}</td>{sauv}<td>{}</td></tr>",
            g["vmid"], esc(s(g, "name")), if s(g, "type") == "lxc" { "CT" } else { "VM" }, esc(s(g, "node")),
            match s(g, "status") { "running" => "✓ allumée".into(), "stopped" => "éteinte".into(), x => esc(x) }, n(g, "maxcpu"),
            par_vm.get(&id).map_or("—".into(), |&d| gib(d)),
            if n(g, "disk") > 0.0 { gib(n(g, "disk")) } else { "—".into() },
            if actif && pm < c.sous_util { "<span class=sd>▼ surdimensionnée</span>" } else { "" });
    }

    let mut stockages: Vec<&Value> = res.iter().filter(|r| s(r, "type") == "storage").collect();
    stockages.sort_by_key(|r| (s(r, "storage"), s(r, "node")));
    let (mut lignes_s, mut vus, mut disque_tot) = (String::new(), HashSet::new(), [0.0; 2]);
    for st in stockages {
        let Some(&p) = prov.get(&cle(st)) else { continue }; // stockage sans disques de VM/CT
        if !vus.insert(cle(st)) {
            continue;
        }
        let (total, utilise) = (n(st, "maxdisk"), n(st, "disk"));
        if total > 0.0 {
            disque_tot[0] += p;
            disque_tot[1] += total;
        }
        lignes_s += &format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>{}<td>{:+.0} Gio</td><td>{} ({:.0}%)</td></tr>",
            esc(s(st, "storage")), if n(st, "shared") > 0.0 { "partagé".into() } else { esc(s(st, "node")) },
            esc(s(st, "plugintype")), gib(p), gib(total), cellule(p, total, &c.disk), (p - total) / GIB,
            gib(utilise), if total > 0.0 { utilise / total * 100.0 } else { 0.0 });
        let nom = esc(s(st, "storage"));
        if total > 0.0 && utilise / total > 0.85 {
            conseils.push((0, format!("Stockage {nom} rempli à {:.0} % : libérer de la place ou l'agrandir.", utilise / total * 100.0)));
        }
        if rouge(p, total, &c.disk) {
            conseils.push((1, format!("Stockage {nom} : {} provisionnés pour {} ({:.2}×). Possible en thin provisioning, mais il saturera \
                si les disques se remplissent ; utilisé aujourd'hui : {:.0} %.", gib(p), gib(total), p / total, utilise / total * 100.0)));
        }
    }
    let alerte = if illisibles > 0 {
        format!("<p class=hs>⚠ Config illisible pour {illisibles} VM/CT : disque sous-estimé (droit VM.Audit manquant ?).</p>")
    } else { String::new() };

    let (tuile_sauv, sauvegardes, cs) = if c.voir("sauvegardes") { sauvegardes(&invites, sans_job, taches, maintenant) } else { Default::default() };
    conseils.extend(cs);
    conseils.sort_by_key(|(p, _)| *p);
    let liste: String = conseils.iter().map(|(p, t)| format!("<li><span class={}>{}</span> {t}</li>",
        ["hs", "hs", "sd", "doux"][*p], ["⚠", "⚠", "▼", "•"][*p])).collect();
    let [cpu, _, ct, mem, _, mt] = tot;
    let tuiles = tuile("vCPU", ct, cpu, &c.cpu, &format!("{ct} vCPU sur {cpu} threads"))
        + &tuile("RAM", mt, mem, &c.mem, &format!("{} sur {}", gib(mt), gib(mem)))
        + &tuile("Disque", disque_tot[0], disque_tot[1], &c.disk, &format!("{} sur {}", gib(disque_tot[0]), gib(disque_tot[1])))
        + &tuile_sauv;
    let (lcpu, lmem, ldisk, sous) = (legende("vCPU", &c.cpu), legende("RAM", &c.mem), legende("Disque", &c.disk), c.sous_util);
    let th_sauv = if c.voir("sauvegardes") { "<th>Sauvegarde</th>" } else { "" };
    let mut corps = String::new();
    if c.voir("tuiles") { corps += &format!("<div class=tuiles>{tuiles}</div>"); }
    corps += &alerte;
    if c.voir("noeuds") { corps += &format!(r#"
<h2>Nœuds — base</h2><div class=boite><table><tr><th>Nœud</th><th>Statut</th><th>Invités actifs</th><th>Threads</th><th>CPU réel</th>
<th>RAM physique</th><th>RAM utilisée</th></tr>{lignes_base}</table></div>"#); }
    if c.voir("overhead") { corps += &format!(r#"
<h2>Overhead — alloué vs physique</h2>
<p>Ratio = alloué ÷ physique (1× = autant d'alloué que de physique). « actives » = VM/CT allumées, « toutes » = y compris éteintes.
Dépassement = toutes − physique (négatif = marge).</p>{lcpu}{lmem}
<div class=boite><table><tr><th>Nœud</th><th>vCPU actives / toutes sur threads</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement vCPU</th>
<th>RAM actives / toutes sur physique</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement RAM</th></tr>{lignes_over}</table></div>"#); }
    if c.voir("stockage") { corps += &format!(r#"
<h2>Stockage — provisionné vs capacité</h2><p>Disques des VM/CT, templates compris.</p>{ldisk}
<div class=boite><table><tr><th>Stockage</th><th>Nœud</th><th>Type</th><th>Provisionné</th>
<th>Capacité</th><th>Ratio</th><th>Dépassement</th><th>Réellement utilisé</th></tr>{lignes_s}</table></div>"#); }
    if c.voir("vms") { corps += &format!(r#"
<h2>VM/CT — alloué vs consommé</h2>
<p>Triées par RAM inutilisée. Valeurs instantanées. Surdimensionnée = allumée et utilise moins de {sous} % de sa RAM
(RAM d'une VM fiable seulement avec le pilote ballooning). Disque utilisé : connu seulement pour les CT.</p>
<div class=boite><table><tr><th>VM/CT</th><th>Type</th><th>Nœud</th><th>Statut</th><th>vCPU</th><th>CPU utilisé (vCPU)</th>
<th>RAM allouée</th><th>RAM utilisée</th><th>RAM inutilisée</th><th>Disque provisionné</th><th>Disque utilisé</th>{th_sauv}<th></th></tr>{lignes_vm}</table></div>"#); }
    if c.voir("sauvegardes") { corps += &format!("\n<h2>Sauvegardes</h2>{sauvegardes}"); }
    if c.voir("conseils") {
        corps += &if liste.is_empty() { "\n<h2>Conseils</h2><p>✓ Rien à signaler.</p>".to_string() } else { format!("\n<h2>Conseils</h2>\
            <p>Du plus urgent au moins urgent. Réductions calculées sur les pics des 7 derniers jours (RAM visée : pic à 70 %, vCPU : pic + 25 %).</p>\
            <div class=boite><ul class=conseils>{liste}</ul></div>") };
    }
    corps
}

// onglets des clusters ; rien s'il n'y en a qu'un
fn nav(noms: &[String], actif: usize) -> String {
    if noms.len() < 2 {
        return String::new();
    }
    let liens: String = noms.iter().enumerate().map(|(i, nom)| format!("<a href=/{}{}>{}</a>",
        if i > 0 { i.to_string() } else { String::new() }, if i == actif { " aria-current=page" } else { "" }, esc(nom))).collect();
    format!("<nav aria-label=Clusters>{liens}</nav>")
}

fn page(c: &Conf, nav: &str, corps: &str) -> String {
    let sombre = "--fond:#141414;--carte:#1f1f1f;--trait:#303030;--txt:#e6e6e6;--doux:#9a9a9a;--sd:#fbb315";
    // THEME = thème par défaut ; le bouton de la page le remplace (mémorisé dans le navigateur)
    let theme = match c.theme.as_str() { "clair" => "clair", "sombre" => "sombre", _ => "auto" };
    let (titre, css, rafraichir) = (esc(&c.titre), &c.css, c.rafraichir);
    format!(r#"<!DOCTYPE html><html lang="fr"><head><meta charset="utf-8"><noscript><meta http-equiv="refresh" content="{rafraichir}"></noscript>
<meta name="viewport" content="width=device-width,initial-scale=1"><title>{titre} — sur-provisionnement</title>
<script>document.documentElement.dataset.theme=localStorage.theme||"{theme}"</script><style>
:root{{--fond:#f6f6f4;--carte:#fff;--trait:#e7e7e7;--txt:#1d1d1d;--doux:#6b6b6b;--sd:#9a6700}}
@media(prefers-color-scheme:dark){{:root[data-theme=auto]{{{sombre}}}}}:root[data-theme=sombre]{{{sombre}}}
body{{font:14px/1.45 system-ui,sans-serif;margin:0 auto;padding:1.5rem;max-width:90rem;color:var(--txt);background:var(--fond)}}
h1{{font-size:1.4rem;margin:0}}header{{display:flex;align-items:center;gap:1rem;flex-wrap:wrap}}
nav{{display:flex;gap:.3rem;flex-wrap:wrap}}nav a{{color:var(--doux);text-decoration:none;padding:.3rem .8rem;border:1px solid transparent;border-radius:8px}}
nav a[aria-current]{{color:var(--txt);background:var(--carte);border-color:var(--trait)}}
button{{font:inherit;color:var(--txt);background:var(--carte);border:1px solid var(--trait);border-radius:8px;padding:.3rem .8rem;cursor:pointer;margin-left:auto}}h2{{font-size:1.05rem;margin:2rem 0 .5rem}}p,small{{color:var(--doux)}}
.tuiles{{display:grid;grid-template-columns:repeat(auto-fit,minmax(14rem,1fr));gap:1rem;margin-top:1rem}}
.tuile{{background:var(--carte);border:1px solid var(--trait);border-radius:10px;padding:1rem}}
.tuile span{{display:block;color:var(--doux)}}.tuile b{{font-size:2.2rem;font-weight:600}}
.jauge{{height:8px;border-radius:4px;background:var(--trait);margin:.4rem 0}}.jauge i{{display:block;height:100%;border-radius:4px;background:var(--c)}}
.o{{--c:#0aac23}}.w{{--c:#fbb315}}.a{{--c:#dc3c3d}}
.boite{{overflow-x:auto;background:var(--carte);border:1px solid var(--trait);border-radius:10px;margin-bottom:1rem}}
table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid var(--trait);padding:.5rem .7rem;text-align:right;white-space:nowrap}}
td:first-child,th:first-child{{text-align:left}}th{{font-weight:500;color:var(--doux)}}tr:last-child td{{border-bottom:0}}
td[style]{{background-image:linear-gradient(90deg,var(--c) var(--p),transparent 0);background-size:100% 3px;background-repeat:no-repeat;background-position:bottom}}
td.a{{background-color:color-mix(in srgb,#dc3c3d 18%,transparent);font-weight:600}}.t td{{font-weight:600;border-top:2px solid var(--doux)}}.hs{{color:#dc3c3d}}
.sd{{color:var(--sd)}}.doux{{color:var(--doux)}}#vivant{{color:#0aac23}}#vivant.hs{{color:#dc3c3d}}
.legende{{margin:.3rem 0;color:var(--doux)}}.pastille{{display:inline-block;margin-left:.4rem;padding:.05rem .5rem;border-radius:6px;color:var(--txt);
background:color-mix(in srgb,var(--c) 20%,transparent);border-left:3px solid var(--c)}}
.conseils{{margin:0;padding:.6rem 1rem .6rem 1rem;list-style:none}}.conseils li{{padding:.3rem 0;border-bottom:1px solid var(--trait)}}.conseils li:last-child{{border:0}}
{css}</style></head><body>
<header><h1>{titre} — sur-provisionnement</h1>{nav}<button id=theme type=button aria-label="Changer de thème"></button></header>
<p>VM/CT allumées et éteintes, hors templates. <span id=vivant>● en direct</span></p>
<main id=contenu>{corps}</main>
<script>
const r=document.documentElement,b=document.getElementById("theme"),nom={{auto:"Thème : auto",clair:"Thème : clair",sombre:"Thème : sombre"}};
const maj=()=>b.textContent=nom[r.dataset.theme]||nom.auto;
b.onclick=()=>{{r.dataset.theme=localStorage.theme={{auto:"clair",clair:"sombre"}}[r.dataset.theme]||"auto";maj()}};maj();
// en direct : recharge seulement le contenu (pas de clignotement, garde le défilement), une requête à la fois
const v=document.getElementById("vivant");let t=Date.now(),ok=true;
const tic=()=>{{v.className=ok?"":"hs";v.textContent=ok?`● en direct · mis à jour il y a ${{Math.round((Date.now()-t)/1000)}} s`:"⚠ panel injoignable, nouvel essai…"}};
async function suivre(){{try{{const p=new DOMParser().parseFromString(await (await fetch(location.pathname,{{cache:"no-store"}})).text(),"text/html");
document.getElementById("contenu").replaceWith(p.getElementById("contenu"));t=Date.now();ok=true}}catch(e){{ok=false}}tic();setTimeout(suivre,{rafraichir}000)}}
setTimeout(suivre,{rafraichir}000);setInterval(tic,1000);tic();
</script>
</body></html>"#)
}

type Api = Box<dyn Fn(&str) -> Result<Value, String>>;

// seules les ressources (CPU/RAM en direct) sont relues à chaque mise à jour ; configs et sauvegardes changent rarement
fn avec_cache(api: impl Fn(&str) -> Result<Value, String>, duree: Duration) -> impl Fn(&str) -> Result<Value, String> {
    let cache: RefCell<HashMap<String, (Instant, Value)>> = RefCell::default();
    move |chemin| {
        if chemin == "/cluster/resources" {
            return api(chemin);
        }
        if let Some((t, v)) = cache.borrow().get(chemin) {
            if t.elapsed() < duree {
                return Ok(v.clone());
            }
        }
        let v = api(chemin)?;
        cache.borrow_mut().insert(chemin.to_string(), (Instant::now(), v.clone()));
        Ok(v)
    }
}

fn client(p: Pve, cache: Duration) -> (String, Api) {
    let mut tls = TlsConfig::builder();
    if let Some(pem) = &p.ca {
        let ca = Certificate::from_pem(pem.as_bytes()).unwrap_or_else(|e| panic!("{} : CA invalide (PEM attendu) : {e}", p.nom));
        tls = tls.root_certs(RootCerts::new_with_certs(&[ca]));
    }
    if p.insecure {
        tls = tls.disable_verification(true);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls.build()).timeout_global(Some(Duration::from_secs(15))).build().into();
    let (host, auth) = (p.host, format!("PVEAPIToken={}", p.token));
    (p.nom, Box::new(avec_cache(move |chemin: &str| {
        let mut r = agent.get(&format!("https://{host}/api2/json{chemin}"))
            .header("Authorization", &auth).call().map_err(|e| e.to_string())?;
        let v: Value = r.body_mut().read_json().map_err(|e| e.to_string())?;
        Ok(v["data"].clone())
    }, cache)))
}

// "GET /2 HTTP/1.1…" → Some(2) ; "/" → premier cluster ; hors liste → None
fn route(req: &[u8], nb: usize) -> Option<usize> {
    let chemin = std::str::from_utf8(req).ok()?.strip_prefix("GET /")?.split(' ').next()?;
    if chemin.is_empty() { Some(0) } else { chemin.parse().ok().filter(|&i| i < nb) }
}

// PID 1 d'un conteneur : sans gestionnaire, SIGTERM est ignoré et l'arrêt attend le SIGKILL
extern "C" {
    fn signal(signum: i32, gestionnaire: extern "C" fn(i32)) -> usize;
    fn _exit(code: i32) -> !;
}
extern "C" fn arreter(_: i32) {
    unsafe { _exit(0) } // rien à enregistrer : le panel ne garde aucune donnée
}

fn main() {
    // variable vide = non définie (pratique dans un fichier .env)
    let var = |k: &str| env::var(k).ok().filter(|v| !v.is_empty());
    let adresse = var("ECOUTE").unwrap_or("127.0.0.1:8080".into());
    // HEALTHCHECK (l'image n'a ni curl ni shell) : vivant = le port accepte une connexion,
    // sans dépendre de Proxmox, pour ne pas redémarrer le conteneur quand un cluster est en panne
    if env::args().nth(1).as_deref() == Some("--sante") {
        let cible = adresse.replace("0.0.0.0", "127.0.0.1");
        let ok = cible.to_socket_addrs().ok().and_then(|mut a| a.next())
            .is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok());
        std::process::exit(if ok { 0 } else { 1 });
    }
    unsafe {
        signal(15, arreter); // SIGTERM
        signal(2, arreter); // SIGINT (Ctrl+C)
    }
    let pves = lire_pve(var);
    if pves.is_empty() {
        eprintln!("{USAGE}");
        std::process::exit(1);
    }
    let conf = Conf::lire(var);
    let (noms, apis): (Vec<String>, Vec<Api>) = pves.into_iter().map(|p| client(p, Duration::from_secs(conf.cache))).unzip();
    // local par défaut hors Docker : la page montre l'inventaire sans mot de passe
    let ecoute = TcpListener::bind(&adresse).unwrap_or_else(|e| panic!("écoute sur {adresse} : {e}"));
    println!("Panel sur http://{adresse} ({})", noms.join(", "));
    for mut c in ecoute.incoming().flatten() {
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        // shortcut: lit seulement le début de la requête, suffit pour un GET de navigateur
        let mut buf = [0u8; 1024];
        let lu = c.read(&mut buf).unwrap_or(0);
        let (code, corps) = match route(&buf[..lu], apis.len()) {
            None => ("404 Not Found", String::new()),
            Some(i) => match collecter(&*apis[i], &conf) {
                Ok(corps) => ("200 OK", page(&conf, &nav(&noms, i), &corps)),
                Err(e) => ("502 Bad Gateway", page(&conf, &nav(&noms, i),
                    &format!("<p class=hs>⚠ API Proxmox injoignable ({}) :</p><pre>{}</pre>", esc(&noms[i]), esc(&e)))),
            },
        };
        let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{corps}", corps.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ratios() {
        let g = GIB;
        let res = json!([
            {"type":"node","node":"pve1","status":"online","maxcpu":8,"maxmem":32.0*g,"cpu":0.2,"mem":10.0*g},
            {"type":"node","node":"pve2","status":"online","maxcpu":8,"maxmem":32.0*g},
            {"type":"qemu","vmid":100,"name":"web","node":"pve1","status":"running","maxcpu":16,"maxmem":24.0*g,"mem":6.0*g,"cpu":0.25},
            {"type":"lxc","vmid":101,"name":"db","node":"pve1","status":"stopped","maxcpu":24,"maxmem":16.0*g},
            {"type":"qemu","vmid":102,"node":"pve1","status":"stopped","maxcpu":99,"maxmem":99.0*g,"template":1},
            {"type":"storage","id":"storage/pve1/local-lvm","storage":"local-lvm","node":"pve1","status":"available","maxdisk":100.0*g,"disk":30.0*g},
            {"type":"storage","id":"storage/pve1/nfs","storage":"nfs","node":"pve1","shared":1,"status":"available","maxdisk":100.0*g},
            {"type":"storage","id":"storage/pve2/nfs","storage":"nfs","node":"pve2","shared":1,"status":"available","maxdisk":100.0*g}
        ]);
        let appels = std::cell::RefCell::new(vec![]);
        let api = |c: &str| -> Result<Value, String> {
            appels.borrow_mut().push(c.to_string());
            Ok(match c {
                "/cluster/resources" => res.clone(),
                "/nodes/pve1/qemu/100/config" => json!({"scsi0":"local-lvm:vm-100-disk-0,size=100G","virtio1":"local-lvm:vm-100-disk-1,iothread=1,size=20G",
                    "ide2":"local:iso/debian.iso,media=cdrom,size=600M","net0":"virtio=AA:BB,bridge=vmbr0","cores":16}),
                "/nodes/pve1/lxc/101/config" => json!({"rootfs":"nfs:101/vm-101-disk-0.raw,size=10G","mp0":"/srv/data,mp=/data"}),
                "/nodes/pve1/qemu/102/config" => json!({"scsi0":"nfs:base-102-disk-0,size=10240M"}), // template : compte pour le disque
                "/nodes/pve1/qemu/100/rrddata?timeframe=week&cf=MAX" => json!([{"cpu":0.1,"mem":4.0*g},{"cpu":0.3,"mem":9.0*g},{}]),
                "/cluster/backup-info/not-backed-up" => json!([{"vmid":101,"type":"lxc","name":"db"},{"vmid":102,"type":"qemu"}]),
                "/cluster/tasks" => json!([
                    {"type":"vzdump","node":"pve1","starttime":1000,"endtime":1600,"status":"OK"},
                    {"type":"vzdump","node":"pve1","starttime":500,"endtime":600,"status":"job errors"}, // plus ancienne : masquée
                    {"type":"vzdump","node":"pve2","starttime":2000,"endtime":2060,"status":"job errors"},
                    {"type":"qmstart","node":"pve1","starttime":3000,"status":"OK"}]),
                _ => return Err(format!("appel inattendu {c}")),
            })
        };
        let defaut = Conf::lire(|_| None);
        let page = page(&defaut, &nav(&["pve1".into(), "labo".into()], 0), &collecter(&api, &defaut).unwrap());
        if let Ok(f) = env::var("APERCU") { std::fs::write(f, &page).unwrap(); }
        assert!(page.contains("<a href=/ aria-current=page>pve1</a><a href=/1>labo</a>"));
        assert_eq!(appels.borrow().len(), 7); // resources + 3 configs + 2 sauvegardes + historique de la VM allumée
        assert!(page.contains("16 / 40 sur 8"));
        for r in ["2.00×", "5.00×", "0.75×", "1.25×", "1.20×", "0.20×"] { assert!(page.contains(r), "{r}"); }
        // dépassements : pve1, puis la ligne Cluster (pve2 vide ajoute 8 threads et 32 Gio), puis le stockage
        for d in ["<td>+32</td>", "<td>+8 Gio</td>", "16 / 40 sur 16", "2.50×", "<td>+24</td>", "<td>-24 Gio</td>", "<td>+20 Gio</td>", "<td>-80 Gio</td>", "0 / 0 sur 8"] {
            assert!(page.contains(d), "{d}");
        }
        assert_eq!(page.matches("<td class=a").count(), 3); // CPU toutes 5×, RAM toutes 1.25×, local-lvm 1.2×
        assert!(page.contains("140 Gio sur 200 Gio"), "tuile disque");
        assert!(!page.contains("-0"), "pas de -0");
        assert_eq!(page.matches("<td>nfs</td>").count(), 1);
        assert!(!page.contains("illisible"));
        // ligne VM : 4 vCPU utilisés sur 16, 6/24 Gio (25 %) → surdimensionnée, disque 120 Gio (cdrom ignoré)
        for d in ["<td>100 web</td>", "<td>4.0 (25%)</td>", "6 Gio (25%)", "<td>18 Gio</td>", "<td>120 Gio</td>", "<td>101 db</td><td>CT</td>"] {
            assert!(page.contains(d), "{d}");
        }
        assert_eq!(page.matches("▼ surdimensionnée").count(), 1);
        assert!(page.find("100 web").unwrap() < page.find("101 db").unwrap(), "éteintes en dernier");
        assert!(!page.contains("102"), "template absent de la liste");
        assert!(page.contains("1 VM/CT dans aucun job de sauvegarde : 101 db"));
        assert_eq!(page.matches("⚠ aucun job</span>").count(), 1);
        assert_eq!(page.matches("✓ OK").count(), 1);
        assert_eq!(page.matches("⚠ job errors").count(), 1, "seule la dernière tâche de chaque nœud");
        assert!(page.contains("<td>10 min</td>") && page.contains("<td>1 min</td>"));
        assert!(page.contains("localStorage.theme||\"auto\"") && page.contains("content=\"10\"") && page.contains("<main id=contenu>"));
        assert!(page.contains("<b>1/2</b>") && page.contains("⚠ 1 sans job"), "tuile sauvegardes : 101 db sans job");
        // paliers par défaut CPU 2,3,4 : 2× vert, 2.5× (Cluster toutes) 1er palier intermédiaire, 5× rouge
        assert!(page.contains("<td class=o style=\"--p:50%;\">2.00×") && page.contains("<td class=w style=\"--p:62%;--c:hsl(50 95% 45%)\">2.50×"));
        assert!(page.contains("palier 1/3 : entre 2× et 3×"), "tuile vCPU 2.5×");
        // conseils, du plus urgent au moins urgent
        let conseils: Vec<&str> = page.split("<li>").skip(1).collect();
        assert_eq!(conseils.len(), 7);
        for (i, debut) in ["<span class=hs>⚠</span> Dernière sauvegarde en erreur sur pve2", "<span class=hs>⚠</span> Nœud pve1 : 40 Gio",
            "<span class=hs>⚠</span> Nœud pve1 : 40 vCPU", "<span class=hs>⚠</span> Stockage local-lvm : 120 Gio",
            "<span class=hs>⚠</span> Ajouter à un job de sauvegarde (Datacenter → Sauvegarde) : 101 db.",
            "<span class=sd>▼</span> Réduire 100 web : RAM 9 Gio au plus sur 24 Gio → environ 13 Gio ; vCPU 4.8 au plus sur 16 → 6.",
            "<span class=doux>•</span> 101 db est éteinte mais réserve 16 Gio de RAM et 10 Gio de disque"].iter().enumerate() {
            assert!(conseils[i].starts_with(debut), "{i} : {}", conseils[i]);
        }

        // un seul nœud : pas de ligne Cluster en doublon
        let seul: Vec<Value> = res.as_array().unwrap().iter().filter(|r| r["node"] != "pve2").cloned().collect();
        assert!(!rendre(&seul, &HashMap::new(), &HashMap::new(), &HashMap::new(), 0, None, &Value::Null, 0.0, &defaut).contains("Cluster"));

        let refus = |c: &str| if c == "/cluster/resources" { Ok(res.clone()) } else { Err("403".to_string()) };
        let page = collecter(&refus, &defaut).unwrap();
        assert!(page.contains("Config illisible pour 3 VM/CT") && page.contains("Sauvegardes illisibles"));

        let perso = Conf::lire(|k| match k { "TITRE" => Some("Labo <1>".into()), "THEME" => Some("sombre".into()),
            "SEUIL_CPU" => Some("6".into()), "RAFRAICHIR" => Some("30".into()), _ => None });
        let page = super::page(&perso, "", &collecter(&api, &perso).unwrap());
        assert!(page.contains("<h1>Labo &lt;1&gt; — sur-provisionnement") && page.contains("content=\"30\""));
        assert!(page.contains("localStorage.theme||\"sombre\""), "thème sombre par défaut");
        assert!(page.contains("&gt; 6×</span>") && page.matches("<td class=a").count() == 2, "5× passe sous le seuil 6×");

        // MASQUER : sections absentes et appels API économisés
        appels.borrow_mut().clear();
        let peu = Conf::lire(|k| (k == "MASQUER").then(|| " tuiles,stockage, vms,sauvegardes,conseils".into()));
        let corps = collecter(&api, &peu).unwrap();
        assert_eq!(*appels.borrow(), ["/cluster/resources"]);
        assert!(corps.contains("Nœuds — base") && corps.contains("Overhead"));
        for absent in ["tuile", "Stockage", "VM/CT —", "Sauvegarde", "Conseils"] { assert!(!corps.contains(absent), "{absent}"); }
        let sans_sauv = Conf::lire(|k| (k == "MASQUER").then(|| "sauvegardes".into()));
        let corps = collecter(&api, &sans_sauv).unwrap();
        assert!(corps.contains("VM/CT —") && !corps.contains("Sauvegarde") && !corps.contains("job"));
    }

    #[test]
    fn cache() {
        let nb = std::cell::Cell::new(0);
        let api = avec_cache(|_: &str| { nb.set(nb.get() + 1); Ok(Value::Null) }, Duration::from_secs(60));
        for c in ["/cluster/resources", "/cluster/resources", "/nodes/a/qemu/1/config", "/nodes/a/qemu/1/config"] { api(c).unwrap(); }
        assert_eq!(nb.get(), 3, "ressources relues à chaque fois, config une seule fois");
        let sans = avec_cache(|_: &str| Err::<Value, _>("403".to_string()), Duration::from_secs(60));
        assert!(sans("/x").is_err() && sans("/x").is_err(), "erreurs jamais mises en cache");
        let p = Conf::lire(|k| (k == "SEUIL_CPU").then(|| "1, 1.2, 2, 3, 4".into())).cpu;
        assert_eq!(p, [1.0, 1.2, 2.0, 3.0, 4.0]);
        assert_eq!((0..=5).map(|k| teinte(k, 5).0).collect::<String>(), "owwwwa");
        assert!(std::panic::catch_unwind(|| Conf::lire(|k| (k == "SEUIL_MEM").then(|| "1,0.8".into()))).is_err(), "paliers décroissants");
    }

    #[test]
    fn clusters() {
        let fichier_ca = env::temp_dir().join("proxmox-panel-test-ca.pem");
        std::fs::write(&fichier_ca, "-----BEGIN CERTIFICATE-----\nA\n").unwrap();
        let chemin = fichier_ca.to_str().unwrap();
        let env = HashMap::from([("PVE_HOST", "a.lan:8006"), ("PVE_TOKEN", "t0"), ("PVE2_HOST", "b.lan"), ("PVE2_TOKEN", "t2"),
            ("PVE2_NOM", "Labo"), ("PVE2_CA_PEM", "-----BEGIN CERTIFICATE-----\\nB\\n"), ("PVE2_INSECURE", "1"),
            ("PVE3_HOST", "c"), ("PVE3_TOKEN", "t3"), ("PVE3_CA_FILE", chemin)]);
        let p = lire_pve(|k| env.get(k).map(|v| v.to_string()));
        assert_eq!(p[1].ca.as_deref(), Some("-----BEGIN CERTIFICATE-----\nB\n"), "\\n littéraux convertis");
        assert_eq!(p[2].ca.as_deref(), Some("-----BEGIN CERTIFICATE-----\nA\n"), "CA lu depuis le fichier");
        let deux = |k: &str| match k { "PVE_HOST" | "PVE_TOKEN" | "PVE_CA_PEM" => Some("x".into()), "PVE_CA_FILE" => Some(chemin.into()), _ => None };
        assert!(std::panic::catch_unwind(|| lire_pve(deux)).is_err(), "chemin et contenu à la fois");
        assert!(std::panic::catch_unwind(|| lire_pve(|k| matches!(k, "PVE_HOST" | "PVE_TOKEN" | "PVE_CA").then(|| "x".into()))).is_err(), "ancien PVE_CA refusé");
        let p: Vec<Pve> = p.into_iter().take(2).collect();
        assert_eq!(p.iter().map(|p| (p.nom.as_str(), p.host.as_str(), p.token.as_str())).collect::<Vec<_>>(),
            [("a.lan", "a.lan:8006", "t0"), ("Labo", "b.lan", "t2")]);
        assert!(p[0].ca.is_none() && !p[0].insecure && p[1].insecure);
        assert!(std::panic::catch_unwind(|| lire_pve(|k| (k == "PVE3_HOST").then(|| "c".into()))).is_err(), "token manquant");
        assert!(std::panic::catch_unwind(|| Conf::lire(|k| (k == "MASQUER").then(|| "vm".into()))).is_err(), "section inconnue");
        assert_eq!([b"GET / HTTP/1.1".as_slice(), b"GET /1 HTTP/1.1", b"GET /2 HTTP/1.1", b"GET /favicon.ico HTTP/1.1", b"POST / "]
            .map(|r| route(r, 2)), [Some(0), Some(1), None, None, None]);
    }

    #[test]
    fn disques() {
        assert_eq!(disque("efidisk0", "local-lvm:vm-1-disk-0,efitype=4m,size=4M"), Some(("local-lvm", 4194304.0)));
        assert_eq!(disque("tpmstate0", "local:1/vm-1-disk-2.raw,size=4194304,version=v2.0"), Some(("local", 4194304.0)));
        assert_eq!(disque("sata1", "none,media=cdrom"), None);
        assert_eq!(disque("unused0", "local-lvm:vm-1-disk-3"), None);
        assert_eq!(disque("scsihw", "virtio-scsi-pci"), None);
        assert_eq!([il_y_a(59.0), il_y_a(7200.0), il_y_a(3.0 * 86400.0)], ["il y a 0 min", "il y a 2 h", "il y a 3 j"]);
    }
}
