//! Terminal interactif sur le Raspberry Pi : `ssh -t` tourne dans une pseudo-console
//! Windows (ConPTY), sa sortie est interpretee par un emulateur VT (vt100) et rendue
//! en grille ; le clavier, le collage et la molette sont renvoyes au shell distant.

use crate::config::Config;
use crate::theme::*;
use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align2, Color32, CornerRadius, CursorIcon, Event,
    EventFilter, Id, Key, Layout, Modifiers, MouseWheelUnit, PointerButton, Rect,
    RichText, Sense, Stroke, StrokeKind, TextFormat, Ui,
};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const SCROLLBACK: usize = 5_000;
const FONT_SIZE: f32 = 13.0;
/// Lignes defilees par cran de molette.
const WHEEL_LINES: f32 = 3.0;

fn font() -> egui::FontId {
    mono(FONT_SIZE)
}

// ---------- Emulateur ----------

/// Rappels de l'emulateur : titre de fenetre et reponses aux requetes du terminal.
#[derive(Default)]
struct Host {
    /// Reponses a renvoyer au processus (position du curseur, attributs du terminal).
    /// ConPTY attend la position du curseur au demarrage avant d'afficher quoi que ce soit.
    replies: Vec<u8>,
    title: String,
}

impl vt100::Callbacks for Host {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).trim().to_string();
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, p) {
            // DSR : position du curseur
            (None, 'n', 6) => {
                let (r, col) = screen.cursor_position();
                self.replies.extend(format!("\x1b[{};{}R", r + 1, col + 1).bytes());
            }
            // DSR : etat
            (None, 'n', 5) => self.replies.extend(b"\x1b[0n"),
            // DA1 / DA2
            (None, 'c', 0) => self.replies.extend(b"\x1b[?62;22c"),
            (Some(b'>'), 'c', 0) => self.replies.extend(b"\x1b[>0;10;1c"),
            _ => {}
        }
    }
}

type Parser = vt100::Parser<Host>;

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).expect("non nul")
}

/// Etat partage entre l'UI et les threads de la session.
struct Shared {
    parser: Mutex<Parser>,
    writer: Mutex<Box<dyn Write + Send>>,
    /// Message de fin, une fois le processus termine.
    exit: Mutex<Option<String>>,
    /// Du texte est apparu a l'ecran (connexion etablie ou invite de mot de passe).
    seen_text: AtomicBool,
}

impl Shared {
    fn send(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(bytes);
            let _ = w.flush();
        }
    }
}

/// Session ssh en cours (ou terminee, son dernier ecran reste affiche).
struct Session {
    shared: Arc<Shared>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    size: (u16, u16),
}

impl Session {
    fn start(cfg: &Config, rows: u16, cols: u16, ctx: egui::Context) -> Result<Self, String> {
        let mut cmd = if crate::runner::demo_mode() {
            let mut c = CommandBuilder::new("powershell.exe");
            c.arg("-NoLogo");
            c
        } else {
            let mut c = CommandBuilder::new("ssh.exe");
            c.args(["-t", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"]);
            c.arg(cfg.target());
            // shell de connexion, ouvert dans le dossier de l'application
            c.arg(format!("cd {} 2>/dev/null; exec \"${{SHELL:-/bin/bash}}\" -l", cfg.pi.dir));
            c
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("NoDefaultCurrentDirectoryInExePath");
        if cfg.project_dir.is_dir() {
            cmd.cwd(&cfg.project_dir);
        }
        Self::spawn(cmd, rows, cols, ctx)
    }

    /// Lance `cmd` dans une pseudo-console de `rows` x `cols`.
    fn spawn(cmd: CommandBuilder, rows: u16, cols: u16, ctx: egui::Context) -> Result<Self, String> {
        let prog = cmd.get_argv().first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
        let size = PtySize { rows, cols, pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| format!("Pseudo-console indisponible : {e}"))?;
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("Impossible de lancer {prog} : {e}"))?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

        let shared = Arc::new(Shared {
            parser: Mutex::new(Parser::new_with_callbacks(nz(rows), nz(cols), SCROLLBACK, Host::default())),
            writer: Mutex::new(writer),
            exit: Mutex::new(None),
            seen_text: AtomicBool::new(false),
        });
        let master = Arc::new(Mutex::new(Some(pair.master)));

        // Lecture de la sortie -> emulateur
        {
            let shared = shared.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let replies = {
                        let Ok(mut p) = shared.parser.lock() else { break };
                        p.process(&buf[..n]);
                        if !shared.seen_text.load(Ordering::Relaxed)
                            && !p.screen().contents().trim().is_empty()
                        {
                            shared.seen_text.store(true, Ordering::Relaxed);
                        }
                        std::mem::take(&mut p.callbacks_mut().replies)
                    };
                    shared.send(&replies);
                    ctx.request_repaint();
                }
            });
        }

