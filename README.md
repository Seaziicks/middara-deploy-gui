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

2. Dans `deploy-gui`, copier puis remplir les deux modèles :
   - `.env.example` en `.env` : les secrets de la prod, envoyés sur le Pi à chaque déploiement ;
   - `.env.local.example` en `.env.local` : les réglages de ce PC, jamais envoyés. `BUILD_PROXY` est
     facultatif, pour compiler derrière un VPN d'entreprise.
3. Compiler avec `cargo b`, puis lancer `target\release\deploy-gui.exe`.
4. Suivre le guide intégré (bouton « ? ») pour Tailscale et la clé ssh.

`.env` et `.env.local` sont ignorés par git et ne doivent jamais être versionnés.
