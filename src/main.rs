#![windows_subsystem = "windows"]

mod ansi;
mod backend;
mod config;
mod docker;
mod exec;
mod guide;
mod health;
mod history;
mod runner;
mod term;
mod theme;
mod ui;

use backend::Backend;
use config::Config;
use eframe::egui;
use exec::{LogKind, LogLine};
use chrono::{DateTime, Local};
use history::LastDeploy;
use runner::{FileProgress, Msg, Outcome, Pause, Plan, StepKind, StepState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_LOG_LINES: usize = 50_000;

fn main() -> eframe::Result {
    // meme logo que l'exe (cf. build.rs), pour la fenetre et la barre des taches
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("assets/icon.png invalide");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Middara · Déploiement")
            .with_icon(icon)
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([960.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Middara · Déploiement",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(cc.egui_ctx.clone())))
        }),
    )
}

enum DockerState {
    Checking,
    Running(String),
    Stopped(String),
    Starting(Instant),
}

enum DockerMsg {
    Checked(Result<String, String>),
    Started(Result<String, String>),
}

/// Onglet affiche dans le panneau de droite.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum View {
    /// Journal du deploiement (complet ou de l'etape selectionnee).
    Log,
    /// Logs du conteneur backend.
    Backend,
    /// Sante du Pi : sauvegarde ou certificat.
    Health(health::Topic),
    /// Shell interactif sur le Pi.
    Term,
    /// Guide de connexion a distance (bouton "?" de l'en-tete).
    Guide,
}

struct StepView {
    kind: StepKind,
    state: StepState,
    /// Fichiers copies par l'etape (export, transfert, dump).
    files: Vec<FileProgress>,
}

struct App {
    ctx: egui::Context,
    cfg: Result<Config, String>,
    plan: Plan,
    /// Plan du deploiement en cours ou termine.
    run_plan: Plan,

    docker: DockerState,
    docker_tx: Sender<DockerMsg>,
    docker_rx: Receiver<DockerMsg>,
    /// Deploiement en attente de Docker.
    pending: Option<Plan>,
    show_docker_modal: bool,

    run_rx: Option<Receiver<Msg>>,
    cancel: Arc<AtomicBool>,
    /// Pi, Docker Hub ou registre npm injoignable : deploiement en pause, et signal du bouton « Reprendre ».
    pause: Option<Pause>,
    /// La pause vient de s'afficher : a amener a l'ecran, la timeline a pu defiler.
    scroll_to_pause: bool,
    resume: Arc<AtomicBool>,
    steps: Vec<StepView>,
    logs: Vec<LogLine>,
    /// Etape en cours : les lignes de log recues lui sont rattachees.
    current_step: Option<usize>,
    /// Etape dont on filtre le journal (None = journal complet).
    selected: Option<usize>,
    started: Option<Instant>,
    finished: Option<(Outcome, Duration)>,
    /// Heures (locales) de debut et de fin du deploiement en cours ou termine.
    started_at: Option<DateTime<Local>>,
    finished_at: Option<DateTime<Local>>,
    /// Dernier deploiement enregistre (sessions precedentes comprises).
    last: Option<LastDeploy>,

    /// Suivi du conteneur backend, lance apres un deploiement backend termine.
    backend: Option<Backend>,
    /// Onglet affiche dans le terminal.
    view: View,
    /// Terminal interactif sur le Pi (onglet fixe, a droite).
    term: term::Terminal,
    /// Sante du Pi : taches planifiees et disques (onglets Sauvegarde, Certificat).
    health: health::Health,
    /// Derniere etape (et presence de fichiers) amenee a l'ecran dans la timeline.
    autoscroll: Option<(usize, bool)>,

