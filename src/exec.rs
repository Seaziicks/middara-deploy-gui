//! Lancement des commandes externes : sortie diffusee ligne a ligne (couleurs ANSI
//! conservees), pipelines, copies avec progression, annulation, sans fenetre console.

use crate::ansi::{self, Span};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const CANCELLED: &str = "Annulé par l'utilisateur";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Info,
    Cmd,
    Out,
    Ok,
    Warn,
    Err,
    /// Bandeau de debut d'etape (insere par l'UI).
    Header,
    /// Barre de progression d'un fichier copie (export, transfert, dump).
    Transfer,
}

pub struct LogLine {
    pub kind: LogKind,
    pub text: String,
    /// Segments colores (sortie des outils) ; vide = couleur selon `kind`.
    pub spans: Vec<Span>,
    /// Etape a laquelle la ligne appartient (renseigne par l'UI).
    pub step: Option<usize>,
    /// Index du fichier dans `StepView::files` (lignes `Transfer`).
    pub file: Option<usize>,
}

impl LogLine {
    pub fn new(kind: LogKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into(), spans: Vec::new(), step: None, file: None }
    }
}

/// Envoie des lignes de log a l'UI (via le canal du runner) et redemande un rendu.
#[derive(Clone)]
pub struct Logger {
    send: Arc<dyn Fn(LogLine) + Send + Sync>,
}

