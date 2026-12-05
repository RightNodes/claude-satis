//! Panel Proxmox en lecture seule : vCPU, RAM et disque alloués vs physique (sur-provisionnement).
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::{env, net::TcpListener, time::Duration};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const USAGE: &str = "\
  PVE_HOST=pve.lan:8006 PVE_TOKEN='lecteur@pve!panel=<uuid>' PVE_CA=pve-root-ca.pem proxmox-panel
  puis ouvrir http://127.0.0.1:8080   (PORT=... pour changer)
Token : rôle PVEAuditor sur « / » (lecture seule).
PVE_CA : copie de /etc/pve/pve-root-ca.pem. PVE_INSECURE=1 coupe la vérification TLS (déconseillé).";
// ratio alloué/physique au-delà duquel la case passe en rouge
const SEUIL_CPU: f64 = 4.0;
const SEUIL_MEM: f64 = 1.0;
const SEUIL_DISK: f64 = 1.0;
const GIB: f64 = 1073741824.0;

type Contenus = HashMap<String, Option<Vec<Value>>>;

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
fn cellule(alloue: f64, phys: f64, seuil: f64) -> String {
    if phys == 0.0 {
        return "<td>?</td>".into();
    }
    let r = alloue / phys;
    format!("<td{}>{r:.2}×</td>", if r > seuil { " class=a" } else { "" })
}
// un stockage partagé n'est compté qu'une fois
fn cle(st: &Value) -> String {
    if n(st, "shared") > 0.0 { s(st, "storage") } else { s(st, "id") }.to_string()
}
fn somme(gs: &[&Value], k: &str, actifs: bool) -> f64 {
    gs.iter().filter(|g| !actifs || s(g, "status") == "running").map(|g| n(g, k)).fold(0.0, |a, x| a + x) // sum() d'une liste vide donne -0
}

