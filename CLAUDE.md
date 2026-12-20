# deploy-gui

Application Windows (Rust, eframe/egui) qui remplace `..\deploy.bat` : compile Middara
(back Spring Boot, front Angular), livre les images Docker sur le Raspberry Pi par ssh, puis
synchronise la base de prod vers la base locale.

## Règle absolue : une seule sortie, `target\release\deploy-gui.exe`

L'utilisateur lance l'application par un raccourci situé dans le dossier parent,
`D:\Projects\middara\deploy-gui.exe.lnk`, qui pointe vers
`D:\Projects\middara\deploy-gui\target\release\deploy-gui.exe`.

- Un build ailleurs le laisse sur une ancienne version, sans que rien ne le signale.
- Ne pas renommer ni déplacer l'exe, le dossier `deploy-gui` ou le paquet Cargo (`name`) sans
  mettre à jour le raccourci.

| À utiliser   | Équivaut à                           |
| ------------ | ------------------------------------ |
| `cargo b`    | `cargo build --release`              |
| `cargo t`    | `cargo test --release`               |
| `cargo r`    | `cargo run --release`                |
| `cargo lint` | `cargo clippy --release --all-targets` |

- Jamais `cargo build` / `test` / `run` / `clippy` / `check` sans `--release` : cela recrée
  `target\debug` (à supprimer s'il apparaît). Pas de `--target-dir` ni de copie de l'exe.
- Toute modification se termine par un `cargo b` réussi, sinon l'exe du raccourci est périmé.
- `Accès refusé (os error 5)` au build : l'application est ouverte. Demander à l'utilisateur de
  la fermer, ne pas la tuer (un déploiement peut être en cours) ni compiler ailleurs.

## Aucun secret dans git

- Deux fichiers ignorés par git, jamais leurs valeurs dans le code, les tests, la démo, `deploy.toml`
  ou `docker-compose.yml` :
  - `.env` : secrets de la prod, lus par `docker-compose.yml`. Seul envoyé sur le Pi.
  - `.env.local` : ce PC (utilisateur et adresse du Pi, nom Tailscale, proxy). Jamais envoyé.
- Nouvelle clé : l'ajouter à `ENV_KEYS` ou `LOCAL_ENV_KEYS` (`config.rs`) et, sans valeur, au modèle
  `.example` du même fichier.
  `BUILD_PROXY` est la seule facultative : proxy des builds Docker, utilisé s'il est joignable.

## Vérifier un changement

- `target\release\deploy-gui.exe --demo` : déploiement complet simulé (~40 s), lancé tout seul
  dès que Docker répond ; il montre les trois pauses (npm, Docker Hub, puis Pi) et attend à chaque fois le clic sur
  « Reprendre ». Aucune commande de déploiement ni ssh, historique non écrit.
  Toute nouvelle étape ou tout nouvel accès au Pi doit avoir sa branche `runner::demo_mode()`.
- `cargo t -- --ignored` contacte le vrai Pi : seulement si c'est voulu.
- Ne jamais lancer un vrai déploiement pour tester : il touche la prod et recrée la base locale.

## Architecture (`src/`)

| Fichier      | Rôle |
| ------------ | ---- |
| `main.rs`    | `App` (état), `View` (onglet affiché), réception des messages, Docker, fin de déploiement |
| `ui.rs`      | Tout le rendu (`impl App`) : en-tête, timeline, onglets, journal, modales |
| `runner.rs`  | `Plan` → `StepKind` → exécution des étapes ; mode démo |
| `exec.rs`    | Processus externes : sortie en direct, pipelines, copies avec progression, annulation |
| `backend.rs` | Suivi du conteneur Spring Boot après déploiement (`docker inspect` + `docker logs -f`) |
| `health.rs`  | Relevé du Pi toutes les 10 min : sauvegardes, certificat, disques |
| `term.rs`    | Terminal ssh interactif (ConPTY + vt100) |
| `docker.rs`  | Détection et lancement de Docker Desktop |
| `config.rs`  | `deploy.toml`, `.env`, `.env.local` et valeurs par défaut |
| `guide.rs`   | Guide intégré (bouton « ? ») : connexion au Pi par Tailscale, autre PC |
| `history.rs` | Dernier déploiement (`.deploy-gui-last.json`, ignoré par git) |
| `ansi.rs`, `theme.rs` | Couleurs ANSI et coloration des logs ; palette, polices, style |

Icône : `assets/icon.ico` est embarquée dans l'exe par `build.rs` (Explorateur, raccourci) et
`assets/icon.png` sert à la fenêtre et à la barre des tâches. Les deux viennent du logo du front,
`..\middara-client\src\assets\images\middara_logo_gemini_new.png` : si celui-ci change, les
régénérer (copies, pas de lien automatique ; `.ico` de 16 à 256 px).

Le travail se fait dans des threads qui envoient des messages par `mpsc` et appellent
`ctx.request_repaint()`. `App::logic` les dépile, `App::ui` dessine : ne jamais bloquer l'UI.

## Comportements à connaître

- **Fin de déploiement** (`App::start_backend_watch`) : si le plan contient le back et que l'étape
  `Restart` a réussi, le suivi du back démarre et l'onglet « Backend » passe au premier plan.
  Cela a lieu à la toute fin de la pipeline, synchro DB comprise, et même si cette synchro échoue
  ou est annulée. Front seul, ou échec avant `Restart` : on reste sur l'onglet courant.
- Le back est « en ligne » quand ses logs contiennent `Started … in N seconds` ; ce suivi ne fait
  pas partie des étapes du déploiement.
- Libérer `Backend` (`self.backend = None`) arrête le suivi et coupe sa connexion ssh.
- Une étape de build ou de livraison en échec arrête tout ; une étape DB en échec ne fait que
  sauter les étapes DB suivantes (`Outcome::DbSyncFailed`).
- **Pause de `npm ci` et du build d'une image** (`Runner::run_or_pause`) : le registre npm et le
  proxy de Docker Desktop sont ceux de l'entreprise, inconnus sans VPN. Si la commande échoue sur une
  erreur réseau (`is_npm_network_error`, `is_docker_network_error`), le déploiement attend
  « Reprendre » puis la relance seule ; toute autre erreur l'arrête.
- `npm ci` est ignoré d'après `node_modules/.package-lock.json` (`npm_ci_needed`), écrit par npm à la
  fin d'une installation réussie : après un échec, `node_modules` existe mais il est incomplet.
- **Pause avant le Pi** (`Runner::await_pi`) : le build peut avoir besoin du VPN d'entreprise, qui
  détourne l'adresse du Pi. Avant la première étape qui le joint (`StepKind::opens_pi`), une
  connexion ssh d'essai ; en échec, le déploiement attend le bouton « Reprendre », sans limite de
  temps, et recommence l'essai. Rien n'est envoyé avant.
- Sans le back dans le plan, `Restart` ne doit jamais le redémarrer (`Plan::restart_commands`) :
  `--no-deps` pour le front, puis `--no-recreate` pour les autres services, sinon `up` recrée le back
  dès que `.env`, `docker-compose.yml` ou son image a changé. Ces changements ne s'appliquent donc
  qu'au prochain déploiement du back.
- La racine du projet est ce dossier : premier parent de l'exe (ou du dossier courant) contenant
  `docker-compose.yml` et `deploy.toml`. Les fichiers du même nom dans `..` ne sont plus lus.
- Le back et le front restent dans leurs propres dépôts, à côté (`[sources]` dans `deploy.toml`).
- `Transfer` envoie `.env` avec `docker-compose.yml` : docker compose le lit sur le Pi.
- Le guide s'affiche aussi sous l'erreur « Configuration à compléter » (`.env` ou
  `.env.local` absent ou incomplet).
  Le tenir à jour, ainsi que `README.md`, si les prérequis ou les options ssh changent.
- Une nouvelle clé de `deploy.toml` demande un champ et son défaut dans `config.rs`.

## Conventions

- Commentaires du code en français **sans accents** ; textes affichés en français **avec accents**.
- Erreurs : `Result<_, String>` avec un message français affichable tel quel.
- Tout processus externe : `CREATE_NO_WINDOW` (sinon une console clignote) et
  `env_remove("NoDefaultCurrentDirectoryInExePath")`. Dans `runner.rs`, passer par `Exec`.
- ssh non interactif : `BatchMode=yes` et `ConnectTimeout=10` (authentification par clé).
- Couleurs et polices : constantes et fonctions de `theme.rs`, pas de valeurs en dur dans `ui.rs`.
- Édition Rust 2024 (`if let … && …` autorisé). Windows uniquement.
- Python se lance avec `py` (`python` échoue dans Git Bash : alias du Microsoft Store).
