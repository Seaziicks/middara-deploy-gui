//! Les etapes de deploy.bat, executees dans un thread et rapportees a l'UI.

use crate::config::{Config, ENV_FILE};
use crate::exec::{fmt_bytes, fmt_secs, Exec, LogKind, LogLine, Logger, Sink, Source, CANCELLED};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    BuildBack,
    FreePort,
    NpmInstall,
    BuildFront,
    ImageBack,
    ImageFront,
    Export,
    Transfer,
    RemoteLoad,
    Restart,
    Cleanup,
    DbDump,
    DbFetch,
    DbRestore,
}

impl StepKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::BuildBack => "Compilation backend (Gradle)",
            Self::FreePort => "Libération du port Angular",
            Self::NpmInstall => "Dépendances npm",
            Self::BuildFront => "Compilation frontend (Angular)",
            Self::ImageBack => "Image Docker backend (ARM64)",
            Self::ImageFront => "Image Docker frontend (ARM64)",
            Self::Export => "Export des images (.tar)",
            Self::Transfer => "Transfert vers le Raspberry Pi",
            Self::RemoteLoad => "Chargement des images sur le Pi",
            Self::Restart => "Redémarrage des services",
            Self::Cleanup => "Nettoyage des fichiers .tar",
            Self::DbDump => "Dump de la base de prod",
            Self::DbFetch => "Rapatriement + contrôle du dump",
            Self::DbRestore => "Restauration de la base locale",
        }
    }

    pub fn is_db(self) -> bool {
        matches!(self, Self::DbDump | Self::DbFetch | Self::DbRestore)
    }

    /// Premiere etape d'un groupe a joindre le Pi : sa connexion est verifiee avant.
    fn opens_pi(self) -> bool {
        matches!(self, Self::Transfer | Self::DbDump)
    }

    /// Groupe d'affichage dans la timeline.
    pub fn phase(self) -> &'static str {
        match self {
            Self::BuildBack
            | Self::FreePort
            | Self::NpmInstall
            | Self::BuildFront
            | Self::ImageBack
            | Self::ImageFront => "BUILD",
            Self::Export | Self::Transfer | Self::RemoteLoad | Self::Restart | Self::Cleanup => {
                "LIVRAISON"
            }
            Self::DbDump | Self::DbFetch | Self::DbRestore => "BASE DE DONNÉES",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Pending,
    Running,
    Done,
    Failed,
}

/// Avancement de la copie d'un fichier (export, transfert, dump).
#[derive(Clone)]
pub struct FileProgress {
    pub name: String,
    pub done: u64,
    /// 0 = inconnu.
    pub total: u64,
    /// Total estime (taille d'image Docker) plutot qu'exact.
    pub approx: bool,
    /// Debit instantane, octets par seconde.
    pub rate: f64,
    pub elapsed: Duration,
    pub state: FileState,
}

impl FileProgress {
    pub fn fraction(&self) -> Option<f32> {
        if self.state == FileState::Done {
            return Some(1.0);
        }
        (self.total > 0).then(|| (self.done as f64 / self.total as f64).min(1.0) as f32)
    }

    pub fn eta(&self) -> Option<Duration> {
        (self.state == FileState::Running && self.total > self.done && self.rate > 1.0)
            .then(|| Duration::from_secs_f64((self.total - self.done) as f64 / self.rate))
    }

    /// Debit moyen depuis le debut de la copie.
    pub fn avg_rate(&self) -> f64 {
        self.done as f64 / self.elapsed.as_secs_f64().max(0.001)
    }
}

/// Totaux d'un ensemble de fichiers : (copie, total connu, debit moyen global).
pub fn files_summary(files: &[FileProgress]) -> (u64, u64, Duration) {
    let done = files.iter().map(|f| f.done).sum();
    let total = files.iter().map(|f| f.total.max(f.done)).sum();
    let elapsed = files.iter().map(|f| f.elapsed).sum();
    (done, total, elapsed)
}

#[derive(Clone)]
pub enum StepState {
    Pending,
    Running(Instant),
    Done(Duration, Option<String>),
    Skipped(String),
    Warning(String),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub back: bool,
    pub front: bool,
    pub db_sync: bool,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        !self.back && !self.front && !self.db_sync
    }

    pub fn steps(&self) -> Vec<StepKind> {
        use StepKind::*;
        let mut s = Vec::new();
        if self.back {
            s.push(BuildBack);
        }
        if self.front {
            s.extend([FreePort, NpmInstall, BuildFront]);
        }
        if self.back {
            s.push(ImageBack);
        }
        if self.front {
            s.push(ImageFront);
        }
        if self.back || self.front {
            s.extend([Export, Transfer, RemoteLoad, Restart, Cleanup]);
        }
        if self.db_sync {
            s.extend([DbDump, DbFetch, DbRestore]);
        }
        s
    }

    /// Services docker compose deployes.
    fn services(&self) -> String {
        let mut services = Vec::new();
        if self.back {
            services.push("backend");
        }
        if self.front {
            services.push("frontend");
        }
        services.join(" ")
    }

    /// Commandes docker compose de l'etape `Restart`.
    fn restart_commands(&self) -> [String; 2] {
        // Sans le backend dans le plan, les conteneurs existants (backend, DB) ne sont jamais
        // recrees, meme si .env, docker-compose.yml ou leur image ont change : `up` le ferait, et
        // couperait le backend. Ces changements attendent le prochain deploiement du backend.
        let others = if self.back { "" } else { "--no-recreate " };
        [
            // --no-deps : seulement les services deployes, sans ceux dont ils dependent
            format!("up -d --no-deps --force-recreate {}", self.services()),
            // Demarre les autres services s'ils ne tournent pas.
            format!("up -d {others}--remove-orphans"),
        ]
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.back {
            parts.push("backend");
        }
        if self.front {
            parts.push("frontend");
        }
        if self.db_sync {
            parts.push("synchro DB");
        }
        parts.join(" + ")
    }
}

pub enum Outcome {
    Success,
    SuccessWithWarning(String),
    DbSyncFailed,
    Failed,
    Cancelled,
}

/// Ce que le deploiement n'arrive pas a joindre.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// Le VPN d'entreprise detourne son adresse : a couper.
    Pi,
    /// npm telecharge depuis le registre d'entreprise, injoignable sans VPN : a activer.
    Npm,
    /// Docker Desktop passe par le proxy d'entreprise, inconnu sans VPN : a activer.
    DockerHub,
}

