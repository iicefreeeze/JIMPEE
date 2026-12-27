# JIMPEE Bug Report Relay (Cloudflare Worker)

Relais serverless gratuit (Cloudflare Workers Free Tier : **100 000 requêtes/jour**) permettant aux utilisateurs de JIMPEE d'envoyer un rapport de bug **en 1 clic directement depuis l'application, sans compte GitHub ni connexion**.

Le token GitHub reste **strictement côté serveur** (secret Cloudflare) et n'est jamais présent dans le code source ni dans `jimpee.exe`.

## Protections anti-spam intégrées
- **Rate limiting natif Cloudflare** : max **3 rapports / minute par IP** et **30 / minute au total**.
- **Cap de taille en streaming** : max **32 KiB** (protection anti-OOM).
- **Validation stricte** : catégories autorisées, longueurs max, champ honeypot anti-bots.
- **Anti-ping GitHub** : neutralise les `@mentions` externes pour éviter le spam de notifications.

---

## Déploiement en 3 étapes (2 minutes)

### 1. Créer un Fine-Grained Personal Access Token GitHub
1. Va sur **GitHub → Settings → Developer settings → Personal access tokens → Fine-grained tokens → Generate new token**.
2. **Repository access** : *Only select repositories* → `iicefreeeze/JIMPEE`.
3. **Permissions → Repository permissions** :
   - **Issues** : `Read and write`
   - *(Toutes les autres permissions sur `No access`)*
4. Copie le token généré (`github_pat_...`).

### 2. Déployer le Worker sur Cloudflare
```powershell
cd workers\bug-report
npm install
npx wrangler login
npx wrangler secret put GITHUB_TOKEN
# (Colle ton token github_pat_... quand demandé)
npx wrangler deploy
```
Wrangler affichera l'URL publique du Worker, par exemple :
`https://jimpee-bug-report.<ton-sous-domaine>.workers.dev`

Vérifie que tout fonctionne :
```powershell
curl https://jimpee-bug-report.<ton-sous-domaine>.workers.dev/health
# -> {"ok":true,"service":"jimpee-bug-report","configured":true}
```

### 3. Brancher l'URL dans JIMPEE
Deux options (au choix) :
- **Directement dans le code** : renseigne `DEFAULT_BUG_REPORT_ENDPOINT` dans `crates/audio-windows/src/diagnostics.rs` avec `"https://jimpee-bug-report.<ton-sous-domaine>.workers.dev/report"`.
- **Ou via GitHub Actions** : ajoute la variable de dépôt `JIMPEE_BUG_REPORT_ENDPOINT` dans **Settings → Secrets and variables → Actions → Variables** (utilisée automatiquement lors des releases).

## Test local
```powershell
cd workers\bug-report
node --test test\worker.test.ts
```
Pour tester en live avec `jimpee.exe` en local :
```powershell
# Terminal 1 (crée d'abord .dev.vars depuis .dev.vars.example)
cd workers\bug-report
npx wrangler dev

# Terminal 2
$env:JIMPEE_BUG_REPORT_ENDPOINT = "http://127.0.0.1:8787/report"
cargo run -p jimpee
```