impl Logger {
    pub fn new<M: Send + 'static>(
        tx: Sender<M>,
        ctx: eframe::egui::Context,
        wrap: fn(LogLine) -> M,
    ) -> Self {
        Self {
            send: Arc::new(move |line| {
                let _ = tx.send(wrap(line));
                ctx.request_repaint();
            }),
        }
    }

    pub fn log(&self, kind: LogKind, text: impl Into<String>) {
        (self.send)(LogLine::new(kind, text));
    }

    pub fn line(&self, line: LogLine) {
        (self.send)(line);
    }

    /// Logger qui transmet chaque ligne a `self` apres l'avoir montree a `f`.
    pub fn tap(&self, f: impl Fn(&LogLine) + Send + Sync + 'static) -> Self {
        let inner = self.send.clone();
        Self {
            send: Arc::new(move |line| {
                f(&line);
                inner(line);
            }),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// stdout diffuse dans les logs.
    Log,
    /// stdout capture (et recopie dans les logs).
    Capture,
    /// stdout capture sans etre recopie.
    Quiet,
}

/// Origine / destination d'une copie avec progression.
pub enum Source {
    File(PathBuf),
    Cmd(Command),
}

pub enum Sink {
    File(PathBuf),
    Cmd(Command),
}

pub struct Exec {
    pub log: Logger,
    pub cancel: Arc<AtomicBool>,
}

impl Exec {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn run(&self, cmd: Command) -> Result<(), String> {
        self.pipeline(vec![cmd], Output::Log).map(|_| ())
    }

    pub fn capture(&self, cmd: Command) -> Result<String, String> {
        self.pipeline(vec![cmd], Output::Capture)
    }

    pub fn capture_quiet(&self, cmd: Command) -> Result<String, String> {
        self.pipeline(vec![cmd], Output::Quiet)
    }

    /// Attente interruptible par le bouton Annuler.
    pub fn sleep(&self, d: Duration) -> Result<(), String> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if self.cancelled() {
                return Err(CANCELLED.into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Prepare et lance une commande (logs du stderr, stdin fourni).
    fn spawn(
        &self,
        mut cmd: Command,
        stdin: Stdio,
        children: &mut Vec<(String, Child)>,
        readers: &mut Vec<JoinHandle<()>>,
    ) -> Result<usize, String> {
        let label = describe(&cmd);
        self.log.log(LogKind::Cmd, label.clone());
        cmd.creation_flags(CREATE_NO_WINDOW)
            .env_remove("NoDefaultCurrentDirectoryInExePath")
            // Les outils desactivent leurs couleurs hors terminal : on les force.
            .env("FORCE_COLOR", "1")
            .env("CLICOLOR_FORCE", "1")
            .env("npm_config_color", "always")
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                for (_, c) in children.iter_mut() {
                    kill_tree(c);
                }
                let prog = cmd.get_program().to_string_lossy().into_owned();
                return Err(format!("Impossible de lancer « {prog} » : {e}"));
            }
        };
        readers.push(self.stream_lines(child.stderr.take().expect("stderr piped")));
        children.push((label, child));
        Ok(children.len() - 1)
    }

    /// Execute `cmds[0] | cmds[1] | ...`. Echoue si l'un des processus echoue.
    pub fn pipeline(&self, cmds: Vec<Command>, out: Output) -> Result<String, String> {
        let n = cmds.len();
        let mut children = Vec::with_capacity(n);
        let mut readers = Vec::new();
        let mut captured: Option<JoinHandle<String>> = None;
        let mut prev_stdout: Option<ChildStdout> = None;

        for (i, cmd) in cmds.into_iter().enumerate() {
            let stdin = prev_stdout.take().map_or_else(Stdio::null, Stdio::from);
            let idx = self.spawn(cmd, stdin, &mut children, &mut readers)?;
            let stdout = children[idx].1.stdout.take().expect("stdout piped");
            if i + 1 < n {
                prev_stdout = Some(stdout);
            } else if out == Output::Log {
                readers.push(self.stream_lines(stdout));
            } else {
                let log = self.log.clone();
                let echo = out == Output::Capture;
                captured = Some(thread::spawn(move || {
                    let mut buf = Vec::new();
                    let _ = BufReader::new(stdout).read_to_end(&mut buf);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if echo {
                        let mut parser = ansi::Parser::default();
                        for raw in text.lines() {
                            if let Some(line) = parse_line(&mut parser, raw) {
                                log.line(line);
                            }
                        }
                    }
                    text
                }));
            }
        }

        self.wait_all(&mut children, &readers, || {})?;
        let text = captured.map(|h| h.join().unwrap_or_default()).unwrap_or_default();
        Ok(text.trim().to_string())
    }

    /// Copie `src` vers `sink` en comptant les octets.
    /// `progress(octets copies, debit en o/s)` est appele ~10 fois par seconde.
    pub fn pump(
        &self,
        src: Source,
        sink: Sink,
        mut progress: impl FnMut(u64, f64),
    ) -> Result<u64, String> {
        let mut children = Vec::new();
        let mut readers = Vec::new();
        let mut sink_file = None;

        let reader: Box<dyn Read + Send> = match src {
            Source::File(p) => {
                Box::new(File::open(&p).map_err(|e| format!("{} : {e}", p.display()))?)
            }
            Source::Cmd(cmd) => {
                let i = self.spawn(cmd, Stdio::null(), &mut children, &mut readers)?;
                Box::new(children[i].1.stdout.take().expect("stdout piped"))
            }
        };
        let writer: Box<dyn Write + Send> = match sink {
            Sink::File(p) => {
                let f = File::create(&p).map_err(|e| format!("{} : {e}", p.display()));
                sink_file = Some(p);
                match f {
                    Ok(f) => Box::new(f),
                    Err(e) => {
                        for (_, c) in &mut children {
                            kill_tree(c);
                        }
                        return Err(e);
                    }
                }
            }
            Sink::Cmd(cmd) => {
                let i = self.spawn(cmd, Stdio::piped(), &mut children, &mut readers)?;
                readers.push(self.stream_lines(children[i].1.stdout.take().expect("stdout piped")));
                Box::new(children[i].1.stdin.take().expect("stdin piped"))
            }
        };

        // La copie tourne dans un thread : une lecture bloquee n'empeche pas l'annulation.
        let copied = Arc::new(AtomicU64::new(0));
        let copier = {
            let copied = copied.clone();
            thread::spawn(move || copy_counting(reader, writer, &copied))
        };

        let t0 = Instant::now();
        let mut rate = RateMeter::default();
        let mut last = Instant::now();
        let result = self.wait_all(&mut children, &readers, || {
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                let done = copied.load(Ordering::Relaxed);
                progress(done, rate.sample(done));
            }
        });
        // Fichier source/destination seulement : pas de processus a attendre.
        while result.is_ok() && !copier.is_finished() {
            if self.cancelled() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
            let done = copied.load(Ordering::Relaxed);
            progress(done, rate.sample(done));
        }

        let fail = |e: String| {
            if let Some(p) = &sink_file {
                let _ = std::fs::remove_file(p);
            }
            Err(e)
        };
        if let Err(e) = result {
            return fail(e);
        }
        if self.cancelled() {
            return fail(CANCELLED.into());
        }
        if let Ok(Err(e)) = copier.join() {
            return fail(format!("Copie interrompue : {e}"));
        }
        let total = copied.load(Ordering::Relaxed);
        let secs = t0.elapsed().as_secs_f64().max(0.001);
        progress(total, total as f64 / secs);
        Ok(total)
    }

    /// Attend la fin de tous les processus (annulable), `tick` appele toutes les 100 ms.
    fn wait_all(
        &self,
        children: &mut [(String, Child)],
        readers: &[JoinHandle<()>],
        mut tick: impl FnMut(),
    ) -> Result<(), String> {
        let mut statuses: Vec<Option<ExitStatus>> = vec![None; children.len()];
        loop {
            if self.cancelled() {
                for (_, c) in children.iter_mut() {
                    kill_tree(c);
                }
                return Err(CANCELLED.into());
            }
            let mut all_done = true;
            for (i, (_, c)) in children.iter_mut().enumerate() {
                if statuses[i].is_none() {
                    match c.try_wait() {
                        Ok(Some(s)) => statuses[i] = Some(s),
                        Ok(None) => all_done = false,
                        Err(e) => return Err(format!("Attente du processus impossible : {e}")),
                    }
                }
            }
            tick();
            if all_done {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Un sous-processus detache (ex. daemon Gradle) peut garder les pipes ouverts :
        // on n'attend pas indefiniment la fin des lecteurs de logs.
        let deadline = Instant::now() + Duration::from_secs(2);
        while readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }

        for (i, (label, _)) in children.iter().enumerate() {
            let status = statuses[i].expect("status collected");
            if !status.success() {
                let code = status.code().map_or("?".into(), |c| c.to_string());
                return Err(format!("Échec (code {code}) : {}", shorten(label)));
            }
        }
        Ok(())
    }

    fn stream_lines<R: Read + Send + 'static>(&self, r: R) -> JoinHandle<()> {
        let log = self.log.clone();
        thread::spawn(move || {
            let mut br = BufReader::new(r);
            let mut buf = Vec::new();
            let mut parser = ansi::Parser::default();
            loop {
                buf.clear();
                match br.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(line) = parse_line(&mut parser, &String::from_utf8_lossy(&buf)) {
                            log.line(line);
                        }
                    }
                }
            }
        })
    }
}