/// Deploiement en pause : il attend que l'utilisateur active ou coupe le VPN.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// Bouton « Reprendre » attendu, sans limite de temps. `retried` : deja clique, sans succes.
    Waiting { blocked: Blocked, retried: bool },
    /// Bouton clique : nouvel essai.
    Checking(Blocked),
}

impl Pause {
    pub fn blocked(self) -> Blocked {
        match self {
            Self::Waiting { blocked, .. } | Self::Checking(blocked) => blocked,
        }
    }
}

pub enum Msg {
    Log(LogLine),
    /// None : le deploiement continue.
    Pause(Option<Pause>),
    Step(usize, StepState),
    /// Etat de tous les fichiers copies par l'etape.
    Files(usize, Vec<FileProgress>),
    Finished(Outcome, Duration),
}

enum StepResult {
    Done(Option<String>),
    Skipped(String),
    Warning(String),
}

type StepRes = Result<StepResult, String>;

pub fn spawn(
    cfg: Config,
    plan: Plan,
    tx: Sender<Msg>,
    ctx: eframe::egui::Context,
    cancel: Arc<AtomicBool>,
    resume: Arc<AtomicBool>,
) {
    let log = Logger::new(tx.clone(), ctx.clone(), Msg::Log);
    let runner = Runner {
        cfg,
        plan,
        ex: Exec { log, cancel },
        tx,
        ctx,
        dump_file: None,
        current: 0,
        files: RefCell::new(Vec::new()),
        resume,
        pi_ok: false,
    };
    std::thread::spawn(move || runner.run());
}

struct Runner {
    cfg: Config,
    plan: Plan,
    ex: Exec,
    tx: Sender<Msg>,
    ctx: eframe::egui::Context,
    /// Dump present dans /tmp du container local (a supprimer en cas d'echec).
    dump_file: Option<String>,
    /// Index de l'etape en cours.
    current: usize,
    /// Fichiers copies par l'etape en cours.
    files: RefCell<Vec<FileProgress>>,
    /// Leve par le bouton « Reprendre » pendant une pause.
    resume: Arc<AtomicBool>,
    /// Le Pi a deja repondu pendant ce deploiement.
    pi_ok: bool,
}

/// Apres le clic, duree pendant laquelle un echec immediat (nom inconnu, reseau absent) est
/// retente : Windows et Tailscale mettent quelques secondes a retablir la route sans VPN.
const PI_SETTLE: Duration = Duration::from_secs(8);

/// Attend le clic sur « Reprendre », sans limite de temps, ou l'annulation.
fn wait_resume(resume: &AtomicBool, cancel: &AtomicBool) -> Result<(), String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if resume.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Docker Hub (ou les paquets installes par un Dockerfile) injoignable, d'apres une ligne de
/// `docker buildx` ; les autres erreurs de build ne se reglent pas avec le VPN.
fn is_docker_network_error(line: &str) -> bool {
    contains_any(
        line,
        &[
            "failed to fetch oauth token",
            "failed to fetch anonymous token",
            "failed to do request",
            "no such host",
            "tls handshake timeout",
            "temporary error (try again later)", // apk
        ],
    )
}

/// Registre npm injoignable, d'apres une ligne de `npm ci`. npm 10 plante souvent dans ce cas,
/// avec pour seul message « Exit handler never called! » : la vraie cause n'est que dans son journal.
fn is_npm_network_error(line: &str) -> bool {
    contains_any(
        line,
        &[
            "exit handler never called",
            "npm error network",
            "enotfound",
            "eai_again",
            "econnreset",
            "econnrefused",
            "etimedout",
        ],
    )
}

/// `needles` en minuscules.
fn contains_any(line: &str, needles: &[&str]) -> bool {
    let line = line.to_lowercase();
    needles.iter().any(|n| line.contains(n))
}

/// npm ci seulement si l'installation est absente, inachevee ou plus vieille que package-lock.json.
/// npm n'ecrit `node_modules/.package-lock.json` qu'a la fin d'une installation reussie : le dossier
/// seul ne prouve rien, un npm ci en echec le laisse incomplet et plus recent que package-lock.json.
fn npm_ci_needed(front: &Path) -> bool {
    let mtime = |p: &str| std::fs::metadata(front.join(p)).and_then(|m| m.modified());
    match (mtime("node_modules/.package-lock.json"), mtime("package-lock.json")) {
        (Ok(installed), Ok(lock)) => lock > installed,
        _ => true,
    }
}

