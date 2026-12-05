#!/usr/bin/env python3
"""Panel Proxmox en lecture seule : vCPU, RAM et disque alloués vs physique (sur-provisionnement).

  PVE_HOST=pve.lan:8006 PVE_TOKEN='lecteur@pve!panel=xxxxxxxx-xxxx-...' python3 proxmox-panel.py
  puis ouvrir http://127.0.0.1:8080   (PORT=... pour changer)

Token : rôle PVEAuditor sur « / » suffit (lecture seule, aucune action possible).
Certificat auto-signé : PVE_CA=pve-root-ca.pem (copie de /etc/pve/pve-root-ca.pem),
ou PVE_INSECURE=1 (pas de vérification TLS, déconseillé).
Auto-test sans Proxmox : python3 proxmox-panel.py --test
"""
import html, json, os, ssl, sys, urllib.parse, urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

SEUILS = {"cpu": 4.0, "mem": 1.0, "disk": 1.0}  # ratio alloué/physique au-delà duquel la case passe en rouge
GIB = 1024**3


def api(path):
    req = urllib.request.Request(f"https://{os.environ['PVE_HOST']}/api2/json{path}",
                                 headers={"Authorization": f"PVEAPIToken={os.environ['PVE_TOKEN']}"})
    with urllib.request.urlopen(req, context=CTX, timeout=15) as r:
        return json.load(r)["data"]


def collecter():
    res = api("/cluster/resources")
    contenus = {}
    for s in res:
        if s["type"] != "storage" or s.get("status") != "available":
            continue
        cle = s["storage"] if s.get("shared") else s["id"]  # un stockage partagé n'est compté qu'une fois
        if cle not in contenus:
            q = urllib.parse.quote
            try:
                contenus[cle] = api(f"/nodes/{q(s['node'])}/storage/{q(s['storage'])}/content")
            except Exception:
                contenus[cle] = None  # illisible : affiché « ? » plutôt que de casser la page
    return calculer(res, contenus)


def ratio(a, b):
    return a / b if b else None


def calculer(res, contenus):
    invites = [g for g in res if g["type"] in ("qemu", "lxc") and not g.get("template")]
    noeuds = []
    for n in sorted((r for r in res if r["type"] == "node"), key=lambda r: r["node"]):
        gs = [g for g in invites if g["node"] == n["node"]]
        run = [g for g in gs if g.get("status") == "running"]
        cpu, mem = n.get("maxcpu", 0), n.get("maxmem", 0)
        noeuds.append({
            "nom": n["node"], "statut": n.get("status", "?"),
            "invites": f"{len(run)}/{len(gs)}",
            "cpu_phys": cpu, "cpu_run": sum(g.get("maxcpu", 0) for g in run), "cpu_tot": sum(g.get("maxcpu", 0) for g in gs),
            "cpu_usage": n.get("cpu", 0),
            "mem_phys": mem, "mem_run": sum(g.get("maxmem", 0) for g in run), "mem_tot": sum(g.get("maxmem", 0) for g in gs),
            "mem_usage": n.get("mem", 0),
        })
    for n in noeuds:
        for k in ("cpu", "mem"):
            n[k + "_ratio_run"] = ratio(n[k + "_run"], n[k + "_phys"])
            n[k + "_ratio_tot"] = ratio(n[k + "_tot"], n[k + "_phys"])

    stockages, vus = [], set()
    for s in sorted((r for r in res if r["type"] == "storage"), key=lambda r: (r["storage"], r.get("node", ""))):
        cle = s["storage"] if s.get("shared") else s["id"]
        if cle in vus or cle not in contenus:
            continue
        vus.add(cle)
        vols = contenus[cle]
        prov = None if vols is None else sum(v.get("size", 0) for v in vols if v.get("content") in ("images", "rootdir"))
        if prov == 0:
            continue  # stockage sans disques de VM/CT (ISO, sauvegardes…)
        total = s.get("maxdisk", 0)
        stockages.append({
            "nom": s["storage"], "noeud": "partagé" if s.get("shared") else s.get("node", "?"),
            "type": s.get("plugintype", "?"), "total": total, "utilise": s.get("disk", 0),
            "prov": prov, "ratio": None if prov is None else ratio(prov, total),
        })
    return noeuds, stockages


def fmt_ratio(r, seuil):
    if r is None:
        return "<td>?</td>"
    return f'<td class="{"alerte" if r > seuil else ""}">{r:.2f}×</td>'


def gib(x):
    return "?" if x is None else f"{x / GIB:,.0f} Gio".replace(",", " ")