        // Fin du processus : message, puis fermeture de la pseudo-console (fin du lecteur)
        {
            let shared = shared.clone();
            let master = master.clone();
            thread::spawn(move || {
                let msg = match child.wait() {
                    Ok(s) if s.success() => "session terminée".to_string(),
                    Ok(s) if s.exit_code() == 255 => "connexion impossible ou interrompue".to_string(),
                    Ok(s) => format!("session terminée (code {})", s.exit_code()),
                    Err(e) => format!("session interrompue : {e}"),
                };
                // laisse a ConPTY le temps de transmettre les derniers messages (erreur ssh...)
                thread::sleep(Duration::from_millis(300));
                if let Ok(mut e) = shared.exit.lock() {
                    *e = Some(msg);
                }
                if let Ok(mut m) = master.lock() {
                    m.take();
                }
                ctx.request_repaint();
            });
        }

        Ok(Self { shared, master, killer, size: (rows, cols) })
    }

    fn exit(&self) -> Option<String> {
        self.shared.exit.lock().ok().and_then(|e| e.clone())
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        if self.size == (rows, cols) {
            return;
        }
        self.size = (rows, cols);
        if let Ok(mut p) = self.shared.parser.lock() {
            p.set_size(nz(rows), nz(cols));
        }
        if let Ok(m) = self.master.lock()
            && let Some(m) = m.as_ref()
        {
            let _ = m.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.killer.kill();
        if let Ok(mut m) = self.master.lock() {
            m.take();
        }
    }
}

// ---------- Etat affiche ----------

#[derive(Clone, PartialEq)]
pub enum Status {
    /// Onglet jamais ouvert : pas de session.
    Idle,
    Connecting,
    Connected,
    Ended(String),
    Failed(String),
}

impl Status {
    pub fn color(&self) -> Color32 {
        match self {
            Status::Idle => MUTED,
            Status::Connecting => ACCENT,
            Status::Connected => OK,
            Status::Ended(_) => WARN,
            Status::Failed(_) => ERR,
        }
    }

    pub fn busy(&self) -> bool {
        *self == Status::Connecting
    }

    pub fn text(&self) -> String {
        match self {
            Status::Idle => "non connecté".into(),
            Status::Connecting => "connexion…".into(),
            Status::Connected => "connecté".into(),
            Status::Ended(m) | Status::Failed(m) => m.clone(),
        }
    }
}

/// Position d'une cellule a l'ecran (ligne, colonne).
type Cell = (u16, u16);

/// Terminal du Pi : la session est ouverte a la premiere ouverture de l'onglet et
/// survit aux changements d'onglet.
#[derive(Default)]
pub struct Terminal {
    session: Option<Session>,
    error: Option<String>,
    /// Selection (ancre, extremite) et decalage d'historique au moment de la selection.
    selection: Option<(Cell, Cell, usize)>,
    /// Reliquat de molette (fractions de ligne).
    wheel: f32,
}

impl Terminal {
    pub fn status(&self) -> Status {
        if let Some(e) = &self.error {
            return Status::Failed(e.clone());
        }
        let Some(s) = &self.session else { return Status::Idle };
        if let Some(m) = s.exit() {
            return Status::Ended(m);
        }
        if s.shared.seen_text.load(Ordering::Relaxed) { Status::Connected } else { Status::Connecting }
    }

