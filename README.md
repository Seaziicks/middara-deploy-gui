# deploy-gui

Application Windows qui compile Middara, livre les images Docker sur le Raspberry Pi par ssh,
puis synchronise la base de prod vers la base locale.

## Installation sur un nouveau PC

Il faut [Rust](https://rustup.rs), Docker Desktop, un JDK 21, Node.js 22 et
[Tailscale](https://tailscale.com/download).

1. Cloner les trois dépôts côte à côte :

   ```
   middara\
     deploy-gui\
     middara-back\
     middara-client\
   ```

   Pour une autre organisation, modifier `[sources]` dans `deploy.toml`.

2. Dans `deploy-gui`, copier `.env.example` en `.env` et remplir les quatre valeurs.
3. Compiler avec `cargo b`, puis lancer `target\release\deploy-gui.exe`.
4. Suivre le guide intégré (bouton « ? ») pour Tailscale et la clé ssh.

`.env` contient les secrets : il est ignoré par git et ne doit jamais être versionné.
