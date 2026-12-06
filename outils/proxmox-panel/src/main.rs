//! Panel Proxmox en lecture seule : vCPU, RAM et disque alloués vs physique (sur-provisionnement).
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::{env, net::TcpListener, time::Duration};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const USAGE: &str = "\
  PVE_HOST=pve.lan:8006 PVE_TOKEN='panel@pve!lecture=<uuid>' PVE_CA=pve-root-ca.pem proxmox-panel
  puis ouvrir http://127.0.0.1:8080   (PORT=... pour changer)
Token en lecture seule, droits minimaux (en root sur un nœud) :
  pveum role add PanelLecture --privs \"Sys.Audit VM.Audit Datastore.Audit\"
  pveum user add panel@pve          # sans mot de passe : ne peut pas se connecter
  for p in /nodes /vms /storage; do pveum acl modify $p --users panel@pve --roles PanelLecture; done
  pveum user token add panel@pve lecture --privsep 0
PVE_CA : copie de /etc/pve/pve-root-ca.pem. PVE_INSECURE=1 coupe la vérification TLS (déconseillé).";
// ratio alloué/physique au-delà duquel la case passe en rouge (orange dès 80 %)
const SEUIL_CPU: f64 = 4.0;
const SEUIL_MEM: f64 = 1.0;
const SEUIL_DISK: f64 = 1.0;
const GIB: f64 = 1073741824.0;
// VM allumée utilisant moins de ce % de sa RAM : marquée surdimensionnée
const SOUS_UTIL: f64 = 50.0;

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
fn etat(r: f64, seuil: f64) -> &'static str {
    if r > seuil { "a" } else if r > 0.8 * seuil { "w" } else { "o" }
}
fn cellule(alloue: f64, phys: f64, seuil: f64) -> String {
    if phys == 0.0 {
        return "<td>?</td>".into();
    }
    let r = alloue / phys;
    format!("<td class={} style=--p:{:.0}%>{}{r:.2}×</td>", etat(r, seuil), (r / seuil * 100.0).min(100.0), if r > seuil { "⚠ " } else { "" })
}
fn tuile(titre: &str, alloue: f64, phys: f64, seuil: f64, detail: &str) -> String {
    if phys == 0.0 {
        return format!("<div class=tuile><span>{titre}</span><b>?</b></div>");
    }
    let r = alloue / phys;
    let e = etat(r, seuil);
    let lib = match e { "a" => "⚠ au-dessus du seuil", "w" => "proche du seuil", _ => "✓ sous le seuil" };
    format!("<div class=tuile><span>{titre}</span><b>{r:.2}×</b><div class=jauge><i class={e} style=width:{:.0}%></i></div>\
             <small>{detail}<br>{lib} ({seuil}×)</small></div>", (r / seuil * 100.0).min(100.0))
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
fn collecter(api: &dyn Fn(&str) -> Result<Value, String>) -> Result<String, String> {
    let res = api("/cluster/resources")?;
    let res = res.as_array().ok_or("réponse inattendue")?;
    let (mut prov, mut par_vm, mut illisibles) = (HashMap::new(), HashMap::new(), 0);
    // templates inclus : leurs disques occupent le stockage
    for g in res.iter().filter(|g| matches!(s(g, "type"), "qemu" | "lxc")) {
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
    Ok(rendre(res, &prov, &par_vm, illisibles))
}

// v = [threads, vCPU actives, vCPU toutes, RAM physique, RAM actives, RAM toutes]
fn ligne_over(nom: &str, v: [f64; 6], classe: &str) -> String {
    let [cpu, cr, ct, mem, mr, mt] = v;
    format!(
        "<tr{classe}><td>{nom}</td><td>{cr} / {ct} sur {cpu}</td>{}{}<td>{:+}</td>\
         <td>{} / {} sur {}</td>{}{}<td>{:+.0} Gio</td></tr>",
        cellule(cr, cpu, SEUIL_CPU), cellule(ct, cpu, SEUIL_CPU), ct - cpu,
        gib(mr), gib(mt), gib(mem), cellule(mr, mem, SEUIL_MEM), cellule(mt, mem, SEUIL_MEM), (mt - mem) / GIB)
}

fn rendre(res: &[Value], prov: &HashMap<String, f64>, par_vm: &HashMap<String, f64>, illisibles: usize) -> String {
    let invites: Vec<&Value> = res.iter()
        .filter(|g| matches!(s(g, "type"), "qemu" | "lxc") && n(g, "template") == 0.0).collect();
    let mut noeuds: Vec<&Value> = res.iter().filter(|r| s(r, "type") == "node").collect();
    noeuds.sort_by_key(|r| s(r, "node"));
    let (mut lignes_base, mut lignes_over, mut tot) = (String::new(), String::new(), [0.0; 6]);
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
        lignes_over += &ligne_over(&esc(s(nd, "node")), v, "");
        tot.iter_mut().zip(v).for_each(|(t, x)| *t += x);
    }
    if plusieurs {
        lignes_over += &ligne_over("Cluster", tot, " class=t");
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
        lignes_vm += &format!(
            "<tr><td>{} {}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>{conso}<td>{}</td><td>{}</td><td>{}</td></tr>",
            g["vmid"], esc(s(g, "name")), if s(g, "type") == "lxc" { "CT" } else { "VM" }, esc(s(g, "node")),
            match s(g, "status") { "running" => "✓ allumée".into(), "stopped" => "éteinte".into(), x => esc(x) }, n(g, "maxcpu"),
            par_vm.get(&g["vmid"].to_string()).map_or("—".into(), |&d| gib(d)),
            if n(g, "disk") > 0.0 { gib(n(g, "disk")) } else { "—".into() },
            if actif && pm < SOUS_UTIL { "<span class=sd>▼ surdimensionnée</span>" } else { "" });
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
            esc(s(st, "plugintype")), gib(p), gib(total), cellule(p, total, SEUIL_DISK), (p - total) / GIB,
            gib(utilise), if total > 0.0 { utilise / total * 100.0 } else { 0.0 });
    }
    let [cpu, _, ct, mem, _, mt] = tot;
    let tuiles = tuile("vCPU", ct, cpu, SEUIL_CPU, &format!("{ct} vCPU sur {cpu} threads"))
        + &tuile("RAM", mt, mem, SEUIL_MEM, &format!("{} sur {}", gib(mt), gib(mem)))
        + &tuile("Disque", disque_tot[0], disque_tot[1], SEUIL_DISK, &format!("{} sur {}", gib(disque_tot[0]), gib(disque_tot[1])));
    let alerte = if illisibles > 0 {
        format!("<p class=hs>⚠ Config illisible pour {illisibles} VM/CT : disque sous-estimé (droit VM.Audit manquant ?).</p>")
    } else { String::new() };

    format!(r#"<!DOCTYPE html><html lang="fr"><head><meta charset="utf-8"><meta http-equiv="refresh" content="60">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Proxmox — sur-provisionnement</title><style>
:root{{--fond:#f6f6f4;--carte:#fff;--trait:#e7e7e7;--txt:#1d1d1d;--doux:#6b6b6b}}
@media(prefers-color-scheme:dark){{:root{{--fond:#141414;--carte:#1f1f1f;--trait:#303030;--txt:#e6e6e6;--doux:#9a9a9a}}}}
body{{font:14px/1.45 system-ui,sans-serif;margin:0 auto;padding:1.5rem;max-width:90rem;color:var(--txt);background:var(--fond)}}
h1{{font-size:1.4rem;margin:0}}h2{{font-size:1.05rem;margin:2rem 0 .5rem}}p,small{{color:var(--doux)}}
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
.sd{{color:#9a6700}}@media(prefers-color-scheme:dark){{.sd{{color:#fbb315}}}}
</style></head><body>
<h1>Proxmox — sur-provisionnement</h1><p>Total cluster, VM/CT allumées et éteintes (hors templates). Rafraîchi chaque minute.</p>
<div class=tuiles>{tuiles}</div>{alerte}
<h2>Nœuds — base</h2><div class=boite><table><tr><th>Nœud</th><th>Statut</th><th>Invités actifs</th><th>Threads</th><th>CPU réel</th>
<th>RAM physique</th><th>RAM utilisée</th></tr>{lignes_base}</table></div>
<h2>Overhead — alloué vs physique</h2>
<p>« actives » = VM/CT allumées, « toutes » = y compris éteintes. Dépassement = toutes − physique (négatif = marge).
Seuils : CPU {SEUIL_CPU}×, RAM {SEUIL_MEM}×, disque {SEUIL_DISK}× ; orange dès 80 % du seuil.</p>
<div class=boite><table><tr><th>Nœud</th><th>vCPU actives / toutes sur threads</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement vCPU</th>
<th>RAM actives / toutes sur physique</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement RAM</th></tr>{lignes_over}</table></div>
<div class=boite><table><tr><th>Stockage (disques VM/CT)</th><th>Nœud</th><th>Type</th><th>Provisionné</th>
<th>Capacité</th><th>Ratio</th><th>Dépassement</th><th>Réellement utilisé</th></tr>{lignes_s}</table></div>
<h2>VM/CT — alloué vs consommé</h2>
<p>Triées par RAM inutilisée. Valeurs instantanées. Surdimensionnée = allumée et utilise moins de {SOUS_UTIL} % de sa RAM
(RAM d'une VM fiable seulement avec le pilote ballooning). Disque utilisé : connu seulement pour les CT.</p>
<div class=boite><table><tr><th>VM/CT</th><th>Type</th><th>Nœud</th><th>Statut</th><th>vCPU</th><th>CPU utilisé (vCPU)</th>
<th>RAM allouée</th><th>RAM utilisée</th><th>RAM inutilisée</th><th>Disque provisionné</th><th>Disque utilisé</th><th></th></tr>{lignes_vm}</table></div>
</body></html>"#)
}

fn main() {
    let (Ok(host), Ok(token)) = (env::var("PVE_HOST"), env::var("PVE_TOKEN")) else {
        eprintln!("{USAGE}");
        std::process::exit(1);
    };
    let mut tls = TlsConfig::builder();
    if let Ok(chemin) = env::var("PVE_CA") {
        let pem = std::fs::read(&chemin).expect("PVE_CA illisible");
        tls = tls.root_certs(RootCerts::new_with_certs(&[Certificate::from_pem(&pem).expect("PVE_CA invalide")]));
    }
    if env::var("PVE_INSECURE").as_deref() == Ok("1") {
        tls = tls.disable_verification(true);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls.build()).timeout_global(Some(Duration::from_secs(15))).build().into();
    let api = |chemin: &str| -> Result<Value, String> {
        let mut r = agent.get(&format!("https://{host}/api2/json{chemin}"))
            .header("Authorization", &format!("PVEAPIToken={token}")).call().map_err(|e| e.to_string())?;
        let v: Value = r.body_mut().read_json().map_err(|e| e.to_string())?;
        Ok(v["data"].clone())
    };

    let port = env::var("PORT").unwrap_or("8080".into());
    // écoute en local seulement : la page montre l'inventaire
    let ecoute = TcpListener::bind(format!("127.0.0.1:{port}")).expect("port indisponible");
    println!("Panel sur http://127.0.0.1:{port}");
    for mut c in ecoute.incoming().flatten() {
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        // shortcut: lit seulement le début de la requête, suffit pour un GET de navigateur
        let mut buf = [0u8; 1024];
        let lu = c.read(&mut buf).unwrap_or(0);
        let (code, corps) = if !buf[..lu].starts_with(b"GET / ") {
            ("404 Not Found", String::new())
        } else {
            match collecter(&api) {
                Ok(page) => ("200 OK", page),
                Err(e) => ("502 Bad Gateway", format!("<!DOCTYPE html><meta charset=utf-8><h1>Erreur API Proxmox</h1><pre>{}</pre>", esc(&e))),
            }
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
                _ => return Err(format!("appel inattendu {c}")),
            })
        };
        let page = collecter(&api).unwrap();
        if let Ok(f) = env::var("APERCU") { std::fs::write(f, &page).unwrap(); }
        assert_eq!(appels.borrow().len(), 4); // resources + 3 configs
        assert!(page.contains("16 / 40 sur 8"));
        for r in ["2.00×", "5.00×", "0.75×", "1.25×", "1.20×", "0.20×"] { assert!(page.contains(r), "{r}"); }
        // dépassements : pve1, puis la ligne Cluster (pve2 vide ajoute 8 threads et 32 Gio), puis le stockage
        for d in ["<td>+32</td>", "<td>+8 Gio</td>", "16 / 40 sur 16", "2.50×", "<td>+24</td>", "<td>-24 Gio</td>", "<td>+20 Gio</td>", "<td>-80 Gio</td>", "0 / 0 sur 8"] {
            assert!(page.contains(d), "{d}");
        }
        assert_eq!(page.matches(" class=a").count(), 3); // CPU toutes 5×, RAM toutes 1.25×, local-lvm 1.2×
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

        // un seul nœud : pas de ligne Cluster en doublon
        let seul: Vec<Value> = res.as_array().unwrap().iter().filter(|r| r["node"] != "pve2").cloned().collect();
        assert!(!rendre(&seul, &HashMap::new(), &HashMap::new(), 0).contains("Cluster"));

        let refus = |c: &str| if c == "/cluster/resources" { Ok(res.clone()) } else { Err("403".to_string()) };
        assert!(collecter(&refus).unwrap().contains("Config illisible pour 3 VM/CT"));
    }

    #[test]
    fn disques() {
        assert_eq!(disque("efidisk0", "local-lvm:vm-1-disk-0,efitype=4m,size=4M"), Some(("local-lvm", 4194304.0)));
        assert_eq!(disque("tpmstate0", "local:1/vm-1-disk-2.raw,size=4194304,version=v2.0"), Some(("local", 4194304.0)));
        assert_eq!(disque("sata1", "none,media=cdrom"), None);
        assert_eq!(disque("unused0", "local-lvm:vm-1-disk-3"), None);
        assert_eq!(disque("scsihw", "virtio-scsi-pci"), None);
    }
}