    /// Titre de fenetre fixe par le shell distant (ex. "pi@raspberrypi: ~").
    pub fn title(&self) -> Option<String> {
        let s = self.session.as_ref()?;
        let p = s.shared.parser.lock().ok()?;
        let t = p.callbacks().title.clone();
        (!t.is_empty()).then_some(t)
    }

    /// Ferme la session en cours ; une nouvelle s'ouvrira au prochain affichage.
    pub fn restart(&mut self) {
        self.session = None;
        self.error = None;
        self.selection = None;
    }

    /// Texte selectionne, sinon l'ecran visible.
    pub fn copy_text(&self) -> String {
        let Some(s) = &self.session else { return String::new() };
        let Ok(p) = s.shared.parser.lock() else { return String::new() };
        let screen = p.screen();
        match self.selection_range(screen) {
            Some((a, b)) => screen.contents_between(a.0, a.1, b.0, b.1 + 1),
            None => screen.contents().trim_end().to_string(),
        }
    }

    fn selection_range(&self, screen: &vt100::Screen) -> Option<(Cell, Cell)> {
        let (a, b, offset) = self.selection?;
        if offset != screen.scrollback() || a == b {
            return None;
        }
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    // ---------- Rendu ----------

    /// Bandeau d'etat au-dessus du terminal.
    pub fn strip(&mut self, ui: &mut Ui, cfg: &Config) {
        let status = self.status();
        let time = ui.input(|i| i.time);
        let mut restart = false;
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            crate::ui::status_dot(ui.painter(), r.center(), status.color(), status.busy(), time);
            let target = if crate::runner::demo_mode() { "démo · PowerShell local".to_string() } else { format!("ssh {}", cfg.target()) };
            ui.label(RichText::new(target).font(mono(12.5)).color(TEXT));
            ui.label(RichText::new(status.text()).font(sb(13.5)).color(status.color()));
            ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                let label = match status {
                    Status::Ended(_) | Status::Failed(_) => "⟲  Reconnecter",
                    _ => "⟲  Nouvelle session",
                };
                if ui.button(label).on_hover_text("Ferme la session et en ouvre une nouvelle").clicked() {
                    restart = true;
                }
                if let Some(t) = self.title() {
                    ui.label(RichText::new(t).font(mono(12.0)).color(MUTED));
                }
            });
        });
        if restart {
            self.restart();
        }
    }

    /// Grille du terminal : occupe toute la place disponible.
    pub fn show(&mut self, ui: &mut Ui, cfg: &Config) {
        let rect = ui.available_rect_before_wrap();
        let id = Id::new("pi_terminal");
        let resp = ui.interact(rect, id, Sense::click_and_drag()).on_hover_cursor(CursorIcon::Text);
        ui.advance_cursor_after_rect(rect);

        let fnt = font();
        let (cw, rh) = ui.fonts_mut(|f| (f.glyph_width(&fnt, 'M'), f.row_height(&fnt)));
        let inner = rect.shrink2(vec2(12.0, 8.0));
        let cols = ((inner.width() / cw).floor() as u16).clamp(10, 500);
        let rows = ((inner.height() / rh).floor() as u16).clamp(2, 300);

        if self.session.is_none() && self.error.is_none() {
            match Session::start(cfg, rows, cols, ui.ctx().clone()) {
                Ok(s) => self.session = Some(s),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(e) = &self.error {
            let e = e.clone();
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, e, prop(14.0), ERR);
            return;
        }
        let exited = self.session.as_ref().is_some_and(|s| s.exit().is_some());
        let Some(session) = &mut self.session else { return };
        session.resize(rows, cols);

        // Focus : le terminal garde le clavier (Tab, fleches, Echap compris).
        if resp.is_pointer_button_down_on() || ui.memory(|m| m.focused().is_none()) {
            resp.request_focus();
        }
        let focused = resp.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                )
            });
        }

        let cell_at = |pos: egui::Pos2| -> Cell {
            let c = ((pos.x - inner.left()) / cw).floor().clamp(0.0, (cols - 1) as f32) as u16;
            let r = ((pos.y - inner.top()) / rh).floor().clamp(0.0, (rows - 1) as f32) as u16;
            (r, c)
        };

        let shared = session.shared.clone();
        let mut out: Vec<u8> = Vec::new();
        let mut reconnect = false;
        {
            let Ok(mut parser) = shared.parser.lock() else { return };

            // ----- souris -----
            let offset = parser.screen().scrollback();
            if resp.drag_started_by(PointerButton::Primary)
                && let Some(p) = resp.interact_pointer_pos()
            {
                let c = cell_at(p);
                self.selection = Some((c, c, offset));
            } else if resp.dragged_by(PointerButton::Primary)
                && let (Some(p), Some(sel)) = (resp.interact_pointer_pos(), self.selection.as_mut())
            {
                sel.1 = cell_at(p);
            }
            if resp.double_clicked()
                && let Some(p) = resp.interact_pointer_pos()
            {
                self.selection = word_at(parser.screen(), cell_at(p), cols).map(|(a, b)| (a, b, offset));
            } else if resp.clicked() {
                self.selection = None;
            }
            if resp.secondary_clicked() {
                // clic droit : copie la selection, sinon colle (comme PuTTY / Windows Terminal)
                match self.selection_range(parser.screen()) {
                    Some((a, b)) => {
                        ui.ctx().copy_text(parser.screen().contents_between(a.0, a.1, b.0, b.1 + 1));
                        self.selection = None;
                    }
                    None => {
                        if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                            paste(&mut out, &text, parser.screen().bracketed_paste());
                        }
                    }
                }
            }

            // ----- molette : historique, ou fleches dans les applications plein ecran -----
            if resp.hovered() {
                let wheel: Vec<(MouseWheelUnit, f32, Modifiers)> = ui.input(|i| {
                    i.events
                        .iter()
                        .filter_map(|e| match e {
                            Event::MouseWheel { unit, delta, modifiers, .. } => Some((*unit, delta.y, *modifiers)),
                            _ => None,
                        })
                        .collect()
                });
                for (unit, dy, m) in wheel {
                    if m.ctrl {
                        continue;
                    }
                    self.wheel += match unit {
                        MouseWheelUnit::Point => dy / rh,
                        MouseWheelUnit::Line => dy * WHEEL_LINES,
                        MouseWheelUnit::Page => dy * rows as f32,
                    };
                }
                let n = self.wheel.trunc();
                self.wheel -= n;
                if n != 0.0 {
                    let screen = parser.screen_mut();
                    if screen.alternate_screen() {
                        let seq: &[u8] = if n > 0.0 { b"\x1b[A" } else { b"\x1b[B" };
                        for _ in 0..(n.abs() as usize) {
                            out.extend(seq);
                        }
                    } else {
                        let to = (screen.scrollback() as i64 + n as i64).max(0) as usize;
                        screen.set_scrollback(to);
                    }
                }
            }

            // ----- clavier -----
            if focused {
                let (events, alt) = ui.input(|i| (i.events.clone(), i.modifiers.alt));
                let screen = parser.screen();
                let app_cursor = screen.application_cursor();
                let bracketed = screen.bracketed_paste();
                let mut scroll: i64 = 0;
                let mut typed = false;
                for ev in events {
                    match ev {
                        Event::Text(t) => {
                            if alt {
                                out.push(0x1b);
                            }
                            out.extend(t.bytes());
                            typed = true;
                        }
                        Event::Paste(t) => {
                            paste(&mut out, &t, bracketed);
                            typed = true;
                        }
                        Event::Copy => match self.selection_range(screen) {
                            Some((a, b)) => {
                                ui.ctx().copy_text(screen.contents_between(a.0, a.1, b.0, b.1 + 1));
                                self.selection = None;
                            }
                            None => {
                                out.push(0x03); // Ctrl+C
                                typed = true;
                            }
                        },
                        Event::Cut => {
                            out.push(0x18); // Ctrl+X (nano...)
                            typed = true;
                        }
                        Event::Key { key, physical_key, pressed: true, modifiers, .. } => {
                            // Ctrl+Alt = AltGr sous Windows : caractere de la disposition clavier
                            let altgr = (modifiers.ctrl && modifiers.alt)
                                .then(|| physical_key.and_then(|k| altgr_char(k, modifiers.shift)))
                                .flatten();
                            if exited && key == Key::Enter {
                                reconnect = true;
                            } else if let Some(s) = altgr {
                                out.extend(s.bytes());
                                typed = true;
                            } else if modifiers.shift && key == Key::PageUp {
                                scroll += rows as i64 - 1;
                            } else if modifiers.shift && key == Key::PageDown {
                                scroll -= rows as i64 - 1;
                            } else if let Some(seq) = key_seq(key, modifiers, app_cursor) {
                                out.extend(seq);
                                typed = true;
                            }
                        }
                        _ => {}
                    }
                }
                let screen = parser.screen_mut();
                if typed {
                    // saisie : retour en bas, selection abandonnee
                    screen.set_scrollback(0);
                    self.selection = None;
                } else if scroll != 0 {
                    let to = (screen.scrollback() as i64 + scroll).max(0) as usize;
                    screen.set_scrollback(to);
                }
            }

            // ----- dessin -----
            let screen = parser.screen();
            let sel = self.selection_range(screen);
            paint_screen(ui, inner, screen, (cw, rh), sel, focused && !exited);

            if !shared.seen_text.load(Ordering::Relaxed) && !exited {
                let time = ui.input(|i| i.time);
                let msg = if crate::runner::demo_mode() { "Démarrage…".to_string() } else { format!("Connexion à {}…", cfg.target()) };
                let c = rect.center();
                ui.painter().text(c + vec2(0.0, 14.0), Align2::CENTER_CENTER, msg, prop(14.0), MUTED);
                crate::ui::status_dot(ui.painter(), c - vec2(0.0, 12.0), ACCENT, true, time);
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            }
            if exited {
                let band = Rect::from_min_max(pos2(rect.left() + 10.0, rect.bottom() - 40.0), pos2(rect.right() - 10.0, rect.bottom() - 8.0));
                let p = ui.painter();
                p.rect_filled(band, CornerRadius::same(8), tint(SURFACE_2, 235));
                p.rect_stroke(band, CornerRadius::same(8), Stroke::new(1.0, tint(WARN, 110)), StrokeKind::Inside);
                p.text(
                    band.center(),
                    Align2::CENTER_CENTER,
                    "Session fermée  ·  Entrée pour se reconnecter",
                    prop(13.0),
                    TEXT_2,
                );
            }
            if parser.screen().scrollback() > 0 {
                let label = format!("↑ historique : {} lignes  ·  Maj+PgDn ou saisie pour revenir", parser.screen().scrollback());
                let g = ui.painter().layout_no_wrap(label, prop(12.0), TEXT_2);
                let r = Rect::from_min_size(pos2(rect.right() - g.size().x - 30.0, rect.top() + 8.0), g.size() + vec2(16.0, 8.0));
                ui.painter().rect_filled(r, CornerRadius::same(6), tint(SURFACE_3, 230));
                ui.painter().galley(r.min + vec2(8.0, 4.0), g, TEXT_2);
            }
        }

        if reconnect {
            self.restart();
            ui.ctx().request_repaint();
        } else if !exited {
            shared.send(&out);
        }
    }
}