impl Runner {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }

    /// Declare les fichiers que l'etape va copier : (nom, taille, taille estimee ?).
    fn begin_files(&self, list: &[(String, u64, bool)]) {
        *self.files.borrow_mut() = list
            .iter()
            .map(|(name, total, approx)| FileProgress {
                name: name.clone(),
                done: 0,
                total: *total,
                approx: *approx,
                rate: 0.0,
                elapsed: Duration::ZERO,
                state: FileState::Pending,
            })
            .collect();
        self.send_files();
    }

    fn send_files(&self) {
        self.send(Msg::Files(self.current, self.files.borrow().clone()));
    }

    fn update_file(&self, idx: usize, f: impl FnOnce(&mut FileProgress)) {
        if let Some(file) = self.files.borrow_mut().get_mut(idx) {
            f(file);
        }
        self.send_files();
    }

    /// Copie le fichier n°`idx` (declare par `begin_files`) avec progression.
    /// Une ligne-barre est ajoutee au journal : elle suit la copie puis en garde la trace.
    fn copy_file(&self, idx: usize, src: Source, sink: Sink) -> Result<u64, String> {
        let name = self.files.borrow().get(idx).map(|f| f.name.clone()).unwrap_or_default();
        self.ex.log.line(LogLine { file: Some(idx), ..LogLine::new(LogKind::Transfer, name) });
        self.update_file(idx, |f| f.state = FileState::Running);
        let t0 = Instant::now();
        let result = self.ex.pump(src, sink, |done, rate| {
            self.update_file(idx, |f| {
                f.done = done;
                f.rate = rate;
                f.elapsed = t0.elapsed();
                if f.approx {
                    f.total = f.total.max(done);
                }
            });
        });
        match result {
            Ok(n) => {
                self.update_file(idx, |f| {
                    f.done = n;
                    f.state = FileState::Done;
                    f.elapsed = t0.elapsed();
                    if f.approx {
                        f.total = n; // taille reelle connue
                        f.approx = false;
                    }
                });
                Ok(n)
            }
            Err(e) => {
                self.update_file(idx, |f| f.state = FileState::Failed);
                Err(e)
            }
        }
    }

    /// Ligne de total en fin d'etape ; renvoie la note affichee dans la timeline.
    fn files_total(&self) -> String {
        let files = self.files.borrow();
        let (done, _, elapsed) = files_summary(&files);
        let n = files.len();
        let note = throughput(done, elapsed);
        self.log(
            LogKind::Ok,
            format!(
                "Σ {n} fichier{} · {} en {} · moyenne {}/s",
                if n > 1 { "s" } else { "" },
                fmt_bytes(done),
                fmt_secs(elapsed),
                fmt_bytes((done as f64 / elapsed.as_secs_f64().max(0.001)) as u64)
            ),
        );
        note
    }

    fn log(&self, kind: LogKind, text: impl Into<String>) {
        self.ex.log.log(kind, text);
    }

    fn run(mut self) {
        let t0 = Instant::now();
        let steps = self.plan.steps();
        self.log(LogKind::Info, format!("🚀 Déploiement : {}", self.plan.describe()));
        self.log(
            LogKind::Info,
            format!("Projet : {}", self.cfg.project_dir.display()),
        );

        let mut warning: Option<String> = None;
        let mut db_failed = false;
        let mut skip_db: Option<String> = None;

        for (i, &step) in steps.iter().enumerate() {
            if step.is_db()
                && let Some(reason) = &skip_db
            {
                self.send(Msg::Step(i, StepState::Skipped(reason.clone())));
                continue;
            }
            let start = Instant::now();
            self.current = i;
            self.send(Msg::Step(i, StepState::Running(start)));

            match self.exec_step(step) {
                Ok(StepResult::Done(note)) => {
                    self.send(Msg::Step(i, StepState::Done(start.elapsed(), note)));
                }
                Ok(StepResult::Skipped(reason)) => {
                    self.log(LogKind::Info, format!("⏭ {reason}"));
                    self.send(Msg::Step(i, StepState::Skipped(reason)));
                }
                Ok(StepResult::Warning(reason)) => {
                    self.log(LogKind::Warn, format!("⚠ {reason}"));
                    self.send(Msg::Step(i, StepState::Warning(reason.clone())));
                    if step.is_db() {
                        skip_db = Some("Synchronisation annulée".into());
                    }
                    warning = Some(reason);
                }
                Err(e) if e == CANCELLED => {
                    self.log(LogKind::Warn, "■ Déploiement annulé.");
                    self.send(Msg::Step(i, StepState::Failed(e)));
                    self.cleanup_local_dump();
                    self.send(Msg::Finished(Outcome::Cancelled, t0.elapsed()));
                    return;
                }
                Err(e) => {
                    self.log(LogKind::Err, format!("✖ {e}"));
                    self.send(Msg::Step(i, StepState::Failed(e)));
                    if step.is_db() {
                        db_failed = true;
                        skip_db = Some("Étape précédente en échec".into());
                        self.cleanup_local_dump();
                        continue;
                    }
                    self.log(
                        LogKind::Err,
                        "❌ ERREUR : arrêt du déploiement pour éviter un déploiement corrompu.",
                    );
                    self.send(Msg::Finished(Outcome::Failed, t0.elapsed()));
                    return;
                }
            }
        }

        let outcome = if db_failed {
            self.log(
                LogKind::Err,
                "❌ Le déploiement est OK, mais la génération ou la restauration du dump a échoué. \
                 Les sauvegardes de prod ne sont peut-être pas restaurables : à vérifier !",
            );
            Outcome::DbSyncFailed
        } else if let Some(w) = warning {
            self.log(LogKind::Ok, "✅ Terminé (avec avertissement).");
            Outcome::SuccessWithWarning(w)
        } else {
            self.log(LogKind::Ok, "✅ Déploiement terminé avec succès !");
            Outcome::Success
        };
        self.send(Msg::Finished(outcome, t0.elapsed()));
    }

    /// Verifie que le Pi repond en ssh ; sinon met le deploiement en pause jusqu'au clic sur
    /// « Reprendre », autant de fois qu'il le faut. Rien n'a encore ete envoye.
    fn await_pi(&self) -> Result<(), String> {
        self.log(LogKind::Info, "🔌 Vérification de la connexion au Pi");
        if self.pi_answers(false)? {
            return Ok(());
        }
        let mut retried = false;
        loop {
            self.pause(Blocked::Pi, retried)?;
            let clicked = Instant::now();
            loop {
                if self.pi_answers(true)? {
                    self.log(LogKind::Ok, "✔ Le Pi répond, le déploiement continue");
                    self.send(Msg::Pause(None));
                    return Ok(());
                }
                if clicked.elapsed() >= PI_SETTLE {
                    break;
                }
                self.ex.sleep(Duration::from_secs(2))?;
            }
            retried = true;
        }
    }

    /// Met le deploiement en pause jusqu'au clic sur « Reprendre » ; Err s'il est annule.
    /// L'appelant reessaie, puis envoie `Msg::Pause(None)` ou remet en pause.
    fn pause(&self, blocked: Blocked, retried: bool) -> Result<(), String> {
        self.log(
            LogKind::Warn,
            match blocked {
                Blocked::Pi => "⏸ Pi injoignable : coupez le VPN d'entreprise, puis cliquez sur « Reprendre ».",
                Blocked::Npm => {
                    "⏸ Registre npm injoignable : activez le VPN d'entreprise, puis cliquez sur « Reprendre »."
                }
                Blocked::DockerHub => {
                    "⏸ Docker Hub injoignable : activez le VPN d'entreprise, puis cliquez sur « Reprendre »."
                }
            },
        );
        self.resume.store(false, Ordering::Relaxed);
        self.send(Msg::Pause(Some(Pause::Waiting { blocked, retried })));
        wait_resume(&self.resume, &self.ex.cancel)?;
        self.send(Msg::Pause(Some(Pause::Checking(blocked))));
        self.log(LogKind::Info, "▶ Reprise demandée : nouvel essai");
        Ok(())
    }

    /// Lance `cmd` ; s'il echoue a cause du reseau (d'apres ses lignes), pause puis nouvel essai,
    /// autant de fois qu'il le faut. Toute autre erreur est renvoyee.
    fn run_or_pause(
        &self,
        blocked: Blocked,
        is_network_error: fn(&str) -> bool,
        cmd: impl Fn() -> Command,
    ) -> Result<(), String> {
        let mut retried = false;
        loop {
            let network = Arc::new(AtomicBool::new(false));
            let ex = Exec {
                log: self.ex.log.tap({
                    let network = network.clone();
                    move |line| {
                        if is_network_error(&line.text) {
                            network.store(true, Ordering::Relaxed);
                        }
                    }
                }),
                cancel: self.ex.cancel.clone(),
            };
            match ex.run(cmd()) {
                Err(e) if e != CANCELLED && network.load(Ordering::Relaxed) => {
                    self.pause(blocked, retried)?;
                    self.send(Msg::Pause(None)); // la commande qui repart se suit dans le journal
                    retried = true;
                }
                r => return r,
            }
        }
    }

    /// Connexion ssh d'essai ; Err seulement si le deploiement est annule.
    fn pi_answers(&self, resumed: bool) -> Result<bool, String> {
        if demo_mode() {
            // la demo montre la pause une fois
            self.ex.sleep(Duration::from_millis(1200))?;
            return Ok(resumed);
        }
        match self.ex.run(self.ssh("exit")) {
            Ok(()) => Ok(true),
            Err(e) if e == CANCELLED => Err(e),
            Err(_) => Ok(false),
        }
    }

    fn exec_step(&mut self, step: StepKind) -> StepRes {
        if step.opens_pi() && !self.pi_ok {
            self.await_pi()?;
            self.pi_ok = true;
        }
        if demo_mode() {
            return self.demo_step(step);
        }
        match step {
            StepKind::BuildBack => self.build_back(),
            StepKind::FreePort => self.free_port(),
            StepKind::NpmInstall => self.npm_install(),
            StepKind::BuildFront => self.build_front(),
            StepKind::ImageBack => self.docker_build(
                "middara-backend:latest",
                &self.cfg.back_dir(),
                &[],
            ),
            StepKind::ImageFront => self.docker_build(
                "middara-frontend:latest",
                &self.cfg.front_dir(),
                &["--no-cache", "--pull"],
            ),
            StepKind::Export => self.export(),
            StepKind::Transfer => self.transfer(),
            StepKind::RemoteLoad => self.remote_load(),
            StepKind::Restart => self.restart(),
            StepKind::Cleanup => self.cleanup(),
            StepKind::DbDump => self.db_dump(),
            StepKind::DbFetch => self.db_fetch(),
            StepKind::DbRestore => self.db_restore(),
        }
    }

    // ---------- helpers ----------

    fn root(&self) -> PathBuf {
        self.cfg.project_dir.clone()
    }

    fn cmd(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut c = Command::new(program);
        c.args(args).current_dir(self.root());
        c
    }

    fn ssh(&self, remote: &str) -> Command {
        self.cmd(
            "ssh",
            &["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", &self.cfg.target(), remote],
        )
    }

    fn remote_compose(&self, args: &str) -> Command {
        self.ssh(&format!(
            "cd {} && docker compose -p {} {args}",
            self.cfg.pi.dir, self.cfg.pi.compose_project
        ))
    }

    fn tars(&self) -> Vec<(&'static str, &'static str)> {
        let mut v = Vec::new();
        if self.plan.back {
            v.push(("backend.tar", "middara-backend:latest"));
        }
        if self.plan.front {
            v.push(("frontend.tar", "middara-frontend:latest"));
        }
        v
    }

    /// Erreur d'annulation propagee, toute autre erreur remplacee par `default`.
    fn or_default(&self, r: Result<String, String>) -> Result<String, String> {
        match r {
            Err(e) if e == CANCELLED => Err(e),
            Err(_) => Ok(String::new()),
            ok => ok,
        }
    }

    // ---------- etapes ----------

    fn build_back(&self) -> StepRes {
        let dir = self.cfg.back_dir();
        let mut c = Command::new(dir.join("gradlew.bat"));
        c.args([":rest-api:bootJar", "--console=plain"]).current_dir(&dir);
        self.ex.run(c)?;
        Ok(StepResult::Done(None))
    }

    fn free_port(&self) -> StepRes {
        let angular = self.cfg.front_dir().join("angular.json");
        let Ok(txt) = std::fs::read_to_string(&angular) else {
            return Ok(StepResult::Skipped(format!(
                "{} introuvable",
                angular.display()
            )));
        };
        let json: serde_json::Value = serde_json::from_str(&txt)
            .map_err(|e| format!("angular.json illisible : {e}"))?;
        let port = json["projects"]["middara-frontend"]["architect"]["serve"]["options"]["port"]
            .as_u64()
            .unwrap_or(4200);
        self.log(LogKind::Info, format!("📍 Port détecté : {port}"));

        let pids = self.listening_pids(port)?;
        if pids.is_empty() {
            return Ok(StepResult::Done(Some(format!("port {port} déjà libre"))));
        }
        for pid in &pids {
            self.log(LogKind::Info, format!("🛑 Arrêt du processus PID {pid} sur le port {port}"));
            let _ = self.or_default(
                self.ex.capture_quiet(self.cmd("taskkill", &["/F", "/PID", &pid.to_string()])),
            )?;
        }
        for attempt in 1..=5 {
            self.ex.sleep(Duration::from_secs(1))?;
            if self.listening_pids(port)?.is_empty() {
                return Ok(StepResult::Done(Some(format!("port {port} libéré"))));
            }
            self.log(LogKind::Info, format!("   … toujours actif, tentative {attempt}/5"));
        }
        Err(format!("Impossible de fermer le processus sur le port {port}"))
    }

    fn listening_pids(&self, port: u64) -> Result<Vec<u32>, String> {
        let out = self.ex.capture_quiet(self.cmd("netstat", &["-aon"]))?;
        let suffix = format!(":{port}");
        let mut pids: Vec<u32> = out
            .lines()
            .filter_map(|l| {
                let t: Vec<&str> = l.split_whitespace().collect();
                (t.len() >= 5 && t[3] == "LISTENING" && t[1].ends_with(&suffix))
                    .then(|| t[4].parse().ok())
                    .flatten()
            })
            .filter(|&p| p != 0)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }

    fn npm_install(&self) -> StepRes {
        let dir = self.cfg.front_dir();
        if !npm_ci_needed(&dir) {
            return Ok(StepResult::Skipped("node_modules à jour, npm ci ignoré".into()));
        }
        self.run_or_pause(Blocked::Npm, is_npm_network_error, || {
            let mut c = Command::new("npm.cmd");
            c.arg("ci").current_dir(&dir);
            c
        })?;
        Ok(StepResult::Done(Some("npm ci".into())))
    }

    fn build_front(&self) -> StepRes {
        let mut c = Command::new("npm.cmd");
        c.args(["run", "build"]).current_dir(self.cfg.front_dir());
        self.ex.run(c)?;
        Ok(StepResult::Done(None))
    }

    fn docker_build(&self, tag: &str, dir: &Path, extra: &[&str]) -> StepRes {
        let dockerfile = dir.join("Dockerfile").display().to_string();
        let dir = dir.display().to_string();
        let mut args = vec![
            "buildx", "build", "--platform", "linux/arm64", "-t", tag, "--load", "--progress=plain",
        ];
        args.extend_from_slice(extra);
        args.extend(["-f", &dockerfile, &dir]);
        self.run_or_pause(Blocked::DockerHub, is_docker_network_error, || self.buildx(&args))?;
        Ok(StepResult::Done(None))
    }

    /// Commande `docker buildx`, avec le proxy d'entreprise s'il est joignable.
    fn buildx(&self, args: &[&str]) -> Command {
        let mut c = self.cmd("docker", args);
        // buildx s'authentifie lui-meme aupres de Docker Hub, sans le proxy de Docker Desktop : le
        // VPN d'entreprise coupe cette connexion directe.
        if let Some(proxy) = &self.cfg.docker.proxy {
            if crate::docker::proxy_reachable(proxy) {
                self.log(LogKind::Info, "🌐 Proxy d'entreprise joignable : utilisé pour ce build");
                c.env("HTTPS_PROXY", proxy);
            } else {
                self.log(LogKind::Info, "🌐 Proxy d'entreprise injoignable : build en connexion directe");
            }
        }
        c
    }

    /// `docker save image` -> fichier .tar, avec progression (total estime par la
    /// taille de l'image, le .tar non compresse en est tres proche).
    fn export(&self) -> StepRes {
        let tars = self.tars();
        let mut sizes = Vec::new();
        for (_, image) in &tars {
            let size = self.or_default(self.ex.capture_quiet(self.cmd(
                "docker",
                &["image", "inspect", "-f", "{{.Size}}", image],
            )))?;
            sizes.push(size.trim().parse::<u64>().unwrap_or(0));
        }
        let list: Vec<_> = tars.iter().zip(&sizes).map(|((f, _), s)| (f.to_string(), *s, true)).collect();
        self.begin_files(&list);
        for (i, (file, image)) in tars.into_iter().enumerate() {
            self.copy_file(
                i,
                Source::Cmd(self.cmd("docker", &["save", image])),
                Sink::File(self.cfg.path(file)),
            )?;
        }
        Ok(StepResult::Done(Some(self.files_total())))
    }

    /// Envoi par `ssh "cat > f.part && mv f.part f"` : progression exacte
    /// (scp n'en affiche pas hors terminal) et pas de fichier tronque en cas de coupure.
    fn transfer(&self) -> StepRes {
        let dir = &self.cfg.pi.dir;
        self.ex.run(self.ssh(&format!("mkdir -p {dir}")))?;
        let mut files: Vec<&str> = self.tars().iter().map(|(f, _)| *f).collect();
        // .env d'abord : docker-compose.yml en a besoin
        files.extend([ENV_FILE, "docker-compose.yml"]);
        let mut sizes = Vec::new();
        for f in &files {
            let meta = std::fs::metadata(self.cfg.path(f))
                .map_err(|e| format!("{f} : {e}"))?;
            sizes.push(meta.len());
        }
        let list: Vec<_> = files.iter().zip(&sizes).map(|(f, s)| (f.to_string(), *s, false)).collect();
        self.begin_files(&list);
        for (i, f) in files.iter().enumerate() {
            // .env contient des secrets : lisible par son seul proprietaire
            let umask = if *f == ENV_FILE { "umask 077; " } else { "" };
            let remote = format!("{umask}cat > {dir}/{f}.part && mv {dir}/{f}.part {dir}/{f}");
            self.copy_file(i, Source::File(self.cfg.path(f)), Sink::Cmd(self.ssh(&remote)))?;
        }
        Ok(StepResult::Done(Some(self.files_total())))
    }

    fn remote_load(&self) -> StepRes {
        for (file, _) in self.tars() {
            self.ex
                .run(self.ssh(&format!("cd {} && docker load -i {file}", self.cfg.pi.dir)))?;
        }
        Ok(StepResult::Done(None))
    }

    fn restart(&self) -> StepRes {
        let services = self.plan.services();
        for args in self.plan.restart_commands() {
            self.ex.run(self.remote_compose(&args))?;
        }
        if !self.plan.back {
            self.log(LogKind::Info, "Backend et base de prod non redémarrés : seul le front est déployé");
        }
        Ok(StepResult::Done(Some(services)))
    }

    fn cleanup(&self) -> StepRes {
        self.ex
            .run(self.ssh(&format!("cd {} && rm -f *.tar", self.cfg.pi.dir)))?;
        for (file, _) in self.tars() {
            let p = self.cfg.path(file);
            if p.exists() {
                std::fs::remove_file(&p)
                    .map_err(|e| format!("Suppression de {} impossible : {e}", p.display()))?;
            }
        }
        Ok(StepResult::Done(None))
    }

    // ---------- synchronisation DB (Prod RPi -> Local) ----------

    fn backup_exec(&self, args: &str) -> Command {
        self.ssh(&format!("docker exec {} {args}", self.cfg.remote_backup.container))
    }

    fn local_exec(&self, args: &[&str]) -> Command {
        let mut all = vec!["exec", self.cfg.local_db.container.as_str()];
        all.extend_from_slice(args);
        self.cmd("docker", &all)
    }

    fn db_dump(&mut self) -> StepRes {
        let c = &self.cfg.local_db.container;
        let running = self.or_default(self.ex.capture_quiet(self.cmd(
            "docker",
            &["inspect", "-f", "{{.State.Running}}", c],
        )))?;
        if running != "true" {
            return Ok(StepResult::Warning(format!(
                "Le container {c} n'est pas démarré : synchronisation annulée."
            )));
        }

        // Dump a la demande par middara-db-backup (meme outil/format que les sauvegardes
        // quotidiennes). backup-now applique aussi l'upload Google Drive et la retention.
        let readlink = format!("readlink {}", self.cfg.remote_backup.latest_link);
        let before = self.or_default(self.ex.capture(self.backup_exec(&readlink)))?;
        self.ex.run(self.backup_exec("backup-now"))?;
        let file = self.ex.capture(self.backup_exec(&readlink))?;
        if file.is_empty() || file == before {
            return Err(format!(
                "Aucun nouveau dump produit par {} (dernier : {before})",
                self.cfg.remote_backup.container
            ));
        }
        if !file.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch)) {
            return Err(format!("Nom de dump inattendu : {file}"));
        }
        self.log(LogKind::Info, format!("📄 Dump généré : {file}"));
        self.dump_file = Some(file.clone());
        Ok(StepResult::Done(Some(file)))
    }

    fn db_fetch(&self) -> StepRes {
        let file = self.dump_file.clone().ok_or("Aucun dump à rapatrier")?;
        let md5 = self.ex.capture(self.backup_exec(&format!("cat /backup/{file}.md5")))?;
        let md5 = md5.split_whitespace().next().unwrap_or("").to_string();
        if md5.is_empty() {
            return Err(format!("Somme md5 introuvable pour {file}"));
        }

        let size = self.or_default(
            self.ex.capture_quiet(self.backup_exec(&format!("stat -c %s /backup/{file}"))),
        )?;
        let size = size.trim().parse::<u64>().unwrap_or(0);

        // ssh ... cat /backup/<file> | docker exec -i <container> sh -c "cat > /tmp/<file>"
        let dst = self.cmd(
            "docker",
            &["exec", "-i", &self.cfg.local_db.container, "sh", "-c", &format!("cat > /tmp/{file}")],
        );
        self.begin_files(&[(file.clone(), size, false)]);
        self.copy_file(0, Source::Cmd(self.backup_exec(&format!("cat /backup/{file}"))), Sink::Cmd(dst))?;
        let note = self.files_total();

        self.ex.run(self.local_exec(&[
            "sh",
            "-c",
            &format!("echo '{md5}  /tmp/{file}' | md5sum -c - && zstd -tq /tmp/{file}"),
        ]))?;
        Ok(StepResult::Done(Some(format!("{note} · md5 + zstd OK"))))
    }

    /// Execute `f` et le relance (5 fois, toutes les 5 s) tant que la commande echoue
    /// parce que PostgreSQL repond "the database system is starting up"
    /// (container local tout juste demarre, ex. apres le lancement de Docker Desktop).
    /// Sans risque : la connexion est refusee avant que la commande ne fasse quoi que ce soit.
    fn retry_db_starting<T>(&self, f: impl Fn(&Exec) -> Result<T, String>) -> Result<T, String> {
        const RETRIES: u32 = 5;
        const DELAY: Duration = Duration::from_secs(5);
        const NEEDLE: &str = "the database system is starting up";

        let seen = Arc::new(AtomicBool::new(false));
        let ex = Exec {
            log: self.ex.log.tap({
                let seen = seen.clone();
                move |line| {
                    if line.text.to_lowercase().contains(NEEDLE) {
                        seen.store(true, Ordering::Relaxed);
                    }
                }
            }),
            cancel: self.ex.cancel.clone(),
        };

        let mut retry = 0;
        loop {
            seen.store(false, Ordering::Relaxed);
            match f(&ex) {
                Err(e) if e != CANCELLED && retry < RETRIES && seen.load(Ordering::Relaxed) => {
                    retry += 1;
                    self.log(
                        LogKind::Warn,
                        format!(
                            "⏳ PostgreSQL en cours de démarrage : nouvel essai dans {} s ({retry}/{RETRIES})",
                            DELAY.as_secs()
                        ),
                    );
                    self.ex.sleep(DELAY)?;
                }
                r => return r,
            }
        }
    }

    fn db_restore(&mut self) -> StepRes {
        let file = self.dump_file.clone().ok_or("Aucun dump à restaurer")?;
        let db = self.cfg.local_db.clone();

        self.log(LogKind::Info, format!("♻️ Recréation de la base locale {}", db.name));
        self.retry_db_starting(|ex| {
            ex.run(self.local_exec(&[
                "psql", "-q", "-v", "ON_ERROR_STOP=1", "-U", &db.user, "-d", "postgres",
                "-c", &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", db.name),
                "-c", &format!("CREATE DATABASE {} OWNER {}", db.name, db.user),
            ]))
        })?;

        // pg_dump 18 (image db-backup) -> psql/PG 18 local, transaction unique :
        // la moindre erreur fait echouer la verification.
        self.log(LogKind::Info, "📥 Restauration du dump…");
        self.retry_db_starting(|ex| {
            ex.run(self.local_exec(&[
                "sh",
                "-c",
                &format!(
                    "zstd -dcq /tmp/{file} | psql -q -1 -v ON_ERROR_STOP=1 -U {} -d {} > /dev/null",
                    db.user, db.name
                ),
            ]))
        })?;

        let count = self.retry_db_starting(|ex| {
            ex.capture(self.local_exec(&[
                "psql", "-At", "-U", &db.user, "-d", &db.name, "-c",
                "select count(*) from pg_tables where schemaname not in ('pg_catalog', 'information_schema')",
            ]))
        })?;
        let n: u64 = count.trim().parse().unwrap_or(0);
        if n == 0 {
            return Err("La base restaurée ne contient aucune table".into());
        }
        self.cleanup_local_dump();
        Ok(StepResult::Done(Some(format!("{n} tables"))))
    }

    /// Supprime le dump de /tmp du container local (hors annulation : toujours execute).
    fn cleanup_local_dump(&mut self) {
        use std::os::windows::process::CommandExt;
        if let Some(file) = self.dump_file.take() {
            let mut c = self.local_exec(&["rm", "-f", &format!("/tmp/{file}")]);
            let _ = c.creation_flags(crate::exec::CREATE_NO_WINDOW).output();
        }
    }
}