fn copy_counting(
    mut r: Box<dyn Read + Send>,
    mut w: Box<dyn Write + Send>,
    copied: &AtomicU64,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
        copied.fetch_add(n as u64, Ordering::Relaxed);
    }
    w.flush()
    // `w` est libere ici : stdin du processus destination ferme -> EOF.
}

/// Debit glissant sur ~3 secondes.
#[derive(Default)]
struct RateMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl RateMeter {
    fn sample(&mut self, done: u64) -> f64 {
        let now = Instant::now();
        self.samples.push_back((now, done));
        while self.samples.len() > 2
            && now.duration_since(self.samples[0].0) > Duration::from_secs(3)
        {
            self.samples.pop_front();
        }
        let (t, b) = self.samples[0];
        let dt = now.duration_since(t).as_secs_f64();
        if dt < 0.2 { 0.0 } else { (done - b) as f64 / dt }
    }
}

/// Garde le dernier segment d'une ligne reecrite par `\r`, puis interprete les codes ANSI.
fn parse_line(parser: &mut ansi::Parser, raw: &str) -> Option<LogLine> {
    let s = raw.trim_end_matches(['\r', '\n']);
    let last = s.rsplit('\r').find(|seg| !seg.trim().is_empty())?;
    let (text, spans) = parser.parse(last.trim_end());
    if text.trim().is_empty() {
        return None;
    }
    Some(LogLine { kind: LogKind::Out, text, spans, step: None, file: None })
}

/// Tue le processus et ses descendants (gradlew -> java, npm -> node, ...).
fn kill_tree(child: &mut Child) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

fn describe(cmd: &Command) -> String {
    let mut parts = vec![quote(&cmd.get_program().to_string_lossy())];
    parts.extend(cmd.get_args().map(|a| quote(&a.to_string_lossy())));
    parts.join(" ")
}

fn quote(s: &str) -> String {
    if s.is_empty() || s.contains(char::is_whitespace) {
        format!("\"{s}\"")
    } else {
        s.to_string()
    }
}

fn shorten(s: &str) -> String {
    if s.chars().count() > 120 {
        format!("{}…", s.chars().take(120).collect::<String>())
    } else {
        s.to_string()
    }
}

/// "512,3 Mo"
pub fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["o", "Ko", "Mo", "Go", "To"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} o")
    } else {
        format!("{:.1} {}", v, UNITS[u]).replace('.', ",")
    }
}

/// "1:07"
pub fn fmt_secs(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}