/// Collage : fins de ligne en `\r`, encadre si l'application le demande.
fn paste(out: &mut Vec<u8>, text: &str, bracketed: bool) {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        out.extend(b"\x1b[200~");
    }
    out.extend(text.bytes());
    if bracketed {
        out.extend(b"\x1b[201~");
    }
}

/// Mot sous le curseur (double-clic).
fn word_at(screen: &vt100::Screen, (r, c): Cell, cols: u16) -> Option<(Cell, Cell)> {
    let is_word = |col: u16| {
        screen
            .cell(r, col)
            .map(|cell| cell.contents())
            .is_some_and(|s| !s.is_empty() && !s.chars().all(|ch| ch.is_whitespace() || "\"'`()[]{}<>|;,".contains(ch)))
    };
    if !is_word(c) {
        return None;
    }
    let mut a = c;
    while a > 0 && is_word(a - 1) {
        a -= 1;
    }
    let mut b = c;
    while b + 1 < cols && is_word(b + 1) {
        b += 1;
    }
    Some(((r, a), (r, b)))
}

/// Code de balayage (position physique, disposition US) des touches de caracteres.
fn scancode(k: Key) -> Option<u32> {
    use Key::*;
    Some(match k {
        Num1 => 0x02, Num2 => 0x03, Num3 => 0x04, Num4 => 0x05, Num5 => 0x06,
        Num6 => 0x07, Num7 => 0x08, Num8 => 0x09, Num9 => 0x0A, Num0 => 0x0B,
        Minus => 0x0C, Equals => 0x0D,
        Q => 0x10, W => 0x11, E => 0x12, R => 0x13, T => 0x14, Y => 0x15, U => 0x16,
        I => 0x17, O => 0x18, P => 0x19, OpenBracket => 0x1A, CloseBracket => 0x1B,
        A => 0x1E, S => 0x1F, D => 0x20, F => 0x21, G => 0x22, H => 0x23, J => 0x24,
        K => 0x25, L => 0x26, Semicolon => 0x27, Quote => 0x28, Backtick => 0x29,
        Backslash => 0x2B, Z => 0x2C, X => 0x2D, C => 0x2E, V => 0x2F, B => 0x30,
        N => 0x31, M => 0x32, Comma => 0x33, Period => 0x34, Slash => 0x35,
        _ => return None,
    })
}