fn collecter(api: &dyn Fn(&str) -> Result<Value, String>) -> Result<String, String> {
    let res = api("/cluster/resources")?;
    let res = res.as_array().ok_or("réponse inattendue")?;
    let mut contenus = Contenus::new();
    for st in res.iter().filter(|r| s(r, "type") == "storage" && s(r, "status") == "available") {
        contenus.entry(cle(st)).or_insert_with(|| {
            // illisible : affiché « ? » plutôt que de casser la page
            api(&format!("/nodes/{}/storage/{}/content", s(st, "node"), s(st, "storage")))
                .ok().and_then(|v| v.as_array().cloned())
        });
    }
    Ok(rendre(res, &contenus))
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

fn rendre(res: &[Value], contenus: &Contenus) -> String {
    let invites: Vec<&Value> = res.iter()
        .filter(|g| matches!(s(g, "type"), "qemu" | "lxc") && n(g, "template") == 0.0).collect();
    let mut noeuds: Vec<&Value> = res.iter().filter(|r| s(r, "type") == "node").collect();
    noeuds.sort_by_key(|r| s(r, "node"));
    let (mut lignes_base, mut lignes_over, mut tot) = (String::new(), String::new(), [0.0; 6]);
    for nd in noeuds {
        let gs: Vec<&Value> = invites.iter().copied().filter(|g| s(g, "node") == s(nd, "node")).collect();
        let actifs = gs.iter().filter(|g| s(g, "status") == "running").count();
        let (cpu, mem) = (n(nd, "maxcpu"), n(nd, "maxmem"));
        let v = [cpu, somme(&gs, "maxcpu", true), somme(&gs, "maxcpu", false), mem, somme(&gs, "maxmem", true), somme(&gs, "maxmem", false)];
        lignes_base += &format!(
            "<tr><td>{}</td><td>{}</td><td>{actifs}/{}</td><td>{cpu}</td><td>{:.0}%</td><td>{}</td><td>{} ({:.0}%)</td></tr>",
            esc(s(nd, "node")), esc(s(nd, "status")), gs.len(), n(nd, "cpu") * 100.0,
            gib(mem), gib(n(nd, "mem")), if mem > 0.0 { n(nd, "mem") / mem * 100.0 } else { 0.0 });
        lignes_over += &ligne_over(&esc(s(nd, "node")), v, "");
        tot.iter_mut().zip(v).for_each(|(t, x)| *t += x);
    }
    lignes_over += &ligne_over("Cluster", tot, " class=t");

    let mut stockages: Vec<&Value> = res.iter().filter(|r| s(r, "type") == "storage").collect();
    stockages.sort_by_key(|r| (s(r, "storage"), s(r, "node")));
    let (mut lignes_s, mut vus) = (String::new(), HashSet::new());
    for st in stockages {
        let Some(vols) = contenus.get(&cle(st)) else { continue };
        if !vus.insert(cle(st)) {
            continue;
        }
        let prov = vols.as_ref().map(|v| v.iter()
            .filter(|x| matches!(s(x, "content"), "images" | "rootdir")).map(|x| n(x, "size")).sum::<f64>());
        if prov == Some(0.0) {
            continue; // stockage sans disques de VM/CT (ISO, sauvegardes…)
        }
        let (total, utilise) = (n(st, "maxdisk"), n(st, "disk"));
        lignes_s += &format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>{}<td>{}</td><td>{} ({:.0}%)</td></tr>",
            esc(s(st, "storage")), if n(st, "shared") > 0.0 { "partagé".into() } else { esc(s(st, "node")) },
            esc(s(st, "plugintype")), prov.map_or("?".into(), gib), gib(total),
            prov.map_or("<td>?</td>".into(), |p| cellule(p, total, SEUIL_DISK)),
            prov.map_or("?".into(), |p| format!("{:+.0} Gio", (p - total) / GIB)),
            gib(utilise), if total > 0.0 { utilise / total * 100.0 } else { 0.0 });
    }

    format!(r#"<!DOCTYPE html><html lang="fr"><head><meta charset="utf-8"><meta http-equiv="refresh" content="60">
<title>Proxmox — sur-provisionnement</title><style>
body{{font:14px system-ui,sans-serif;margin:2rem;color:#222;background:#fafafa}}
table{{border-collapse:collapse;margin-bottom:2rem}}td,th{{border:1px solid #ccc;padding:.35rem .6rem;text-align:right;white-space:nowrap}}
td:first-child,th:first-child{{text-align:left}}th{{background:#eee}}.a{{background:#f8d0cc;font-weight:600}}.t td{{font-weight:600;border-top:2px solid #888}}
@media(prefers-color-scheme:dark){{body{{color:#ddd;background:#1b1b1b}}th{{background:#2a2a2a}}td,th{{border-color:#444}}.a{{background:#6b2620}}}}
</style></head><body>
<h1>Proxmox — sur-provisionnement</h1>
<p>Rafraîchi chaque minute.</p>
<h2>Nœuds — base</h2><table><tr><th>Nœud</th><th>Statut</th><th>Invités actifs</th><th>Threads</th><th>CPU réel</th>
<th>RAM physique</th><th>RAM utilisée</th></tr>{lignes_base}</table>
<h2>Overhead — alloué vs physique</h2>
<p>Alloué = somme des VM/CT (hors templates), « actives » puis « toutes ». Dépassement = toutes − physique (négatif = marge).
Rouge : CPU &gt; {SEUIL_CPU}×, RAM &gt; {SEUIL_MEM}×, disque &gt; {SEUIL_DISK}×.</p>
<table><tr><th>Nœud</th><th>vCPU actives / toutes sur threads</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement vCPU</th>
<th>RAM actives / toutes sur physique</th><th>Ratio actives</th><th>Ratio toutes</th><th>Dépassement RAM</th></tr>{lignes_over}</table>
<table><tr><th>Stockage (disques VM/CT)</th><th>Nœud</th><th>Type</th><th>Provisionné</th>
<th>Capacité</th><th>Ratio</th><th>Dépassement</th><th>Réellement utilisé</th></tr>{lignes_s}</table></body></html>"#)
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
            {"type":"qemu","node":"pve1","status":"running","maxcpu":16,"maxmem":24.0*g},
            {"type":"lxc","node":"pve1","status":"stopped","maxcpu":24,"maxmem":16.0*g},
            {"type":"qemu","node":"pve1","status":"stopped","maxcpu":99,"maxmem":99.0*g,"template":1},
            {"type":"storage","id":"storage/pve1/local-lvm","storage":"local-lvm","node":"pve1","status":"available","maxdisk":100.0*g,"disk":30.0*g},
            {"type":"storage","id":"storage/pve1/nfs","storage":"nfs","node":"pve1","shared":1,"status":"available","maxdisk":100.0*g},
            {"type":"storage","id":"storage/pve2/nfs","storage":"nfs","node":"pve2","shared":1,"status":"available","maxdisk":100.0*g}
        ]);
        let appels = std::cell::RefCell::new(vec![]);
        let api = |c: &str| -> Result<Value, String> {
            appels.borrow_mut().push(c.to_string());
            Ok(match c {
                "/cluster/resources" => res.clone(),
                "/nodes/pve1/storage/local-lvm/content" => json!([{"content":"images","size":120.0*g},{"content":"iso","size":50.0*g}]),
                _ => json!([{"content":"rootdir","size":10.0*g}]),
            })
        };
        let page = collecter(&api).unwrap();
        if let Ok(f) = env::var("APERCU") { std::fs::write(f, &page).unwrap(); }
        assert_eq!(appels.borrow().len(), 3, "nfs partagé lu une seule fois"); // resources + local-lvm + nfs
        assert!(page.contains("16 / 40 sur 8"));
        for r in ["2.00×", "5.00×", "0.75×", "1.25×", "1.20×", "0.10×"] { assert!(page.contains(r), "{r}"); }
        // dépassements : pve1, puis la ligne Cluster (pve2 vide ajoute 8 threads et 32 Gio), puis le stockage
        for d in ["<td>+32</td>", "<td>+8 Gio</td>", "16 / 40 sur 16", "2.50×", "<td>+24</td>", "<td>-24 Gio</td>", "<td>+20 Gio</td>", "<td>-90 Gio</td>", "0 / 0 sur 8"] {
            assert!(page.contains(d), "{d}");
        }
        assert_eq!(page.matches(" class=a").count(), 3);
        assert!(!page.contains("-0"), "pas de -0"); // CPU toutes 5×, RAM toutes 1.25×, local-lvm 1.2×
        assert_eq!(page.matches("<td>nfs</td>").count(), 1);
    }
}
