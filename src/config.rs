//! Configuration : equivalent des `SET` en tete de deploy.bat.
//! Lue a la racine du projet (ce depot) : `deploy.toml` (versionne) pour les reglages, et deux
//! fichiers ignores par git : `.env.local` (ce PC : adresse du Pi, proxy) et `.env` (secrets de
//! la prod, envoye sur le Pi).

use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Secrets de la prod, a la racine du projet ; envoye sur le Pi, lu par docker compose.
pub const ENV_FILE: &str = ".env";
const ENV_KEYS: [&str; 2] = ["DB_PASSWORD", "CORS_ALLOWED_ORIGINS"];
/// Reglages de ce PC, a la racine du projet ; jamais envoye sur le Pi.
const LOCAL_ENV_FILE: &str = ".env.local";
const LOCAL_ENV_KEYS: [&str; 2] = ["PI_USER", "PI_HOST"];
/// Cle facultative de `.env.local` : proxy des builds Docker (cf. `DockerCfg::proxy`).
const PROXY_KEY: &str = "BUILD_PROXY";

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub sources: Sources,
    pub pi: Pi,
    pub local_db: LocalDb,
    pub remote_backup: RemoteBackup,
    pub backend: BackendCfg,
    pub docker: DockerCfg,
    pub health: HealthCfg,
    /// Racine du projet (dossier contenant docker-compose.yml et deploy.toml).
    #[serde(skip)]
    pub project_dir: PathBuf,
    /// Fichier deploy.toml effectivement lu, s'il existe.
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Sources {
    /// Depots a compiler : chemins relatifs a la racine du projet, ou absolus.
    pub back: PathBuf,
    pub front: PathBuf,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Pi {
    /// `PI_USER` dans `.env.local`.
    #[serde(skip)]
    pub user: String,
    /// `PI_HOST` dans `.env.local`.
    #[serde(skip)]
    pub host: String,
    pub dir: String,
    pub compose_project: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct LocalDb {
    pub container: String,
    pub user: String,
    pub name: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct RemoteBackup {
    /// Conteneur tiredofit/db-backup (cf. docker-compose.yml) : dumps zstd dans /backup
    pub container: String,
    pub latest_link: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct BackendCfg {
    /// Conteneur Spring Boot sur le Pi (container_name dans docker-compose.yml),
    /// suivi apres un deploiement backend.
    pub container: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct HealthCfg {
    /// Journal du script d'upload des sauvegardes vers Google Drive (cron de root, 3h15).
    pub upload_log: String,
    /// Dossier des certificats HTTPS (cert.crt, cert.key, log/) ; relatif a `pi.dir` sauf s'il
    /// commence par `/`.
    pub cert_dir: String,
}

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct DockerCfg {
    pub desktop_path: PathBuf,
    pub start_timeout_secs: u64,
    /// `BUILD_PROXY` dans `.env.local`, facultatif : proxy d'entreprise, utilise par les builds
    /// seulement quand il repond (VPN actif).
    #[serde(skip)]
    pub proxy: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sources: Sources::default(),
            pi: Pi::default(),
            local_db: LocalDb::default(),
            remote_backup: RemoteBackup::default(),
            backend: BackendCfg::default(),
            docker: DockerCfg::default(),
            health: HealthCfg::default(),
            project_dir: PathBuf::new(),
            source: None,
        }
    }
}

impl Default for Sources {
    fn default() -> Self {
        Self { back: "../middara-back".into(), front: "../middara-client".into() }
    }
}

impl Default for Pi {
    fn default() -> Self {
        Self {
            user: String::new(),
            host: String::new(),
            dir: "/mnt/usb/middara-app".into(),
            compose_project: "middara-v2".into(),
        }
    }
}

impl Default for LocalDb {
    fn default() -> Self {
        Self {
            container: "local-middara-db-local-1".into(),
            user: "middara_user".into(),
            name: "middara".into(),
        }
    }
}

impl Default for RemoteBackup {
    fn default() -> Self {
        Self {
            container: "middara-db-backup".into(),
            latest_link: "/backup/latest-pgsql_middara_middara-db".into(),
        }
    }
}

impl Default for BackendCfg {
    fn default() -> Self {
        Self { container: "spring-backend".into() }
    }
}

impl Default for HealthCfg {
    fn default() -> Self {
        Self { upload_log: "/var/log/rclone-backup.log".into(), cert_dir: "certs".into() }
    }
}

impl Default for DockerCfg {
    fn default() -> Self {
        Self {
            desktop_path: PathBuf::from(r"C:\Program Files\Docker\Docker\Docker Desktop.exe"),
            start_timeout_secs: 180,
            proxy: None,
        }
    }
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let root = find_project_root().ok_or_else(|| {
            "Dossier du projet introuvable : aucun dossier parent de l'exécutable ou du dossier \
             courant ne contient docker-compose.yml et deploy.toml."
                .to_string()
        })?;
        let path = root.join("deploy.toml");
        let mut cfg = if path.is_file() {
            let txt = std::fs::read_to_string(&path)
                .map_err(|e| format!("Lecture de {} impossible : {e}", path.display()))?;
            let mut c: Config = toml::from_str(&txt)
                .map_err(|e| format!("Erreur dans {} : {e}", path.display()))?;
            c.source = Some(path);
            c
        } else {
            Config::default()
        };
        cfg.project_dir = root;
        cfg.load_env()?;
        Ok(cfg)
    }

    /// Adresse du Pi et proxy, lus dans `.env.local`. `.env` ne sert qu'a docker-compose.yml sur le
    /// Pi, mais doit etre rempli avant de deployer. Le mode demo se passe des deux.
    fn load_env(&mut self) -> Result<(), String> {
        if crate::runner::demo_mode() {
            self.pi.user = "demo".into();
            self.pi.host = "raspberrypi.exemple.ts.net".into();
            return Ok(());
        }
        let local = self.read_env(LOCAL_ENV_FILE, &LOCAL_ENV_KEYS)?;
        self.read_env(ENV_FILE, &ENV_KEYS)?;
        let get = |k: &str| local.get(k).cloned().unwrap_or_default();
        self.pi.user = get("PI_USER");
        self.pi.host = get("PI_HOST");
        self.docker.proxy = Some(get(PROXY_KEY)).filter(|p| !p.is_empty());
        Ok(())
    }

    /// Lit un fichier de cles a la racine du projet ; celles de `required` doivent etre remplies.
    fn read_env(&self, file: &str, required: &[&str]) -> Result<HashMap<String, String>, String> {
        let path = self.path(file);
        let txt = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "Lecture de {} impossible : {e}. Copiez {file}.example en {file}, puis remplissez-le.",
                path.display()
            )
        })?;
        let env = parse_env(&txt);
        let missing: Vec<&str> =
            required.iter().copied().filter(|k| env.get(*k).is_none_or(String::is_empty)).collect();
        if !missing.is_empty() {
            return Err(format!("À remplir dans {} : {}.", path.display(), missing.join(", ")));
        }
        Ok(env)
    }

    pub fn back_dir(&self) -> PathBuf {
        self.source_dir(&self.sources.back)
    }

    pub fn front_dir(&self) -> PathBuf {
        self.source_dir(&self.sources.front)
    }

    /// Chemin absolu sans `..` (journal plus lisible).
    fn source_dir(&self, dir: &Path) -> PathBuf {
        let full = self.project_dir.join(dir);
        std::path::absolute(&full).unwrap_or(full)
    }

    /// Dossier des certificats sur le Pi.
    pub fn cert_dir(&self) -> String {
        let d = &self.health.cert_dir;
        if d.starts_with('/') { d.clone() } else { format!("{}/{d}", self.pi.dir.trim_end_matches('/')) }
    }

    /// `user@host`
    pub fn target(&self) -> String {
        format!("{}@{}", self.pi.user, self.pi.host)
    }

    /// `user@host` pour l'en-tete : un nom de domaine (Tailscale) est reduit a sa premiere partie.
    pub fn short_target(&self) -> String {
        let host = &self.pi.host;
        let short = match host.split_once('.') {
            Some((name, _)) if host.parse::<std::net::IpAddr>().is_err() => name,
            _ => host,
        };
        format!("{}@{short}", self.pi.user)
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.project_dir.join(rel)
    }
}