/// Caractere produit par Ctrl+Alt+touche (equivalent d'AltGr) dans la disposition
/// clavier active, ex. Ctrl+Alt+6 -> `|` en AZERTY. None si la touche n'en produit pas.
/// (Avec la vraie touche AltGr, winit fournit deja le texte.)
fn altgr_char(physical: Key, shift: bool) -> Option<String> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyboardLayout(thread: u32) -> isize;
        fn MapVirtualKeyExW(code: u32, map_type: u32, hkl: isize) -> u32;
        fn ToUnicodeEx(vk: u32, scan: u32, state: *const u8, buf: *mut u16, len: i32, flags: u32, hkl: isize) -> i32;
    }
    const MAPVK_VSC_TO_VK_EX: u32 = 3;
    const NO_STATE_CHANGE: u32 = 4;
    let scan = scancode(physical)?;
    let mut state = [0u8; 256];
    for vk in [0x11, 0x12, 0xA2, 0xA4] {
        state[vk] = 0x80; // VK_CONTROL, VK_MENU, VK_LCONTROL, VK_LMENU
    }
    if shift {
        state[0x10] = 0x80;
        state[0xA0] = 0x80;
    }
    let mut buf = [0u16; 8];
    // SAFETY: appels Win32 sans effet de bord (NO_STATE_CHANGE), tampons de taille annoncee.
    let n = unsafe {
        let hkl = GetKeyboardLayout(0);
        let vk = MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, hkl);
        if vk == 0 {
            return None;
        }
        ToUnicodeEx(vk, scan, state.as_ptr(), buf.as_mut_ptr(), buf.len() as i32, NO_STATE_CHANGE, hkl)
    };
    // n < 0 : touche morte (~ ` ^...) -> sa forme isolee, dans buf[0]
    let len = match n {
        0 => return None,
        n if n < 0 => 1,
        n => n as usize,
    };
    let s = String::from_utf16_lossy(&buf[..len]);
    (!s.is_empty() && !s.chars().any(char::is_control)).then_some(s)
}