/// "512,0 Mo · 11,4 Mo/s"
fn throughput(bytes: u64, d: Duration) -> String {
    let secs = d.as_secs_f64().max(0.001);
    format!("{} · {}/s", fmt_bytes(bytes), fmt_bytes((bytes as f64 / secs) as u64))
}

// ---------- Mode demo (`deploy-gui.exe --demo`) ----------
// Simule un deploiement complet sans lancer aucune commande : sert a verifier l'interface.

pub fn demo_mode() -> bool {
    std::env::args().any(|a| a == "--demo")
}

impl Runner {
    fn demo_out(&self, lines: &[&str], pause_ms: u64) -> Result<(), String> {
        let mut parser = crate::ansi::Parser::default();
        for l in lines {
            let (text, spans) = parser.parse(l);
            self.ex.log.line(LogLine { spans, ..LogLine::new(LogKind::Out, text) });
            self.ex.sleep(Duration::from_millis(pause_ms))?;
        }
        Ok(())
    }

    fn demo_copy(&self, files: &[(&str, u64)], approx: bool) -> Result<String, String> {
        // taille estimee un peu fausse en mode approx, comme avec `docker image inspect`
        let list: Vec<_> = files
            .iter()
            .map(|(n, s)| (n.to_string(), if approx { s * 96 / 100 } else { *s }, approx))
            .collect();
        self.begin_files(&list);
        for (i, (name, size)) in files.iter().enumerate() {
            self.ex.log.line(LogLine { file: Some(i), ..LogLine::new(LogKind::Transfer, *name) });
            self.update_file(i, |f| f.state = FileState::Running);
            let t0 = Instant::now();
            let mut done = 0;
            while done < *size {
                self.ex.sleep(Duration::from_millis(100))?;
                let rate = 44.0e6 + 12.0e6 * (t0.elapsed().as_secs_f64() * 1.7).sin();
                done = (done + (rate / 10.0) as u64).min(*size);
                self.update_file(i, |f| {
                    f.done = done;
                    f.rate = rate;
                    f.elapsed = t0.elapsed();
                    if f.approx {
                        f.total = f.total.max(done);
                    }
                });
            }
            self.update_file(i, |f| {
                f.state = FileState::Done;
                f.total = *size;
                f.approx = false;
                f.elapsed = t0.elapsed();
            });
        }
        Ok(self.files_total())
    }