def rendre(noeuds, stockages):
    e = html.escape
    lignes_n = "".join(
        f"<tr><td>{e(n['nom'])}</td><td>{e(n['statut'])}</td><td>{n['invites']}</td>"
        f"<td>{n['cpu_run']} / {n['cpu_tot']} sur {n['cpu_phys']}</td>"
        f"{fmt_ratio(n['cpu_ratio_run'], SEUILS['cpu'])}{fmt_ratio(n['cpu_ratio_tot'], SEUILS['cpu'])}<td>{n['cpu_usage']:.0%}</td>"
        f"<td>{gib(n['mem_run'])} / {gib(n['mem_tot'])} sur {gib(n['mem_phys'])}</td>"
        f"{fmt_ratio(n['mem_ratio_run'], SEUILS['mem'])}{fmt_ratio(n['mem_ratio_tot'], SEUILS['mem'])}"
        f"<td>{gib(n['mem_usage'])}</td></tr>" for n in noeuds)
    lignes_s = "".join(
        f"<tr><td>{e(s['nom'])}</td><td>{e(s['noeud'])}</td><td>{e(s['type'])}</td>"
        f"<td>{gib(s['prov'])}</td><td>{gib(s['total'])}</td>{fmt_ratio(s['ratio'], SEUILS['disk'])}"
        f"<td>{gib(s['utilise'])} ({ratio(s['utilise'], s['total']) or 0:.0%})</td></tr>" for s in stockages)
    return f"""<!DOCTYPE html><html lang="fr"><head><meta charset="utf-8"><meta http-equiv="refresh" content="60">
<title>Proxmox — sur-provisionnement</title><style>
body{{font:14px system-ui,sans-serif;margin:2rem;color:#222;background:#fafafa}}
table{{border-collapse:collapse;margin-bottom:2rem}}td,th{{border:1px solid #ccc;padding:.35rem .6rem;text-align:right}}
td:first-child,th:first-child{{text-align:left}}th{{background:#eee}}.alerte{{background:#f8d0cc;font-weight:600}}
@media(prefers-color-scheme:dark){{body{{color:#ddd;background:#1b1b1b}}th{{background:#2a2a2a}}td,th{{border-color:#444}}.alerte{{background:#6b2620}}}}
</style></head><body>
<h1>Proxmox — sur-provisionnement</h1>
<p>Alloué = somme des VM/CT (hors templates), « actives » puis « toutes ». Rouge : CPU &gt; {SEUILS['cpu']:g}×, RAM &gt; {SEUILS['mem']:g}×, disque &gt; {SEUILS['disk']:g}×. Rafraîchi chaque minute.</p>
<h2>Nœuds</h2><table><tr><th>Nœud</th><th>Statut</th><th>Invités actifs</th><th>vCPU actives / toutes sur threads</th>
<th>Ratio actives</th><th>Ratio toutes</th><th>CPU réel</th><th>RAM actives / toutes sur physique</th>
<th>Ratio actives</th><th>Ratio toutes</th><th>RAM réelle</th></tr>{lignes_n}</table>
<h2>Stockage (disques de VM/CT)</h2><table><tr><th>Stockage</th><th>Nœud</th><th>Type</th><th>Provisionné</th>
<th>Capacité</th><th>Ratio</th><th>Réellement utilisé</th></tr>{lignes_s}</table></body></html>"""


class Panel(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/":
            self.send_error(404)
            return
        try:
            corps, code = rendre(*collecter()), 200
        except Exception as ex:
            corps, code = f"<!DOCTYPE html><meta charset=utf-8><h1>Erreur API Proxmox</h1><pre>{html.escape(repr(ex))}</pre>", 502
        self.send_response(code)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(corps.encode())


def test():
    res = [
        {"type": "node", "node": "pve1", "status": "online", "maxcpu": 8, "maxmem": 32 * GIB, "cpu": 0.2, "mem": 10 * GIB},
        {"type": "qemu", "node": "pve1", "status": "running", "maxcpu": 16, "maxmem": 24 * GIB},
        {"type": "lxc", "node": "pve1", "status": "stopped", "maxcpu": 24, "maxmem": 16 * GIB},
        {"type": "qemu", "node": "pve1", "status": "stopped", "maxcpu": 99, "maxmem": 99 * GIB, "template": 1},
        {"type": "storage", "id": "storage/pve1/local-lvm", "storage": "local-lvm", "node": "pve1", "status": "available", "maxdisk": 100 * GIB, "disk": 30 * GIB},
        {"type": "storage", "id": "storage/pve1/nfs", "storage": "nfs", "node": "pve1", "shared": 1, "status": "available", "maxdisk": 100 * GIB},
        {"type": "storage", "id": "storage/pve2/nfs", "storage": "nfs", "node": "pve2", "shared": 1, "status": "available", "maxdisk": 100 * GIB},
    ]
    contenus = {"storage/pve1/local-lvm": [{"content": "images", "size": 120 * GIB}, {"content": "iso", "size": 50 * GIB}],
                "nfs": [{"content": "rootdir", "size": 10 * GIB}]}
    noeuds, stockages = calculer(res, contenus)
    n = noeuds[0]
    assert (n["cpu_run"], n["cpu_tot"], n["cpu_ratio_tot"]) == (16, 40, 5.0), n
    assert (n["mem_ratio_run"], n["mem_ratio_tot"]) == (0.75, 1.25), n
    assert [(s["nom"], s["ratio"]) for s in stockages] == [("local-lvm", 1.2), ("nfs", 0.1)], stockages
    page = rendre(noeuds, stockages)
    assert page.count('class="alerte"') == 3, page  # CPU toutes 5×, RAM toutes 1.25×, local-lvm 1.2×
    print("ok")


if __name__ == "__main__":
    if "--test" in sys.argv:
        test()
        sys.exit()
    if not os.environ.get("PVE_HOST") or not os.environ.get("PVE_TOKEN"):
        sys.exit(__doc__)
    CTX = ssl.create_default_context(cafile=os.environ.get("PVE_CA"))
    if os.environ.get("PVE_INSECURE") == "1":
        CTX.check_hostname, CTX.verify_mode = False, ssl.CERT_NONE
    port = int(os.environ.get("PORT", 8080))
    print(f"Panel sur http://127.0.0.1:{port}")
    HTTPServer(("127.0.0.1", port), Panel).serve_forever()  # écoute en local seulement : la page montre l'inventaire