/// Sequence envoyee pour une touche speciale (xterm).
fn key_seq(key: Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let code = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let cursor = |f: char| -> Vec<u8> {
        if code > 1 {
            format!("\x1b[1;{code}{f}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{f}").into_bytes()
        } else {
            format!("\x1b[{f}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if code > 1 { format!("\x1b[{n};{code}~").into_bytes() } else { format!("\x1b[{n}~").into_bytes() }
    };
    let ss3 = |f: char| -> Vec<u8> {
        if code > 1 { format!("\x1b[1;{code}{f}").into_bytes() } else { format!("\x1bO{f}").into_bytes() }
    };
    let esc = |b: u8| -> Vec<u8> { if m.alt { vec![0x1b, b] } else { vec![b] } };

    Some(match key {
        Key::Enter => esc(b'\r'),
        Key::Backspace => esc(if m.ctrl { 0x08 } else { 0x7f }),
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::Escape => b"\x1b".to_vec(),
        Key::ArrowUp => cursor('A'),
        Key::ArrowDown => cursor('B'),
        Key::ArrowRight => cursor('C'),
        Key::ArrowLeft => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => ss3('P'),
        Key::F2 => ss3('Q'),
        Key::F3 => ss3('R'),
        Key::F4 => ss3('S'),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        _ if m.ctrl => {
            // Ctrl+lettre -> caractere de controle (Ctrl+C/X/V arrivent en Copy/Cut/Paste)
            let name = key.name();
            let b = match key {
                Key::Space => 0,
                Key::OpenBracket => 0x1b,
                Key::Backslash => 0x1c,
                Key::CloseBracket => 0x1d,
                Key::Minus => 0x1f,
                _ if name.len() == 1 && name.as_bytes()[0].is_ascii_uppercase() => name.as_bytes()[0] - b'A' + 1,
                _ => return None,
            };
            esc(b)
        }
        _ => return None,
    })
}

/// Couleur d'une cellule (None = couleur par defaut).
fn vt_color(c: vt100::Color, bold: bool) -> Option<Color32> {
    let c = match c {
        vt100::Color::Default => return None,
        vt100::Color::Idx(i) => crate::ansi::Color::Idx(i),
        vt100::Color::Rgb(r, g, b) => crate::ansi::Color::Rgb(r, g, b),
    };
    ansi_color(c, bold)
}

/// Apparence resolue d'une cellule : deux cellules voisines identiques forment un seul segment.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    fg: Color32,
    bg: Option<Color32>,
    italic: bool,
    underline: bool,
}

fn look(cell: &vt100::Cell, selected: bool) -> Look {
    let mut fg = vt_color(cell.fgcolor(), cell.bold()).unwrap_or(if cell.bold() { Color32::WHITE } else { TERM_FG });
    let mut bg = vt_color(cell.bgcolor(), false);
    if cell.inverse() {
        let new_bg = fg;
        fg = bg.unwrap_or(TERM_BG);
        bg = Some(new_bg);
    }
    if cell.dim() {
        fg = fg.gamma_multiply(0.6);
    }
    if selected {
        bg = Some(tint(ACCENT, 110));
        fg = TEXT;
    }
    Look { fg, bg, italic: cell.italic(), underline: cell.underline() }
}

fn paint_screen(
    ui: &Ui,
    inner: Rect,
    screen: &vt100::Screen,
    (cw, rh): (f32, f32),
    sel: Option<(Cell, Cell)>,
    focused: bool,
) {
    let p = ui.painter().with_clip_rect(inner.expand(4.0));
    let fnt = font();
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let in_sel = |r: u16, c: u16| sel.is_some_and(|(a, b)| (r, c) >= a && (r, c) <= b);
    let x_of = |c: u16| inner.left() + c as f32 * cw;

    for r in 0..rows {
        let y = inner.top() + r as f32 * rh;
        let mut c = 0;
        while c < cols {
            let Some(cell) = screen.cell(r, c) else { break };
            if cell.is_wide_continuation() {
                c += 1;
                continue;
            }
            let lk = look(cell, in_sel(r, c));
            let start = c;
            let mut text = String::new();
            if cell.is_wide() {
                text.push_str(cell.contents());
                c += 2;
            } else {
                while c < cols {
                    let Some(cell) = screen.cell(r, c) else { break };
                    if cell.is_wide() || cell.is_wide_continuation() || look(cell, in_sel(r, c)) != lk {
                        break;
                    }
                    let s = cell.contents();
                    text.push_str(if s.is_empty() { " " } else { s });
                    c += 1;
                }
            }
            let run = Rect::from_min_max(pos2(x_of(start), y), pos2(x_of(c), y + rh));
            if let Some(bg) = lk.bg {
                p.rect_filled(run, CornerRadius::ZERO, bg);
            }
            if !text.trim().is_empty() {
                let mut job = LayoutJob::single_section(
                    text,
                    TextFormat {
                        font_id: fnt.clone(),
                        color: lk.fg,
                        italics: lk.italic,
                        underline: if lk.underline { Stroke::new(1.0, lk.fg) } else { Stroke::NONE },
                        ..Default::default()
                    },
                );
                job.wrap.max_width = f32::INFINITY;
                let g = ui.painter().layout_job(job);
                p.galley(run.min, g, lk.fg);
            }
        }
    }

    // curseur (masque quand on remonte dans l'historique)
    if screen.scrollback() == 0 && !screen.hide_cursor() {
        let (r, c) = screen.cursor_position();
        if r < rows && c < cols {
            let wide = screen.cell(r, c).is_some_and(|x| x.is_wide());
            let w = if wide { 2.0 * cw } else { cw };
            let rect = Rect::from_min_size(pos2(x_of(c), inner.top() + r as f32 * rh), vec2(w, rh));
            if focused {
                p.rect_filled(rect, CornerRadius::same(1), ACCENT_2);
                if let Some(cell) = screen.cell(r, c)
                    && cell.has_contents()
                {
                    p.text(rect.min, Align2::LEFT_TOP, cell.contents(), fnt.clone(), TERM_BG);
                }
            } else {
                p.rect_stroke(rect, CornerRadius::same(1), Stroke::new(1.0, tint(ACCENT_2, 180)), StrokeKind::Inside);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn wait_for(s: &Session, what: impl Fn(&Session) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if what(s) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn screen_text(s: &Session) -> String {
        s.shared.parser.lock().unwrap().screen().contents()
    }

    #[test]
    fn keys() {
        let none = Modifiers::NONE;
        assert_eq!(key_seq(Key::ArrowUp, none, false).unwrap(), b"\x1b[A");
        assert_eq!(key_seq(Key::ArrowUp, none, true).unwrap(), b"\x1bOA");
        assert_eq!(key_seq(Key::ArrowLeft, Modifiers::CTRL, false).unwrap(), b"\x1b[1;5D");
        assert_eq!(key_seq(Key::D, Modifiers::CTRL, false).unwrap(), [0x04]);
        assert_eq!(key_seq(Key::Delete, none, false).unwrap(), b"\x1b[3~");
        assert_eq!(key_seq(Key::Enter, none, false).unwrap(), b"\r");
        assert!(key_seq(Key::A, none, false).is_none()); // arrive en Event::Text
    }

    #[test]
    fn conpty_interactive_session() {
        let s = Session::spawn(CommandBuilder::new("cmd.exe"), 24, 100, egui::Context::default()).unwrap();
        assert!(wait_for(&s, |s| screen_text(s).contains('>')), "pas d'invite : {:?}", screen_text(&s));
        s.shared.send(b"echo term_ok_%COMSPEC:~0,1%\r");
        assert!(wait_for(&s, |s| screen_text(s).contains("term_ok_C")), "{:?}", screen_text(&s));
        s.shared.send(b"exit\r");
        assert!(wait_for(&s, |s| s.exit().is_some()), "la session ne se termine pas");
        assert_eq!(s.exit().unwrap(), "session terminée");
    }
}

#[cfg(test)]
mod pi_tests {
    use super::*;
    use std::time::Instant;

    /// Connexion reelle au Pi (lancer avec `cargo t -- --ignored`).
    #[test]
    #[ignore]
    fn ssh_session_on_pi() {
        let cfg = Config::load().unwrap();
        let s = Session::start(&cfg, 30, 120, egui::Context::default()).unwrap();
        let text = || s.shared.parser.lock().unwrap().screen().contents();
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end && !text().contains('$') {
            thread::sleep(Duration::from_millis(100));
        }
        s.shared.send(b"echo pi_$((6*7)); pwd; tput cols\r");
        while Instant::now() < end && !text().contains("pi_42") {
            thread::sleep(Duration::from_millis(100));
        }
        let t = text();
        println!("--- ecran ---\n{t}\n--- titre : {:?}", s.shared.parser.lock().unwrap().callbacks().title);
        assert!(t.contains("pi_42"));
        assert!(t.contains(&cfg.pi.dir));
        s.shared.send(b"exit\r");
        while Instant::now() < end && s.exit().is_none() {
            thread::sleep(Duration::from_millis(100));
        }
        println!("fin : {:?}", s.exit());
    }
}
