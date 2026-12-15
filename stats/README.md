# Statistiques CheckMate

Collecteur minimal pour compter, sans donnee personnelle :

- les installations (nouvel utilisateur, une fois par machine) ;
- les signatures reussies.

L'application envoie deux evenements a `POST /api/event` avec un identifiant
d'installation aleatoire, la version, le systeme et le nom de l'evenement. Rien
d'autre : ni identifiant CESAR, ni mot de passe, ni signature, ni adresse IP
stockee.

## Deploiement

Le collecteur tourne dans un conteneur derriere le Caddy deja present sur le
VPS, sous le chemin `https://main.mprnl.fr/cm-stats/` (meme certificat que
Homarr, aucun DNS a ajouter).

```bash
CHECKMATE_STATS_KEY="$HOME/Bureau/Oracle Server/ssh-key-2026-08-21.key" ./stats/deploy.sh
```

Le script cree `/opt/checkmate-stats`, genere le mot de passe du tableau de
bord dans `/opt/checkmate-stats/dashboard-password.txt`, ajoute la route Caddy
si besoin et verifie `/health`.

Pour utiliser un sous-domaine dedie plus tard, ajouter un bloc Caddy
`stats.mprnl.fr { reverse_proxy checkmate-stats:8099 }` puis changer
`[analytics] endpoint` dans l'application.

## Tableau de bord

`https://main.mprnl.fr/cm-stats/` (utilisateur `checkmate`, mot de passe dans le
fichier cite plus haut) :

- utilisateurs installes ;
- signatures totales et signataires uniques ;
- signatures par jour sur 30 jours ;
- repartition par version et par systeme.

## API

- `POST /api/event` : evenement (`install`, `signature`), en-tete
  `X-CheckMate-Key`.
- `GET /api/stats` : resume JSON (authentification basique).
- `GET /api/devices` : appareils actifs des 24 dernieres heures, avec leur
  dernier contact connu (authentification basique). Le sondage du canal
  d'assistance met ce dernier contact a jour.
- `GET /api/messages` : messages diffuses, public, du plus recent au plus ancien.
- `POST /api/messages` : publie `{"title": "...", "message": "..."}`
  (authentification basique, titre 80 caracteres, texte 400).
- `DELETE /api/messages?id=N` : retire un message (authentification basique).
- `GET /health` : sonde sans authentification.

## Canal d'assistance

- `POST /api/agent/commands` : enfile une commande deja signee
  `{"install", "id", "action", "issuedAt", "expiresAt", "nonce", "params", "signature"}`
  (authentification basique). Installation en hexadecimal de 8 a 64 caracteres,
  action `logs`, `update`, `restart`, `diagnostic`, `probe`, `selectors`,
  `session`, `autostart`, `debug` ou `browser`, horodatages en secondes Unix,
  duree de vie entre 1 seconde et 24 h, `params` objet JSON de 2 Kio au plus,
  nonce et signature en hexadecimal, identifiant unique.
- `GET /api/agent/commands?install=<id>&version=<v>&wait=<s>` : public, limite
  a 600 requetes par heure et par installation, 6000 par IP (plusieurs
  installations peuvent partager une seule adresse). `wait` garde la
  requete ouverte jusqu'a 50 s et rend des qu'une commande est disponible.
  Renvoie les commandes non delivrees et non expirees
  `{"id", "action", "issuedAt", "expiresAt", "nonce", "params", "signature"}`,
  puis les marque delivrees. Une reponse perdue remet la commande a livrer, et
  une commande sans resultat est livree de nouveau apres 10 minutes, au plus
  trois fois, puis close en erreur si aucun resultat n'arrive.
- `POST /api/agent/result` : public et limite par IP, corps
  `{"install", "id", "status", "detail"}` avec `status` valant `ok` ou `error`.
  La commande doit appartenir a l'installation.
- `POST /api/agent/logs?install=<id>&id=<cmd>` : public et limite par IP, corps
  brut `application/octet-stream` de 10 Mio au maximum, stocke sous
  `data/logs/<id>-<install>.bin` (dossier reglable par `CHECKMATE_AGENT_LOGS`).
- `GET /api/commands` : historique des commandes pour le tableau de bord
  (authentification basique).
- `GET /api/commands/log?install=<id>&id=<cmd>` : telechargement du journal
  (authentification basique).

Le tableau de bord affiche les commandes avec installation, action, statut,
detail, date et lien de telechargement. Les commandes de plus de 30 jours sont
purgees avec leur journal, au plus une fois par heure pendant le sondage et a
chaque chargement du tableau de bord.

## Diffusion

Le tableau de bord contient un bloc « Diffusion a toutes les installations » :
un titre, un message, puis « Envoyer a tout le monde ». Chaque installation
affiche le message en notification dans les 5 minutes, une seule fois.

Un message peut etre retire depuis la liste : les installations qui l'ont deja
affiche ne le reverront pas, les autres ne le verront plus.

## Tests

```bash
python3 -m unittest discover -s stats/tests
```

## Desactivation cote utilisateur

Dans `config.toml` :

```toml
[analytics]
enabled = false
```

ou avec la variable d'environnement `CHECKMATE_ANALYTICS=0`.
