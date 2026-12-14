# Vie privée

## Compteurs d'usage anonymes

CheckMate n'a pas de compte, pas de publicité et ne suit pas ce que tu fais sur
CESAR. Il envoie seulement trois petits événements à un compteur auto-hébergé :

- `install`, une fois par ordinateur ;
- `signature`, une fois par émargement réussi ;
- `checkin`, au premier démarrage d'une nouvelle version, pour que
  l'assistance voie la machine sans attendre une signature.

Chaque événement contient uniquement :

- un identifiant d'installation aléatoire (32 caractères hexadécimaux), créé au
  premier lancement et stocké dans `install-id` ;
- la version de CheckMate ;
- la famille du système (`windows`, `linux`, `macos`, `other`) ;
- le nom de l'événement ;
- le nom de l'ordinateur et le nom de compte CESAR configuré, quand
  l'assistance à distance est active ;
- l'état de santé de la surveillance (`ok`, `password`, `credentials`,
  `error`), sans message ni texte libre.

Le compteur ne stocke ni adresse IP, ni mot de passe, ni le tracé de la
signature, ni le planning. Ces données servent à compter les installations et
les signatures, et à retrouver un appareil pour l'assistance.

L'assistance à distance permet à l'éditeur d'envoyer des demandes signées à une
installation : récupérer ses journaux, forcer une mise à jour (éventuellement
vers une version précise), redémarrer le moteur, renvoyer un diagnostic court,
vérifier CESAR, recharger les sélecteurs, effacer la session, activer ou
désactiver le démarrage automatique, activer le journal de débogage quelques
minutes, ou vérifier le navigateur intégré. Aucun accès aux fichiers, aucun
shell, aucune capture d'écran. Le diagnostic ne contient ni identifiant, ni mot
de passe, ni tracé de signature. Elle est active par défaut et se désactive dans
`config.toml` :

```toml
[support]
enabled = false
```

Tu peux désactiver ces envois à tout moment dans `config.toml` :

```toml
[analytics]
enabled = false
```

ou avec la variable d'environnement `CHECKMATE_ANALYTICS=0`. L'identifiant
d'installation reste sur ton ordinateur ; supprimer le dossier de données le
supprime aussi.

Les messages diffuses sont un canal public en lecture seule : l'application
recupere la liste pour afficher les annonces de l'equipe, sans rien envoyer.
Seul le dernier identifiant vu reste dans `state.json`. Pour couper ce canal :

```toml
[broadcast]
enabled = false
```

## Services contactés

- l'instance CESAR Emineo configurée dans l'assistant ;
- l'API GitHub des releases, si les mises à jour sont activées ;
- le compteur de statistiques (`main.mprnl.fr/cm-stats`), si les statistiques
  sont activées ;
- le canal de messages (`main.mprnl.fr/cm-stats/api/messages`), si les messages
  sont activés.

## Ce qui est stocké

| Donnée | Emplacement | Remarque |
|--------|-------------|----------|
| Identifiant CESAR | configuration | en clair, fichier lisible par toi seul |
| Mot de passe | trousseau du système, fichier env ou repli chiffré | voir ci-dessous |
| Signature | `signature.json` | points du tracé, pas une image |
| Session CESAR | profil Chrome for Testing et `http-cookies.json` | cookies du navigateur et de la detection HTTP, permissions `600` pour le fichier HTTP |
| Planning et état | configuration et `state.json` | créneaux et émargements traités |
| Logs | dossier de logs | horodatés, sans mot de passe |

Les chemins exacts s'affichent avec :

```bash
checkmate config path
```

## Mot de passe

- **Windows et macOS** : Credential Manager ou Keychain, via le trousseau du
  système.
- **Linux** : fichier `~/.config/checkmate-watcher/env`, permissions `600`,
  utilisé par le service systemd.
- Si le trousseau est indisponible, CheckMate utilise un fichier local chiffré
  dans le dossier de données, limité aux permissions `600`. Ce repli protège
  contre une lecture accidentelle, pas contre un attaquant qui exécute déjà du
  code sous ton compte.

Le mot de passe n'apparaît jamais dans les logs, les notifications ou les
messages d'erreur.

## Page d'onboarding

L'assistant s'ouvre dans une fenêtre GPUI. Le service de configuration Python
qu'il utilise encore est servi uniquement sur `127.0.0.1`, avec un jeton
aléatoire dans l'URL. Il ne charge aucune ressource externe et ne peut pas être
ouvert depuis une autre machine. Son portage natif est suivi dans
[#211](https://github.com/MattiaPARRINELLO/autologin/issues/211).

## Suppression

Désinstaller l'application ne supprime pas la configuration ni la signature.
Pour tout effacer :

**Windows** : supprime `%LOCALAPPDATA%\checkmate-watcher`.
**Linux** :

```bash
rm -rf ~/.config/checkmate-watcher ~/.local/share/checkmate-watcher
rm -rf ~/.local/state/checkmate-watcher
```

Le profil Chrome for Testing se trouve dans le dossier de données
(`~/.local/share/checkmate-watcher/profile` sous Linux,
`%LOCALAPPDATA%\checkmate-watcher\profile` sous Windows).