/// Lignes `CLE=valeur` ; commentaires ignores, guillemets autour de la valeur retires.
fn parse_env(txt: &str) -> HashMap<String, String> {
    txt.trim_start_matches('\u{feff}')
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            let v = v.trim();
            let quoted = ['"', '\''].iter().find_map(|&q| v.strip_prefix(q)?.strip_suffix(q));
            let v = quoted.unwrap_or_else(|| v.split(" #").next().unwrap_or("").trim_end());
            (k.trim().to_string(), v.to_string())
        })
        .collect()
}

fn is_project_root(dir: &Path) -> bool {
    dir.join("docker-compose.yml").is_file() && dir.join("deploy.toml").is_file()
}

/// Remonte depuis le dossier de l'exe puis depuis le dossier courant.
fn find_project_root() -> Option<PathBuf> {
    let mut starts = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        starts.push(dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    starts
        .iter()
        .flat_map(|s| s.ancestors())
        .find(|d| is_project_root(d))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file() {
        let env = parse_env("# PI_USER=non\r\nPI_USER = pi\r\nDB_PASSWORD='a=b #c'\r\nPI_HOST=h # note\r\nVIDE=\r\n");
        assert_eq!(env["PI_USER"], "pi");
        assert_eq!(env["DB_PASSWORD"], "a=b #c");
        assert_eq!(env["PI_HOST"], "h");
        assert_eq!(env["VIDE"], "");
        assert_eq!(env.len(), 4);
    }

    /// Chaque modele versionne declare exactement les cles de son fichier, sans aucune valeur :
    /// rien de propre a ce PC dans `.env`, envoye sur le Pi.
    #[test]
    fn env_examples_are_complete_and_empty() {
        let local: Vec<&str> = LOCAL_ENV_KEYS.into_iter().chain([PROXY_KEY]).collect();
        for (example, keys) in [
            (include_str!("../.env.example"), ENV_KEYS.to_vec()),
            (include_str!("../.env.local.example"), local),
        ] {
            let env = parse_env(example);
            assert_eq!(env.len(), keys.len());
            for k in keys {
                assert_eq!(env.get(k).map(String::as_str), Some(""), "{k}");
            }
        }
    }

    #[test]
    fn short_target() {
        let mut cfg = Config::default();
        cfg.pi.user = "pi".into();
        for (host, short) in [
            ("192.168.0.10", "pi@192.168.0.10"),
            ("middara.tail0000.ts.net", "pi@middara"),
            ("raspberrypi", "pi@raspberrypi"),
        ] {
            cfg.pi.host = host.into();
            assert_eq!(cfg.short_target(), short);
        }
    }
}