    fn demo_step(&self, step: StepKind) -> StepRes {
        use StepKind::*;
        let cmd = |s: &str| self.log(LogKind::Cmd, s);
        match step {
            BuildBack => {
                cmd(r"D:\Projects\middara\middara-back\gradlew.bat :rest-api:bootJar --console=plain");
                self.demo_out(&[
                    "> Task :domain:compileJava UP-TO-DATE",
                    "> Task :rest-api:compileJava",
                    "warning: [deprecation] getId() in Entity has been deprecated",
                    "> Task :rest-api:processResources",
                    "> Task :rest-api:bootJar",
                    "",
                    "BUILD SUCCESSFUL in 31s",
                    "7 actionable tasks: 4 executed, 3 up-to-date",
                ], 250)?;
                Ok(StepResult::Done(None))
            }
            FreePort => {
                self.log(LogKind::Info, "📍 Port détecté : 4888");
                cmd("netstat -aon");
                Ok(StepResult::Done(Some("port 4888 déjà libre".into())))
            }
            NpmInstall => {
                cmd("npm.cmd ci");
                self.demo_out(&["npm error Exit handler never called!"], 600)?;
                // la demo montre la pause une fois
                self.pause(Blocked::Npm, false)?;
                self.send(Msg::Pause(None));
                self.demo_out(&["added 1012 packages in 21s"], 600)?;
                Ok(StepResult::Done(Some("npm ci".into())))
            }
            BuildFront => {
                cmd("npm.cmd run build");
                self.demo_out(&[
                    "> middara-frontend@0.0.0 build",
                    "> ng build",
                    "\x1b[1m\x1b[33m▲ \x1b[43;1m\x1b[30m WARNING \x1b[0m \x1b[1mbundle initial exceeded maximum budget.\x1b[0m",
                    "\x1b[1mInitial chunk files\x1b[22m   \x1b[2m| \x1b[22m\x1b[1mNames\x1b[22m         \x1b[2m| \x1b[22m \x1b[1mRaw size\x1b[22m",
                    "\x1b[32mmain-6XQZ3K2B.js\x1b[39m      \x1b[2m| \x1b[22m\x1b[2mmain\x1b[22m          \x1b[2m| \x1b[22m\x1b[36m 812.40 kB\x1b[39m",
                    "\x1b[32mstyles-5INURTSO.css\x1b[39m   \x1b[2m| \x1b[22m\x1b[2mstyles\x1b[22m        \x1b[2m| \x1b[22m\x1b[36m  96.12 kB\x1b[39m",
                    "Application bundle generation complete. [24.712 seconds]",
                    "Output location: [4mD:/Projects/middara/middara-client/dist/middara-frontend[24m",
                ], 300)?;
                Ok(StepResult::Done(None))
            }
            ImageBack | ImageFront => {
                let name = if step == ImageBack { "backend" } else { "frontend" };
                cmd(&format!("docker buildx build --platform linux/arm64 -t middara-{name}:latest --load --progress=plain ..."));
                if step == ImageBack {
                    // la demo montre la pause une fois
                    self.demo_out(&["ERROR: failed to solve: nginx:alpine: failed to do request: no such host"], 600)?;
                    self.pause(Blocked::DockerHub, false)?;
                    self.send(Msg::Pause(None));
                }
                self.demo_out(&[
                    "#0 building with \"desktop-linux\" instance using docker driver",
                    "#1 [internal] load build definition from Dockerfile",
                    "#1 transferring dockerfile: 510B 0.1s done",
                    "#1 DONE 0.5s",
                    "#5 [1/5] FROM docker.io/library/nginx:alpine@sha256:0563c36f94a6d3ec",
                    "#5 CACHED",
                    "#6 [2/5] RUN apk add --no-cache dos2unix",
                    "#6 6.739 OK: 59.5 MiB in 73 packages",
                    "#6 DONE 9.0s",
                    "#10 exporting to image",
                    "#10 naming to docker.io/library/middara-frontend:latest 0.1s done",
                    "#10 DONE 9.4s",
                ], 180)?;
                Ok(StepResult::Done(None))
            }
            Export => {
                cmd("docker save middara-backend:latest");
                let note = self.demo_copy(&[("backend.tar", 412_000_000), ("frontend.tar", 61_000_000)], true)?;
                Ok(StepResult::Done(Some(note)))
            }
            Transfer => {
                cmd("ssh -o BatchMode=yes demo@raspberrypi \"mkdir -p /mnt/usb/middara-app\"");
                let note = self.demo_copy(
                    &[("backend.tar", 412_000_000), ("frontend.tar", 61_000_000), (".env", 900), ("docker-compose.yml", 3_068)],
                    false,
                )?;
                Ok(StepResult::Done(Some(note)))
            }
            RemoteLoad => {
                self.demo_out(&["Loaded image: middara-backend:latest", "Loaded image: middara-frontend:latest"], 600)?;
                Ok(StepResult::Done(None))
            }
            Restart => {
                self.demo_out(&[
                    " Container middara-backend  Recreate",
                    " Container middara-backend  Recreated",
                    " Container middara-backend  Starting",
                    " Container middara-backend  Started",
                ], 400)?;
                Ok(StepResult::Done(Some("backend frontend".into())))
            }
            Cleanup => Ok(StepResult::Done(None)),
            DbDump => {
                self.demo_out(&["** [db-backup] Backup started", "** [db-backup] Backup of pgsql_middara completed"], 800)?;
                self.log(LogKind::Info, "📄 Dump généré : pgsql_middara_middara-db_20261119-201500.sql.zst");
                Ok(StepResult::Done(Some("pgsql_middara_middara-db_20261119-201500.sql.zst".into())))
            }
            DbFetch => {
                let note = self.demo_copy(&[("pgsql_middara_middara-db_20261119-201500.sql.zst", 18_400_000)], false)?;
                self.demo_out(&["/tmp/pgsql_middara_middara-db_20261119-201500.sql.zst: OK"], 200)?;
                Ok(StepResult::Done(Some(note)))
            }
            DbRestore => {
                self.ex.sleep(Duration::from_millis(1500))?;
                Ok(StepResult::Done(Some("42 tables".into())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_ends_on_resume_or_cancel() {
        let (resume, cancel) = (AtomicBool::new(true), AtomicBool::new(false));
        assert_eq!(wait_resume(&resume, &cancel), Ok(()));
        assert!(!resume.load(Ordering::Relaxed), "un clic ne sert qu'une fois");
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(wait_resume(&resume, &cancel), Err(CANCELLED.to_string()));
    }

    #[test]
    fn docker_network_errors() {
        for line in [
            // sans VPN : Docker Desktop cherche le proxy d'entreprise
            "#2 ERROR: failed to do request: Head \"https://registry-1.docker.io/v2/library/nginx/manifests/alpine\": \
             connecting to proxy.exemple.local:8080: dial tcp: lookup proxy.exemple.local: no such host",
            // avec VPN, sans BUILD_PROXY : connexion directe coupee
            "ERROR: failed to build: failed to solve: failed to fetch oauth token: Post \"https://auth.docker.io/token\": \
             wsarecv: An existing connection was forcibly closed by the remote host.",
            "#6 5.1 WARNING: fetching https://dl-cdn.alpinelinux.org/alpine/v3.22/main: temporary error (try again later)",
        ] {
            assert!(is_docker_network_error(line), "{line}");
        }
        for line in [
            "ERROR: failed to build: failed to solve: process \"/bin/sh -c dos2unix x\" did not complete successfully: exit code: 1",
            "ERROR: failed to calculate checksum of ref: \"/dist/middara-frontend/browser\": not found",
            "#10 exporting to image",
        ] {
            assert!(!is_docker_network_error(line), "{line}");
        }
    }

    #[test]
    fn npm_network_errors() {
        for line in [
            "npm error Exit handler never called!", // npm 10.9 sans VPN
            "npm error code ENOTFOUND",
            "npm error network request to https://registre.exemple.local/rxjs failed, reason: read ECONNRESET",
        ] {
            assert!(is_npm_network_error(line), "{line}");
        }
        for line in [
            "npm error `npm ci` can only install packages when your package.json and package-lock.json are in sync.",
            "npm error code ERESOLVE",
            "npm warn deprecated glob@7.2.3: Old versions of glob are not supported",
        ] {
            assert!(!is_npm_network_error(line), "{line}");
        }
    }

    /// Un npm ci en echec laisse node_modules incomplet, mais recent : il faut recommencer.
    #[test]
    fn unfinished_npm_ci_is_run_again() {
        let dir = std::env::temp_dir().join(format!("deploy-gui-npm-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        let unfinished = npm_ci_needed(&dir);
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.join("node_modules/.package-lock.json"), "{}").unwrap();
        let finished = npm_ci_needed(&dir);
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.join("package-lock.json"), "{ }").unwrap();
        let outdated = npm_ci_needed(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((unfinished, finished, outdated), (true, false, true));
    }

    /// Lance des commandes `cmd /c` l'une apres l'autre, en cliquant sur « Reprendre » a chaque
    /// pause. Renvoie le resultat, le nombre d'essais et les `retried` des pauses.
    fn run_scripts(scripts: &[&str]) -> (Result<(), String>, usize, Vec<bool>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = eframe::egui::Context::default();
        let (cancel, resume) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let runner = Runner {
            cfg: Config { project_dir: std::env::temp_dir(), ..Config::default() },
            plan: Plan { back: false, front: true, db_sync: false },
            ex: Exec { log: Logger::new(tx.clone(), ctx.clone(), Msg::Log), cancel },
            tx,
            ctx,
            dump_file: None,
            current: 0,
            files: RefCell::new(Vec::new()),
            resume: resume.clone(),
            pi_ok: false,
        };
        let user = std::thread::spawn(move || {
            let mut pauses = Vec::new();
            for msg in rx {
                if let Msg::Pause(Some(Pause::Waiting { retried, .. })) = msg {
                    pauses.push(retried);
                    resume.store(true, Ordering::Relaxed);
                }
            }
            pauses
        });
        let tries = std::cell::Cell::new(0);
        let result = runner.run_or_pause(Blocked::Npm, is_npm_network_error, || {
            let script = scripts[tries.get()];
            tries.set(tries.get() + 1);
            runner.cmd("cmd", &["/c", script])
        });
        drop(runner); // ferme le canal : fin du thread
        (result, tries.get(), user.join().unwrap())
    }

    #[test]
    fn network_failure_pauses_then_retries() {
        let down = "echo npm error Exit handler never called!>&2& exit 1";
        let (result, tries, pauses) = run_scripts(&[down, down, "exit 0"]);
        assert_eq!((result, tries, pauses), (Ok(()), 3, vec![false, true]));
    }

    #[test]
    fn other_failure_stops_without_pause() {
        let (result, tries, pauses) = run_scripts(&["echo npm error code ERESOLVE>&2& exit 1"]);
        assert!(result.is_err());
        assert_eq!((tries, pauses), (1, vec![]));
    }

    /// Front seul, avec ou sans synchro DB : le backend n'est jamais redemarre.
    #[test]
    fn front_only_leaves_backend_alone() {
        for db_sync in [false, true] {
            let [deployed, others] = Plan { back: false, front: true, db_sync }.restart_commands();
            assert_eq!(deployed, "up -d --no-deps --force-recreate frontend");
            assert!(others.contains("--no-recreate"));

            let [deployed, others] = Plan { back: true, front: true, db_sync }.restart_commands();
            assert_eq!(deployed, "up -d --no-deps --force-recreate backend frontend");
            assert!(!others.contains("--no-recreate"));
        }
        assert!(!Plan { back: false, front: false, db_sync: true }.steps().contains(&StepKind::Restart));
    }

    /// Quel que soit le plan, la connexion est verifiee avant tout acces au Pi.
    #[test]
    fn pi_is_checked_before_first_access() {
        use StepKind::*;
        for (back, front, db_sync) in
            [(true, true, true), (true, false, false), (false, true, false), (false, false, true)]
        {
            let steps = Plan { back, front, db_sync }.steps();
            let uses_pi = |s: &StepKind| matches!(s, Transfer | RemoteLoad | Restart | Cleanup | DbDump | DbFetch);
            assert!(steps.iter().find(|s| uses_pi(s)).is_some_and(|s| s.opens_pi()));
        }
    }
}