    show_quit_modal: bool,
    quit_after_cancel: bool,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let (docker_tx, docker_rx) = mpsc::channel();
        let mut app = Self {
            ctx,
            cfg: Err(String::new()),
            plan: Plan { back: true, front: true, db_sync: true },
            run_plan: Plan { back: false, front: false, db_sync: false },
            docker: DockerState::Checking,
            docker_tx,
            docker_rx,
            pending: None,
            show_docker_modal: false,
            run_rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            pause: None,
            scroll_to_pause: false,
            resume: Arc::new(AtomicBool::new(false)),
            steps: Vec::new(),
            logs: Vec::new(),
            current_step: None,
            selected: None,
            started: None,
            finished: None,
            started_at: None,
            finished_at: None,
            last: None,
            backend: None,
            view: View::Log,
            term: term::Terminal::default(),
            health: health::Health::default(),
            autoscroll: None,
            show_quit_modal: false,
            quit_after_cancel: false,
        };
        app.reload_config();
        app.check_docker();
        if runner::demo_mode() {
            app.request_deploy();
        }
        app
    }

    fn reload_config(&mut self) {
        self.cfg = Config::load();
        self.last = self.cfg.as_ref().ok().and_then(history::load);
    }

    fn running(&self) -> bool {
        self.run_rx.is_some()
    }

    fn busy(&self) -> bool {
        self.running() || self.pending.is_some()
    }

    fn info(&mut self, kind: LogKind, text: impl Into<String>) {
        self.logs.push(LogLine::new(kind, text));
    }

    // ---------- Docker ----------

    fn check_docker(&mut self) {
        self.docker = DockerState::Checking;
        let tx = self.docker_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(DockerMsg::Checked(docker::check()));
            ctx.request_repaint();
        });
    }

    fn start_docker(&mut self) {
        let Ok(cfg) = &self.cfg else { return };
        let path = cfg.docker.desktop_path.clone();
        let timeout = Duration::from_secs(cfg.docker.start_timeout_secs);
        self.docker = DockerState::Starting(Instant::now());
        self.info(LogKind::Info, "🐳 Lancement de Docker Desktop…");
        let tx = self.docker_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(DockerMsg::Started(docker::start(&path, timeout)));
            ctx.request_repaint();
        });
    }

    fn on_docker_msg(&mut self, msg: DockerMsg) {
        match msg {
            DockerMsg::Checked(Ok(v)) | DockerMsg::Started(Ok(v)) => {
                if matches!(self.docker, DockerState::Starting(_)) {
                    self.info(LogKind::Ok, format!("✔ Docker prêt (moteur {v})"));
                }
                self.docker = DockerState::Running(v);
                if let Some(plan) = self.pending.take() {
                    self.start_run(plan);
                }
            }
            DockerMsg::Checked(Err(e)) => {
                if matches!(self.docker, DockerState::Starting(_)) {
                    return; // verification lancee avant le demarrage : ignoree
                }
                self.docker = DockerState::Stopped(e);
                if self.pending.is_some() {
                    self.show_docker_modal = true;
                }
            }
            DockerMsg::Started(Err(e)) => {
                self.info(LogKind::Err, format!("✖ {e}"));
                self.docker = DockerState::Stopped(e);
                self.pending = None;
            }
        }
    }

    // ---------- Deploiement ----------

    /// Clic sur "Deployer" : on reverifie Docker, le deploiement part des qu'il repond.
    fn request_deploy(&mut self) {
        if self.plan.is_empty() || self.busy() {
            return;
        }
        self.pending = Some(self.plan);
        if !matches!(self.docker, DockerState::Starting(_)) {
            self.check_docker();
        }
    }

    fn start_run(&mut self, plan: Plan) {
        let Ok(cfg) = &self.cfg else { return };
        let (tx, rx) = mpsc::channel();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.resume = Arc::new(AtomicBool::new(false));
        self.pause = None;
        self.steps = plan
            .steps()
            .into_iter()
            .map(|kind| StepView { kind, state: StepState::Pending, files: Vec::new() })
            .collect();
        self.logs.clear();
        self.current_step = None;
        self.selected = None;
        self.finished = None;
        self.started = Some(Instant::now());
        self.started_at = Some(Local::now());
        self.finished_at = None;
        self.run_plan = plan;
        self.backend = None; // arrete le suivi du deploiement precedent
        self.view = View::Log; // le journal du deploiement passe au premier plan
        self.autoscroll = None;
        self.run_rx = Some(rx);
        runner::spawn(cfg.clone(), plan, tx, self.ctx.clone(), self.cancel.clone(), self.resume.clone());
    }

    /// Clic sur « Reprendre » : le deploiement reessaie (Pi, Docker Hub ou npm).
    fn resume_run(&mut self) {
        self.pause = self.pause.map(|p| Pause::Checking(p.blocked())); // sans attendre le runner : pas de double clic
        self.resume.store(true, Ordering::Relaxed);
    }

    fn cancel_run(&mut self) {
        if self.pending.take().is_some() {
            self.info(LogKind::Warn, "Déploiement en attente annulé.");
        }
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn drain_run(&mut self) {
        let Some(rx) = &self.run_rx else { return };
        let msgs: Vec<Msg> = rx.try_iter().collect();
        let mut done = false;
        for msg in msgs {
            match msg {
                Msg::Log(mut line) => {
                    line.step = self.current_step;
                    self.logs.push(line);
                }
                Msg::Step(i, state) => {
                    if matches!(state, StepState::Running(_)) {
                        self.current_step = Some(i);
                        let label = self.steps.get(i).map_or("", |s| s.kind.label());
                        let mut header = LogLine::new(LogKind::Header, format!("── {label} ──"));
                        header.step = Some(i);
                        self.logs.push(header);
                    }
                    if let Some(s) = self.steps.get_mut(i) {
                        s.state = state;
                    }
                }
                Msg::Files(i, files) => {
                    if let Some(s) = self.steps.get_mut(i) {
                        s.files = files;
                    }
                }
                Msg::Pause(pause) => {
                    if matches!(pause, Some(Pause::Waiting { .. })) {
                        self.scroll_to_pause = true;
                        // fait clignoter la barre des taches si la fenetre est en arriere-plan
                        self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                            egui::UserAttentionType::Informational,
                        ));
                    }
                    self.pause = pause;
                }
                Msg::Finished(o, d) => {
                    self.pause = None;
                    let now = Local::now();
                    let last = LastDeploy::new(&o, now, d.as_secs(), self.run_plan.describe());
                    // le mode demo ne remplace pas le vrai dernier deploiement
                    if let (Ok(cfg), false) = (&self.cfg, runner::demo_mode()) {
                        history::save(cfg, &last);
                    }
                    self.last = Some(last);
                    self.finished_at = Some(now);
                    self.finished = Some((o, d));
                    done = true;
                    self.start_backend_watch();
                }
            }
        }
        if self.logs.len() > MAX_LOG_LINES {
            let excess = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(..excess);
        }
        if done {
            self.run_rx = None;
            if self.quit_after_cancel {
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Une fois le deploiement termine, suivi du backend s'il a ete redeploye
    /// (plan backend et redemarrage des services effectue) : son onglet passe au premier plan.
    fn start_backend_watch(&mut self) {
        let restarted = self
            .steps
            .iter()
            .any(|s| s.kind == StepKind::Restart && matches!(s.state, StepState::Done(..)));
        if !self.run_plan.back || !restarted || self.quit_after_cancel {
            return;
        }
        if let Ok(cfg) = &self.cfg {
            self.backend = Some(Backend::start(cfg, self.ctx.clone()));
            self.view = View::Backend;
            self.info(
                LogKind::Info,
                format!("🔎 Suivi du backend ({}) : onglet « Backend »", cfg.backend.container),
            );
        }
    }

    /// Onglet "Backend" actif.
    fn backend_view(&self) -> bool {
        self.view == View::Backend && self.backend.is_some()
    }

    /// Journal du deploiement affiche (complet ou d'une etape).
    fn log_view(&self) -> bool {
        self.view == View::Log || (self.view == View::Backend && self.backend.is_none())
    }

    /// Onglet de sante du Pi actif (Sauvegarde, Certificat).
    fn topic(&self) -> Option<health::Topic> {
        match self.view {
            View::Health(t) => Some(t),
            _ => None,
        }
    }

    /// Selection d'une etape : un second clic revient au journal complet.
    fn toggle_selected(&mut self, i: usize) {
        let log_view = self.log_view();
        self.selected = if self.selected == Some(i) && log_view { None } else { Some(i) };
        self.view = View::Log;
    }

    fn visible_logs(&self) -> Vec<usize> {
        match self.selected {
            None => (0..self.logs.len()).collect(),
            Some(sel) => (0..self.logs.len()).filter(|&k| self.logs[k].step == Some(sel)).collect(),
        }
    }

    /// Lignes affichees dans le terminal : (journal, indices visibles).
    fn shown(&self) -> (&[LogLine], Vec<usize>) {
        if let Some(t) = self.topic() {
            return match self.health.group(t) {
                Some(g) => (&g.lines, (0..g.lines.len()).collect()),
                None => (&[], Vec::new()),
            };
        }
        match &self.backend {
            Some(b) if self.view == View::Backend => (&b.logs, (0..b.logs.len()).collect()),
            _ => (&self.logs, self.visible_logs()),
        }
    }

    fn logs_text(&self) -> String {
        let (logs, rows) = self.shown();
        rows.into_iter()
            .map(|k| {
                let line = &logs[k];
                match self.file_of(line) {
                    Some(f) => ui::transfer_text(f),
                    None => line.text.clone(),
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    /// Fichier suivi par une ligne-barre du journal.
    fn file_of(&self, line: &LogLine) -> Option<&FileProgress> {
        if line.kind != LogKind::Transfer {
            return None;
        }
        self.steps.get(line.step?)?.files.get(line.file?)
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.docker_rx.try_recv() {
            self.on_docker_msg(msg);
        }
        self.drain_run();
        if let Ok(cfg) = &self.cfg {
            self.health.poll(cfg, ctx);
        }
        if let Some(b) = &mut self.backend {
            let up = b.drain();
            if b.health.busy() {
                ctx.request_repaint_after(Duration::from_millis(33));
            }
            if up {
                let msg = match b.startup_text() {
                    Some(t) => format!("✅ Backend en ligne : Spring Boot démarré en {t}"),
                    None => "✅ Backend en ligne".into(),
                };
                self.info(LogKind::Ok, msg);
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) && self.running() && !self.quit_after_cancel
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_quit_modal = true;
        }
        // animations (noeud en cours, spinners, chronos)
        if self.busy() || matches!(self.docker, DockerState::Starting(_) | DockerState::Checking) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}
