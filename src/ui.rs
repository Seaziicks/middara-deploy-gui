//! Rendu de l'interface : en-tete, panneau de pilotage (cibles, progression, timeline)
//! et terminal de logs.

use crate::backend::{Backend, Health};
use crate::config::Config;
use crate::health::{Disk, Level, Topic};
use crate::exec::{fmt_bytes, fmt_secs, LogKind, LogLine};
use crate::guide;
use crate::history;
use crate::runner::{files_summary, Blocked, FileProgress, FileState, Outcome, Pause, StepState};
use crate::theme::*;
use crate::{App, DockerState, StepView, View};
use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, Id,
    Layout, Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, TextFormat,
    TextWrapMode, Ui, UiBuilder,
};
use std::time::Duration;

const LINE_H: f32 = 19.0;
const HEAD_H: f32 = 44.0;
const XFER_H: f32 = 46.0;
const GUTTER: f32 = 52.0;
const LOG_FONT: f32 = 12.5;

fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Statistiques d'un fichier selon son etat.
fn file_stats(f: &FileProgress) -> String {
    match f.state {
        FileState::Pending => {
            if f.total > 0 {
                format!("en attente · {}{}", if f.approx { "≈ " } else { "" }, fmt_bytes(f.total))
            } else {
                "en attente".into()
            }
        }
        FileState::Running => {
            let mut s = if f.total > 0 {
                let approx = if f.approx { "≈ " } else { "" };
                format!("{} / {approx}{}", fmt_bytes(f.done), fmt_bytes(f.total))
            } else {
                fmt_bytes(f.done)
            };
            if f.rate > 0.0 {
                s += &format!("  ·  {}/s", fmt_bytes(f.rate as u64));
            }
            if let Some(eta) = f.eta() {
                s += &format!("  ·  reste {}", fmt_dur(eta));
            }
            s
        }
        FileState::Done => format!(
            "{}  ·  {}  ·  moy. {}/s",
            fmt_bytes(f.done),
            fmt_secs(f.elapsed),
            fmt_bytes(f.avg_rate() as u64)
        ),
        FileState::Failed => format!("échec après {}", fmt_bytes(f.done)),
    }
}

/// Version texte d'une ligne-barre (pour "Copier").
pub fn transfer_text(f: &FileProgress) -> String {
    let frac = f.fraction().unwrap_or(0.0);
    let filled = (frac * 20.0).round() as usize;
    format!(
        "[{}{}] {:>3.0}%  {}  —  {}",
        "█".repeat(filled),
        "░".repeat(20 - filled),
        frac * 100.0,
        f.name,
        file_stats(f).replace("  ·  ", " · ")
    )
}

fn file_colors(f: &FileProgress) -> (Color32, Color32) {
    match f.state {
        FileState::Done => (OK, CYAN),
        FileState::Failed => (ERR, ERR),
        _ => (ACCENT, ACCENT_2),
    }
}

/// Barre d'un fichier : remplie, en cours (determinee ou non) ou vide.
fn file_bar(p: &egui::Painter, rect: Rect, f: &FileProgress, time: f64) {
    let (a, b) = file_colors(f);
    match (f.state, f.fraction()) {
        (FileState::Running, None) => indeterminate_bar(p, rect, time, ACCENT),
        (FileState::Pending, _) => progress_bar(p, rect, 0.0, a, b),
        (_, frac) => progress_bar(p, rect, frac.unwrap_or(0.0), a, b),
    }
}

/// Barre divisee en autant de segments que de fichiers.
fn segmented_bar(p: &egui::Painter, rect: Rect, files: &[FileProgress], time: f64) -> Vec<Rect> {
    let n = files.len().max(1) as f32;
    let gap = 6.0;
    let w = ((rect.width() - gap * (n - 1.0)) / n).max(4.0);
    files
        .iter()
        .enumerate()
        .map(|(k, f)| {
            let seg = Rect::from_min_size(pos2(rect.left() + k as f32 * (w + gap), rect.top()), vec2(w, rect.height()));
            file_bar(p, seg, f, time);
            seg
        })
        .collect()
}

/// Fraction globale des fichiers (ponderee par la taille si connue).
fn files_fraction(files: &[FileProgress]) -> Option<f32> {
    let (done, total, _) = files_summary(files);
    if files.iter().all(|f| f.state == FileState::Done) {
        return Some(1.0);
    }
    (total > 0).then(|| (done as f64 / total as f64).min(1.0) as f32)
}

fn state_color(st: &StepState) -> Color32 {
    match st {
        StepState::Pending | StepState::Skipped(_) => MUTED,
        StepState::Running(_) => ACCENT,
        StepState::Done(..) => OK,
        StepState::Warning(_) => WARN,
        StepState::Failed(_) => ERR,
    }
}

fn section(ui: &mut Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(RichText::new(title).font(sb(11.0)).extra_letter_spacing(1.3).color(MUTED));
    });
    ui.add_space(2.0);
}

/// Texte sur une ligne, tronque avec "…".
fn one_line(ui: &Ui, text: &str, font: egui::FontId, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::single_section(text.to_string(), TextFormat::simple(font, color));
    job.wrap.max_width = max_w.max(10.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.painter().layout_job(job)
}

/// Texte pose sur la meme ligne de base qu'un voisin ecrit en `beside`, dans une rangee centree :
/// egui centre les hauteurs de ligne, et deux polices differentes s'y retrouvent decalees.
fn label_beside(ui: &mut Ui, text: &str, font: egui::FontId, color: Color32, beside: egui::FontId) -> Response {
    // Ligne de base, depuis le milieu de la ligne
    let baseline = |g: &egui::Galley| {
        g.rows.first().and_then(|r| r.glyphs.first().map(|c| r.pos.y + c.pos.y)).unwrap_or(0.0) - g.size().y / 2.0
    };
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let neighbour = ui.painter().layout_no_wrap("0".into(), beside, color);
    let shift = baseline(&neighbour) - baseline(&galley);
    let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
    ui.painter().galley(rect.min + vec2(0.0, shift), galley, color);
    resp
}

/// Pastille arrondie (fond + bordure) contenant une rangee d'elements.
fn chip<R>(ui: &mut Ui, fill: Color32, stroke: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| ui.horizontal(add).inner)
        .inner
}

/// Bouton principal : degrade, halo, texte blanc.
fn primary_button(ui: &mut Ui, text: &str, size: egui::Vec2) -> Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let p = ui.painter();
    let (mut a, mut b) = (ACCENT, ACCENT_2);
    if resp.is_pointer_button_down_on() {
        a = lerp(a, Color32::BLACK, 0.15);
        b = lerp(b, Color32::BLACK, 0.15);
    } else if resp.hovered() {
        a = lerp(a, Color32::WHITE, 0.1);
        b = lerp(b, Color32::WHITE, 0.1);
    }
    let shadow = egui::Shadow { offset: [0, 6], blur: 22, spread: 0, color: tint(ACCENT, 80) };
    p.add(shadow.as_shape(rect, CornerRadius::same(12)));
    gradient_rect(p, rect, 12.0, a, b);
    p.text(rect.center(), Align2::CENTER_CENTER, text, sb(14.5), Color32::WHITE);
    resp
}

fn glyph(p: &egui::Painter, kind: &StepState, c: egui::Pos2, size: f32, color: Color32) {
    match kind {
        StepState::Done(..) => draw_check(p, c, size, color),
        StepState::Failed(_) => draw_cross(p, c, size, color),
        StepState::Warning(_) => draw_bang(p, c, size, color),
        _ => draw_dash(p, c, size, color),
    }
}

impl App {
    pub(crate) fn draw(&mut self, ui: &mut Ui) {
        let cfg = match &self.cfg {
            Ok(c) => c.clone(),
            Err(e) => {
                let e = e.clone();
                let mut reload = false;
                egui::CentralPanel::default_margins()
                    .frame(egui::Frame::NONE.fill(BG).inner_margin(Margin::same(40)))
                    .show(ui, |ui| {
                        card().show(ui, |ui| {
                            ui.label(RichText::new("Configuration à compléter").font(sb(18.0)).color(ERR));
                            ui.add_space(6.0);
                            ui.label(RichText::new(e).color(TEXT_2));
                            ui.add_space(8.0);
                            reload = ui.button("↻  Relire la configuration").clicked();
                        });
                        // nouveau PC : le guide explique quoi installer et remplir
                        ui.add_space(16.0);
                        card().inner_margin(Margin::ZERO).show(ui, |ui| guide::show(ui, &Config::default()));
                    });
                if reload {
                    self.reload_config();
                }
                return;
            }
        };

        egui::Panel::top("header")
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(BG).inner_margin(Margin { left: 22, right: 22, top: 16, bottom: 12 }))
            .show(ui, |ui| self.header(ui, &cfg));

        egui::Panel::left("side")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(420.0)
            .frame(egui::Frame::NONE.fill(BG).inner_margin(Margin { left: 14, right: 2, top: 0, bottom: 10 }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin { left: 8, right: 14, top: 6, bottom: 14 })
                        .show(ui, |ui| self.sidebar(ui, &cfg));
                });
            });

        egui::CentralPanel::default_margins()
            .frame(egui::Frame::NONE.fill(BG).inner_margin(Margin { left: 6, right: 22, top: 6, bottom: 22 }))
            .show(ui, |ui| self.terminal(ui, &cfg));

        let ctx = ui.ctx().clone();
        self.modals(&ctx);
    }

    // ---------- En-tete ----------

    fn header(&mut self, ui: &mut Ui, cfg: &Config) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::hover());
            let p = ui.painter();
            p.add(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: tint(ACCENT, 70) }
                .as_shape(rect, CornerRadius::same(12)));
            gradient_rect(p, rect, 12.0, ACCENT, ACCENT_2);
            p.text(rect.center(), Align2::CENTER_CENTER, "M", sb(20.0), Color32::WHITE);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("Middara").font(sb(17.0)).color(TEXT));
                ui.label(RichText::new("Console de déploiement").size(12.5).color(MUTED));
            });
            ui.add_space(22.0);
            chip(ui, SURFACE, BORDER_SOFT, |ui| {
                ui.label(RichText::new("⇄").color(ACCENT));
                ui.label(RichText::new(format!("{}:{}", cfg.short_target(), cfg.pi.dir)).font(mono(12.0)).color(TEXT_2))
                    .on_hover_text(cfg.target());
            });
            if let Some(r) = &self.health.report
                && !r.disks.is_empty()
            {
                ui.add_space(4.0);
                disk_gauges(ui, &r.disks);
            }

            // A droite (layout de droite a gauche : elements ajoutes dans l'ordre inverse)
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.guide_button(ui);
                self.docker_status(ui);
            });
        });
    }

    /// Bouton "?" : affiche le guide de connexion, un second clic revient au journal.
    fn guide_button(&mut self, ui: &mut Ui) {
        let active = self.view == View::Guide;
        let mut button = egui::Button::new(RichText::new("?").font(sb(15.0)))
            .min_size(vec2(32.0, 32.0))
            .corner_radius(CornerRadius::same(255));
        if active {
            button = button.fill(tint(ACCENT, 60)).stroke(Stroke::new(1.0, tint(ACCENT, 160)));
        }
        let hint = if active { "Fermer le guide" } else { "Guide : se connecter au Pi à distance (Tailscale)" };
        if ui.add(button).on_hover_text(hint).clicked() {
            self.view = if active { View::Log } else { View::Guide };
        }
    }

    fn docker_status(&mut self, ui: &mut Ui) {
        let running = self.running();
        let refresh = |ui: &mut Ui| {
            ui.add(
                egui::Button::new(RichText::new("↻").size(15.0))
                    .min_size(vec2(32.0, 32.0))
                    .corner_radius(CornerRadius::same(255)),
            )
            .on_hover_text("Revérifier Docker")
            .clicked()
        };
        match &self.docker {
            DockerState::Checking => {
                chip(ui, SURFACE, BORDER_SOFT, |ui| {
                    ui.label(RichText::new("Vérification de Docker…").size(13.0).color(TEXT_2));
                    ui.add(egui::Spinner::new().size(12.0).color(TEXT_2));
                });
            }
            DockerState::Running(v) => {
                let v = v.clone();
                if refresh(ui) {
                    self.check_docker();
                }
                chip(ui, tint(OK, 16), tint(OK, 70), |ui| {
                    label_beside(ui, &v, mono(12.0), TEXT_2, sb(13.0));
                    ui.label(RichText::new("Docker").font(sb(13.0)).color(TEXT));
                    let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    glow_dot(ui.painter(), r.center(), OK);
                });
            }
            DockerState::Stopped(reason) => {
                let reason = reason.clone();
                if refresh(ui) {
                    self.check_docker();
                }
                if !running && primary_button(ui, "Lancer Docker", vec2(130.0, 32.0)).clicked() {
                    self.start_docker();
                }
                chip(ui, tint(ERR, 16), tint(ERR, 80), |ui| {
                    ui.label(RichText::new("Docker arrêté").font(sb(13.0)).color(ERR))
                        .on_hover_text(reason);
                    let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    glow_dot(ui.painter(), r.center(), ERR);
                });
            }
            DockerState::Starting(t) => {
                let elapsed = fmt_dur(t.elapsed());
                chip(ui, tint(WARN, 16), tint(WARN, 80), |ui| {
                    label_beside(ui, &elapsed, mono(12.0), TEXT_2, sb(13.0));
                    ui.label(RichText::new("Démarrage de Docker…").font(sb(13.0)).color(WARN));
                    ui.add(egui::Spinner::new().size(12.0).color(WARN));
                });
            }
        }
    }

    // ---------- Panneau de gauche ----------

    fn sidebar(&mut self, ui: &mut Ui, cfg: &Config) {
        section(ui, "CIBLES");
        if self.busy() {
            // Pendant l'execution : resume compact, la place va a la timeline.
            let targets = [
                (self.plan.back, "⚙", "Backend", ACCENT_2),
                (self.plan.front, "◈", "Frontend", ACCENT),
                (self.plan.db_sync, "⇅", "Synchro base", CYAN),
            ];
            card().inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    for (on, icon, name, color) in targets {
                        if on {
                            chip(ui, tint(color, 20), tint(color, 90), |ui| {
                                ui.label(RichText::new(icon).color(color));
                                ui.label(RichText::new(name).font(sb(13.0)).color(TEXT));
                            });
                        }
                    }
                });
            });
        } else {
            card().inner_margin(Margin::same(8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                target_tile(ui, &mut self.plan.back, false, "⚙", "Backend", "Spring Boot · Gradle → image ARM64", ACCENT_2);
                target_tile(ui, &mut self.plan.front, false, "◈", "Frontend", "Angular → image nginx ARM64", ACCENT);
                target_tile(ui, &mut self.plan.db_sync, false, "⇅", "Synchro base", "Dump prod vérifié → base locale", CYAN);
            });
        }
        ui.add_space(14.0);
        self.pause_card(ui);
        self.action_button(ui);

        if self.steps.is_empty()
            && !self.busy()
            && let Some(last) = &self.last
        {
            ui.add_space(18.0);
            section(ui, "DERNIER DÉPLOIEMENT");
            last_deploy_card(ui, last);
        }

        if self.finished.is_some() {
            ui.add_space(14.0);
            self.outcome_card(ui);
        }
        if !self.steps.is_empty() {
            ui.add_space(18.0);
            section(ui, "PROGRESSION");
            self.progress_card(ui);
            ui.add_space(18.0);
            section(ui, "ÉTAPES");
            self.timeline(ui);
        }

        ui.add_space(16.0);
        let src = match &cfg.source {
            Some(p) => format!("Config : {}", p.display()),
            None => "Config : valeurs par défaut (pas de deploy.toml)".into(),
        };
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(RichText::new(src).size(11.0).color(MUTED));
        });
    }

    /// Pi, Docker Hub ou registre npm injoignable : le deploiement attend que le VPN soit coupe ou
    /// active, et que l'on clique.
    fn pause_card(&mut self, ui: &mut Ui) {
        let Some(pause) = self.pause else { return };
        let (title, todo, still, button, checking) = match pause.blocked() {
            Blocked::Pi => (
                "En pause : le Pi est injoignable",
                "Coupez le VPN d'entreprise, puis cliquez sur « Reprendre ». Rien n'a encore été envoyé.",
                "Toujours injoignable. Vérifiez que le VPN est bien coupé et que Tailscale est actif, puis réessayez.",
                "▶   VPN coupé, reprendre",
                "Connexion au Pi…",
            ),
            Blocked::Npm => (
                "En pause : le registre npm est injoignable",
                "Il faut probablement activer le VPN d'entreprise. Cliquez ensuite sur « Reprendre » : seul npm ci \
                 sera relancé.",
                "npm ci échoue encore. Vérifiez que le VPN est bien connecté, puis réessayez. La cause exacte est \
                 dans le journal de npm, dont le chemin est affiché à droite.",
                "▶   VPN activé, reprendre",
                "Reprise de npm ci…",
            ),
            Blocked::DockerHub => (
                "En pause : Docker Hub est injoignable",
                "Il faut probablement activer le VPN d'entreprise. Cliquez ensuite sur « Reprendre » : seule cette \
                 image sera reconstruite.",
                "Toujours injoignable. Vérifiez que le VPN est bien connecté et que BUILD_PROXY est rempli dans \
                 .env.local, puis réessayez.",
                "▶   VPN activé, reprendre",
                "Reprise du build…",
            ),
        };
        let mut clicked = false;
        let card = egui::Frame::NONE
            .fill(tint(WARN, 20))
            .stroke(Stroke::new(1.0, tint(WARN, 100)))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).font(sb(14.5)).color(TEXT));
                let text = if matches!(pause, Pause::Waiting { retried: true, .. }) { still } else { todo };
                ui.label(RichText::new(text).size(12.5).color(TEXT_2));
                ui.add_space(8.0);
                if matches!(pause, Pause::Checking(_)) {
                    ui.horizontal(|ui| {
                        ui.set_min_height(44.0);
                        ui.add(egui::Spinner::new().size(13.0).color(WARN));
                        ui.label(RichText::new(checking).color(WARN));
                    });
                } else {
                    let w = ui.available_width();
                    clicked = primary_button(ui, button, vec2(w, 44.0)).clicked();
                }
            });
        if std::mem::take(&mut self.scroll_to_pause) {
            ui.scroll_to_rect(card.response.rect.expand(8.0), None);
        }
        ui.add_space(12.0);
        if clicked {
            self.resume_run();
        }
    }

    fn action_button(&mut self, ui: &mut Ui) {
        let w = ui.available_width();
        if self.busy() {
            if self.pending.is_some() {
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.add(egui::Spinner::new().size(13.0).color(WARN));
                    ui.label(RichText::new("En attente de Docker…").color(WARN));
                });
                ui.add_space(6.0);
            }
            let cancelling = self.cancel.load(std::sync::atomic::Ordering::Relaxed) && self.running();
            let (rect, resp) = ui.allocate_exact_size(vec2(w, 48.0), Sense::click());
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
            let p = ui.painter();
            let fill = if resp.hovered() { tint(ERR, 40) } else { tint(ERR, 22) };
            p.rect_filled(rect, CornerRadius::same(12), fill);
            p.rect_stroke(rect, CornerRadius::same(12), Stroke::new(1.0, tint(ERR, 130)), StrokeKind::Inside);
            let label = if cancelling { "Annulation…" } else { "■   Annuler le déploiement" };
            p.text(rect.center(), Align2::CENTER_CENTER, label, sb(14.5), ERR);
            if resp.clicked() && !cancelling {
                self.cancel_run();
            }
        } else if self.plan.is_empty() {
            let (rect, _) = ui.allocate_exact_size(vec2(w, 50.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(rect, CornerRadius::same(12), SURFACE_2);
            p.rect_stroke(rect, CornerRadius::same(12), Stroke::new(1.0, BORDER), StrokeKind::Inside);
            p.text(rect.center(), Align2::CENTER_CENTER, "Sélectionnez au moins une cible", prop(14.0), MUTED);
        } else {
            let n = self.plan.steps().len();
            let resp = primary_button(ui, "▶   Lancer le déploiement", vec2(w, 50.0));
            ui.painter().text(
                pos2(resp.rect.right() - 16.0, resp.rect.center().y),
                Align2::RIGHT_CENTER,
                format!("{n} étapes"),
                prop(12.0),
                tint(Color32::WHITE, 170),
            );
            if resp.clicked() {
                self.request_deploy();
            }
        }
    }

    fn outcome_card(&self, ui: &mut Ui) {
        let Some((outcome, d)) = &self.finished else { return };
        let (title, msg, color, state) = match outcome {
            Outcome::Success => ("Déploiement réussi", String::new(), OK, StepState::Done(Duration::ZERO, None)),
            Outcome::SuccessWithWarning(w) => ("Terminé avec un avertissement", w.clone(), WARN, StepState::Warning(String::new())),
            Outcome::DbSyncFailed => (
                "Déploiement OK, synchro de la base en échec",
                "Les sauvegardes de prod ne sont peut-être pas restaurables : à vérifier !".into(),
                ERR,
                StepState::Warning(String::new()),
            ),
            Outcome::Failed => (
                "Déploiement interrompu",
                "Arrêt sur erreur pour éviter un déploiement corrompu. Cliquez l'étape en échec pour voir ses logs.".into(),
                ERR,
                StepState::Failed(String::new()),
            ),
            Outcome::Cancelled => ("Déploiement annulé", String::new(), WARN, StepState::Warning(String::new())),
        };
        egui::Frame::NONE
            .fill(tint(color, 20))
            .stroke(Stroke::new(1.0, tint(color, 100)))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 15.0, color);
                    glyph(ui.painter(), &state, r.center(), 15.0, BG);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(title).font(sb(14.5)).color(TEXT));
                        if !msg.is_empty() {
                            ui.label(RichText::new(msg).size(12.5).color(TEXT_2));
                        }
                        let when = self.finished_at.map(history::fmt_when).unwrap_or_default();
                        ui.label(
                            RichText::new(format!("Terminé {when}  ·  durée {}", fmt_dur(*d)))
                                .size(12.0)
                                .color(MUTED),
                        );
                    });
                });
            });
    }

    fn progress_card(&self, ui: &mut Ui) {
        let total = self.steps.len().max(1);
        let finished = self
            .steps
            .iter()
            .filter(|s| !matches!(s.state, StepState::Pending | StepState::Running(_)))
            .count();
        let running = self.steps.iter().find(|s| matches!(s.state, StepState::Running(_)));
        let partial = running
            .filter(|s| !s.files.is_empty())
            .and_then(|s| files_fraction(&s.files))
            .unwrap_or(0.0);
        let frac = ((finished as f32 + partial) / total as f32).min(1.0);
        let elapsed = match (&self.finished, self.started) {
            (Some((_, d)), _) => *d,
            (None, Some(t)) => t.elapsed(),
            _ => Duration::ZERO,
        };
        let (a, b) = match &self.finished {
            Some((Outcome::Success, _)) => (OK, CYAN),
            Some((Outcome::Failed | Outcome::DbSyncFailed, _)) => (ERR, WARN),
            Some((Outcome::Cancelled | Outcome::SuccessWithWarning(_), _)) => (WARN, WARN),
            None => (ACCENT, ACCENT_2),
        };

        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{:.0}%", frac * 100.0)).font(sb(28.0)).color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(fmt_dur(elapsed)).font(mono(15.0)).color(TEXT_2));
                });
            });
            ui.add_space(2.0);
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
            progress_bar(ui.painter(), rect, frac, a, b);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let started = self
                    .started_at
                    .map(|t| format!("  ·  démarré à {}", t.format("%H:%M")))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!("{finished} / {} étapes{started}", self.steps.len()))
                        .size(12.5)
                        .color(MUTED),
                );
                if let Some(s) = running {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(s.kind.label()).size(12.5).color(ACCENT));
                    });
                }
            });
        });
    }

    fn timeline(&mut self, ui: &mut Ui) {
        let mut clicked = None;
        let time = ui.input(|i| i.time);
        card().inner_margin(Margin::symmetric(8, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            let n = self.steps.len();
            let mut rects = Vec::with_capacity(n);
            for i in 0..n {
                let phase = self.steps[i].kind.phase();
                let first_of_phase = i == 0 || self.steps[i - 1].kind.phase() != phase;
                if first_of_phase {
                    if i > 0 {
                        ui.add_space(10.0);
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(RichText::new(phase).font(sb(10.5)).extra_letter_spacing(1.3).color(MUTED));
                    });
                    ui.add_space(2.0);
                }
                let up = !first_of_phase;
                let down = i + 1 < n && self.steps[i + 1].kind.phase() == phase;
                let resp = step_row(ui, &self.steps[i], self.selected == Some(i), up, down, time);
                if resp.clicked() {
                    clicked = Some(i);
                }
                rects.push(resp.rect);
            }

            // Pendant le deploiement : garde l'etape en cours et la suivante a l'ecran.
            // Uniquement quand l'etape change (ou s'agrandit pour ses fichiers), pour ne pas
            // empecher le defilement manuel.
            if self.running()
                && let Some(i) = self.steps.iter().position(|s| matches!(s.state, StepState::Running(_)))
            {
                let key = (i, !self.steps[i].files.is_empty());
                if self.autoscroll != Some(key) {
                    self.autoscroll = Some(key);
                    let mut r = rects[i];
                    if let Some(next) = rects.get(i + 1) {
                        r = r.union(*next);
                    }
                    ui.scroll_to_rect(r.expand(8.0), None);
                }
            }
        });
        if let Some(i) = clicked {
            self.toggle_selected(i);
        }
    }

    // ---------- Terminal ----------

    /// Barre d'onglets : journal, etape, Backend a gauche ; Sauvegarde, Certificat et
    /// "Terminal Pi" fixes a droite. Renvoie la vue choisie : (etape selectionnee, vue).
    fn tab_bar(&self, ui: &mut Ui, lines: usize) -> Option<(Option<usize>, View)> {
        let backend_view = self.backend_view();
        let term_view = self.view == View::Term;
        let guide_view = self.view == View::Guide;
        let mut new_view = None;
        egui::Frame::NONE
            .inner_margin(Margin { left: 14, right: 12, top: 10, bottom: 10 })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let log_view = self.log_view();
                    if tab(ui, "Journal complet", log_view && self.selected.is_none(), None).clicked() {
                        new_view = Some((None, View::Log));
                    }
                    if let Some(sel) = self.selected {
                        let active = log_view;
                        let color = self.steps.get(sel).map_or(ACCENT, |s| state_color(&s.state));
                        let label = format!(
                            "{:02} · {}{}",
                            sel + 1,
                            self.steps.get(sel).map_or("", |s| s.kind.label()),
                            if active { "   ✕" } else { "" }
                        );
                        let hint = if active { "Revenir au journal complet" } else { "Afficher les logs de cette étape" };
                        if tab(ui, &label, active, Some(color)).on_hover_text(hint).clicked() {
                            new_view = Some((if active { None } else { Some(sel) }, View::Log));
                        }
                    }
                    if let Some(b) = &self.backend {
                        // place laissee aux onglets fixes, "N lignes" et "Copier"
                        let room = ui.available_width() - 560.0;
                        if backend_tab(ui, b, backend_view, room).clicked() {
                            let v = if backend_view { View::Log } else { View::Backend };
                            new_view = Some((self.selected, v));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if term_tab(ui, &self.term.status(), term_view).clicked() && !term_view {
                            new_view = Some((self.selected, View::Term));
                        }
                        ui.add_space(2.0);
                        for topic in [Topic::Cert, Topic::Backup] {
                            let active = self.view == View::Health(topic);
                            if self.health_tab(ui, topic, active).clicked() && !active {
                                new_view = Some((self.selected, View::Health(topic)));
                            }
                        }
                        ui.add_space(4.0);
                        let (r, _) = ui.allocate_exact_size(vec2(1.0, 22.0), Sense::hover());
                        ui.painter().rect_filled(r, CornerRadius::ZERO, BORDER);
                        ui.add_space(4.0);
                        if term_view {
                            if ui.button("Copier").on_hover_text("Copier la sélection, sinon l'écran").clicked() {
                                ui.ctx().copy_text(self.term.copy_text());
                            }
                        } else if !guide_view {
                            if ui.button("Copier").on_hover_text("Copier les lignes affichées").clicked() {
                                ui.ctx().copy_text(self.logs_text());
                            }
                            ui.label(RichText::new(format!("{lines} lignes")).size(12.0).color(MUTED));
                        }
                    });
                });
            });
        let r = ui.available_rect_before_wrap();
        ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(1.0, BORDER_SOFT));
        new_view
    }

    fn apply_view(&mut self, view: Option<(Option<usize>, View)>) {
        if let Some((sel, v)) = view {
            self.selected = sel;
            self.view = v;
        }
    }

    /// Onglet fixe de sante du Pi : rouge (ou orange) des qu'un point pose probleme.
    fn health_tab(&self, ui: &mut Ui, topic: Topic, active: bool) -> Response {
        let level = self.health.group(topic).map(|g| g.level());
        let checking = self.health.checking();
        let color = level.map_or(MUTED, level_color);
        let alarm = matches!(level, Some(Level::Warn | Level::Err));
        let galley = ui.painter().layout_no_wrap(topic.label().into(), sb(13.0), TEXT);
        let size = galley.size() + vec2(40.0, 12.0);
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        let time = ui.input(|i| i.time);
        let pulse = checking && level.is_none();
        if pulse {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
        let p = ui.painter();
        let (fill, stroke, text) = if alarm {
            let a = if active { 60 } else if resp.hovered() { 46 } else { 30 };
            (tint(color, a), tint(color, if active { 210 } else { 150 }), if active { TEXT } else { color })
        } else if active {
            (tint(ACCENT_2, 40), tint(ACCENT_2, 160), TEXT)
        } else if resp.hovered() {
            (SURFACE_2, BORDER, TEXT)
        } else {
            (SURFACE, BORDER_SOFT, TEXT_2)
        };
        p.rect_filled(rect, CornerRadius::same(8), fill);
        p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, stroke), StrokeKind::Inside);
        status_dot(p, pos2(rect.left() + 15.0, rect.center().y), color, pulse, time);
        p.galley(rect.min + vec2(28.0, 6.0), galley, text);
        let summary = match (self.health.group(topic), &self.health.error) {
            (Some(g), _) => g.summary(),
            (None, Some(e)) => e.clone(),
            (None, None) => "Relevé en cours…".into(),
        };
        resp.on_hover_text(summary)
    }

    /// Bandeau d'un onglet de sante : un point verifie par ligne, date du releve.
    /// Renvoie true si "Actualiser" est clique.
    fn health_strip(&self, ui: &mut Ui, topic: Topic) -> bool {
        let mut refresh = false;
        let time = ui.input(|i| i.time);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if let Some(e) = &self.health.error {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        status_dot(ui.painter(), r.center(), WARN, false, time);
                        ui.label(RichText::new(format!("Dernier relevé impossible : {e}")).size(13.0).color(WARN));
                    });
                }
                match self.health.group(topic) {
                    Some(g) => {
                        for c in &g.checks {
                            let color = level_color(c.level);
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                status_dot(ui.painter(), r.center(), color, false, time);
                                ui.label(RichText::new(&c.title).font(sb(13.5)).color(TEXT));
                                let detail_color = if c.level == Level::Ok { TEXT_2 } else { color };
                                ui.label(RichText::new(&c.detail).size(13.0).color(detail_color));
                            });
                        }
                    }
                    None if self.health.error.is_none() => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(13.0).color(TEXT_2));
                            ui.label(RichText::new("Relevé en cours sur le Raspberry Pi…").color(TEXT_2));
                        });
                    }
                    None => {}
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if self.health.checking() {
                    ui.add(egui::Spinner::new().size(14.0).color(TEXT_2));
                } else if ui.button("↻  Actualiser").on_hover_text("Relever à nouveau l'état du Pi").clicked() {
                    refresh = true;
                }
                if let Some(r) = &self.health.report {
                    ui.label(RichText::new(format!("relevé {}", history::fmt_when(r.at))).size(12.0).color(MUTED));
                }
            });
        });
        refresh
    }

    /// Vue "Terminal Pi" : shell interactif sur le Raspberry Pi.
    fn pi_terminal(&mut self, ui: &mut Ui, cfg: &Config) {
        let mut new_view = None;
        card().inner_margin(Margin::ZERO).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            new_view = self.tab_bar(ui, 0);
            egui::Frame::NONE
                .fill(SURFACE)
                .inner_margin(Margin { left: 16, right: 16, top: 8, bottom: 8 })
                .show(ui, |ui| self.term.strip(ui, cfg));
            let r = ui.available_rect_before_wrap();
            ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(1.0, BORDER_SOFT));
            egui::Frame::NONE
                .fill(TERM_BG)
                .corner_radius(CornerRadius { nw: 0, ne: 0, sw: 13, se: 13 })
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    self.term.show(ui, cfg);
                });
        });
        self.apply_view(new_view);
    }

    /// Vue "Guide" : connexion au Pi a distance.
    fn guide_panel(&mut self, ui: &mut Ui, cfg: &Config) {
        let mut new_view = None;
        card().inner_margin(Margin::ZERO).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            new_view = self.tab_bar(ui, 0);
            guide::show(ui, cfg);
        });
        self.apply_view(new_view);
    }

    fn terminal(&mut self, ui: &mut Ui, cfg: &Config) {
        match self.view {
            View::Term => return self.pi_terminal(ui, cfg),
            View::Guide => return self.guide_panel(ui, cfg),
            _ => {}
        }
        let backend_view = self.backend_view();
        let topic = self.topic();
        let (logs, rows) = self.shown();
        let mut new_view = None;
        let mut new_selection: Option<Option<usize>> = None;
        let mut refresh = false;
        // etape en cours qui copie des fichiers
        let live = self.current_step.filter(|&i| {
            self.log_view()
                && self
                    .steps
                    .get(i)
                    .is_some_and(|s| matches!(s.state, StepState::Running(_)) && !s.files.is_empty())
        });

        card().inner_margin(Margin::ZERO).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            new_view = self.tab_bar(ui, rows.len());

            // Etat du conteneur backend
            if backend_view && let Some(b) = &self.backend {
                egui::Frame::NONE
                    .fill(SURFACE)
                    .inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 })
                    .show(ui, |ui| backend_strip(ui, b));
                let r = ui.available_rect_before_wrap();
                ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(1.0, BORDER_SOFT));
            }

            // Sante du Pi : points verifies
            if let Some(t) = topic {
                egui::Frame::NONE
                    .fill(SURFACE)
                    .inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 })
                    .show(ui, |ui| refresh = self.health_strip(ui, t));
                let r = ui.available_rect_before_wrap();
                ui.painter().line_segment([r.left_top(), r.right_top()], Stroke::new(1.0, BORDER_SOFT));
            }

            // Bandeau de transfert en cours
            if let Some(i) = live {
                egui::Panel::bottom("transfer")
                    .show_separator_line(false)
                    .frame(
                        egui::Frame::NONE
                            .fill(SURFACE)
                            .corner_radius(CornerRadius { nw: 0, ne: 0, sw: 14, se: 14 })
                            .inner_margin(Margin { left: 16, right: 16, top: 12, bottom: 14 }),
                    )
                    .show(ui, |ui| self.transfer_strip(ui, i));
            }

            let radius = if live.is_some() { 0 } else { 13 };
            egui::Frame::NONE
                .fill(TERM_BG)
                .corner_radius(CornerRadius { nw: 0, ne: 0, sw: radius, se: radius })
                .inner_margin(Margin { left: 0, right: 4, top: 4, bottom: 6 })
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    let empty = match &self.backend {
                        _ if topic.is_some() => match &self.health.error {
                            Some(e) => e.clone(),
                            None => "Relevé en cours sur le Raspberry Pi…".into(),
                        },
                        Some(b) if backend_view => match &b.health {
                            Health::Connecting => "Connexion au Raspberry Pi…".to_string(),
                            Health::Unreachable(e) => format!("Raspberry Pi injoignable : {e}"),
                            _ => "En attente des logs du conteneur…".to_string(),
                        },
                        _ if self.steps.is_empty() => "Le journal du déploiement s'affichera ici.".into(),
                        _ => "Aucune ligne pour cette étape.".into(),
                    };
                    self.log_rows(ui, logs, &rows, &empty, &mut new_selection);
                });
        });

        self.apply_view(new_view);
        if let Some(sel) = new_selection {
            self.selected = sel;
            self.view = View::Log;
        }
        if refresh {
            self.health.refresh(cfg, ui.ctx());
        }
    }

    /// Bandeau sous le terminal : une barre divisee en un segment par fichier.
    fn transfer_strip(&self, ui: &mut Ui, step: usize) {
        let s = &self.steps[step];
        let files = &s.files;
        let time = ui.input(|i| i.time);
        let n_done = files.iter().filter(|f| f.state == FileState::Done).count();
        let (done, total, _) = files_summary(files);
        let approx = if files.iter().any(|f| f.approx) { "≈ " } else { "" };

        ui.horizontal(|ui| {
            ui.label(RichText::new("⇪").size(15.0).color(ACCENT));
            ui.label(RichText::new(s.kind.label()).font(sb(13.5)).color(TEXT));
            ui.label(
                RichText::new(format!("{n_done} / {} fichier{}", files.len(), if files.len() > 1 { "s" } else { "" }))
                    .size(12.5)
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(f) = files_fraction(files) {
                    ui.label(RichText::new(format!("{:.0}%", f * 100.0)).font(sb(14.0)).color(TEXT));
                }
                ui.label(
                    RichText::new(format!("{} / {approx}{}", fmt_bytes(done), fmt_bytes(total)))
                        .font(mono(12.0))
                        .color(TEXT_2),
                );
            });
        });
        ui.add_space(6.0);
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
        let segments = segmented_bar(ui.painter(), rect, files, time);

        // legende sous chaque segment
        let (legend, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
        for (seg, f) in segments.iter().zip(files) {
            let (name_color, stat_color) = match f.state {
                FileState::Pending => (MUTED, MUTED),
                FileState::Running => (TEXT, TEXT_2),
                FileState::Done => (TEXT_2, OK),
                FileState::Failed => (TEXT, ERR),
            };
            let stat = match f.state {
                FileState::Running => {
                    let pct = f.fraction().map(|x| format!("{:.0}%  ·  ", x * 100.0)).unwrap_or_default();
                    let eta = f.eta().map(|e| format!("  ·  reste {}", fmt_dur(e))).unwrap_or_default();
                    format!("{pct}{}/s{eta}", fmt_bytes(f.rate as u64))
                }
                FileState::Done => format!("✓ {}", file_stats(f)),
                _ => file_stats(f),
            };
            let name = one_line(ui, &f.name, mono(11.5), name_color, seg.width());
            ui.painter().galley(pos2(seg.left(), legend.top() + 3.0), name, name_color);
            let stat = one_line(ui, &stat, prop(11.5), stat_color, seg.width());
            ui.painter().galley(pos2(seg.left(), legend.top() + 20.0), stat, stat_color);
        }
    }

    fn log_rows(
        &self,
        ui: &mut Ui,
        logs: &[LogLine],
        rows: &[usize],
        empty: &str,
        new_selection: &mut Option<Option<usize>>,
    ) {
        if rows.is_empty() {
            ui.centered_and_justified(|ui| ui.label(RichText::new(empty).color(MUTED)));
            return;
        }

        let mut tops = Vec::with_capacity(rows.len() + 1);
        let mut y = 0.0;
        let mut max_len = 0;
        for &k in rows {
            tops.push(y);
            let line = &logs[k];
            y += match line.kind {
                LogKind::Header => HEAD_H,
                LogKind::Transfer => XFER_H,
                _ => LINE_H,
            };
            max_len = max_len.max(line.text.len());
        }
        tops.push(y);
        let total_h = y + 8.0;
        let content_w = GUTTER + max_len as f32 * LOG_FONT * 0.6 + 32.0;

        egui::ScrollArea::both()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .id_salt(("log", self.view, self.selected))
            .show_viewport(ui, |ui, vp| {
                let view_w = ui.available_width();
                let full_w = content_w.max(view_w);
                ui.set_min_size(vec2(full_w, total_h));
                let origin = ui.max_rect().min;
                let first = tops.partition_point(|&t| t <= vp.min.y).saturating_sub(1);
                for r in first..rows.len() {
                    let top = tops[r];
                    if top > vp.max.y {
                        break;
                    }
                    let h = tops[r + 1] - top;
                    let line = &logs[rows[r]];
                    if line.kind == LogKind::Header {
                        // bandeau cale sur la zone visible (meme en defilement horizontal)
                        let rect = Rect::from_min_size(origin + vec2(vp.min.x, top), vec2(view_w, h));
                        if let Some(i) = line.step
                            && self.header_row(ui, rect, i)
                        {
                            *new_selection = Some(if self.selected == Some(i) { None } else { Some(i) });
                        }
                    } else if let Some(f) = self.file_of(line) {
                        let rect = Rect::from_min_size(origin + vec2(vp.min.x, top), vec2(view_w, h));
                        transfer_row(ui, rect, f, r + 1);
                    } else {
                        let rect = Rect::from_min_size(origin + vec2(0.0, top), vec2(full_w, h));
                        text_row(ui, rect, line, r + 1);
                    }
                }
            });
    }

    fn header_row(&self, ui: &mut Ui, rect: Rect, i: usize) -> bool {
        let Some(s) = self.steps.get(i) else { return false };
        let band = Rect::from_min_max(
            pos2(rect.left() + 8.0, rect.top() + 10.0),
            pos2(rect.right() - 8.0, rect.bottom() - 4.0),
        );
        let hint = if self.selected == Some(i) { "Revenir au journal complet" } else { "Afficher uniquement cette étape" };
        let resp = ui
            .interact(band, Id::new(("log_header", i)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(hint);
        let color = state_color(&s.state);
        let p = ui.painter();
        p.rect_filled(band, CornerRadius::same(8), if resp.hovered() { SURFACE_2 } else { TERM_BAND });
        p.rect_filled(
            Rect::from_min_size(band.min, vec2(3.0, band.height())),
            CornerRadius { nw: 8, sw: 8, ne: 0, se: 0 },
            color,
        );
        let cy = band.center().y;
        p.text(pos2(band.left() + 16.0, cy), Align2::LEFT_CENTER, format!("{:02}", i + 1), mono(12.0), color);
        p.text(pos2(band.left() + 44.0, cy), Align2::LEFT_CENTER, s.kind.label(), sb(13.5), TEXT);
        let (status, c) = match &s.state {
            StepState::Running(t) => (format!("en cours  {}", fmt_dur(t.elapsed())), ACCENT),
            StepState::Done(d, _) => (format!("terminée  {}", fmt_dur(*d)), OK),
            StepState::Failed(_) => ("échec".to_string(), ERR),
            StepState::Warning(_) => ("avertissement".to_string(), WARN),
            StepState::Skipped(_) => ("ignorée".to_string(), MUTED),
            StepState::Pending => (String::new(), MUTED),
        };
        p.text(pos2(band.right() - 14.0, cy), Align2::RIGHT_CENTER, status, prop(12.0), c);
        resp.clicked()
    }

    // ---------- Fenetres modales ----------

    fn modals(&mut self, ctx: &egui::Context) {
        if self.show_docker_modal {
            let mut close = false;
            let reason = match &self.docker {
                DockerState::Stopped(r) => r.clone(),
                _ => String::new(),
            };
            let resp = egui::Modal::new(Id::new("docker_modal"))
                .frame(egui::Frame::NONE.fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(18)).inner_margin(Margin::same(24)))
                .show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 18.0, tint(WARN, 40));
                        draw_bang(ui.painter(), r.center(), 18.0, WARN);
                        ui.add_space(6.0);
                        ui.label(RichText::new("Docker n'est pas démarré").font(sb(18.0)).color(TEXT));
                    });
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(
                            "Le déploiement a besoin de Docker (build des images ARM64 et base locale). \
                             Lancer Docker Desktop maintenant ? Le déploiement démarrera dès qu'il sera prêt.",
                        )
                        .color(TEXT_2),
                    );
                    if !reason.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(reason).font(mono(11.5)).color(MUTED));
                    }
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, "Lancer Docker et déployer", vec2(230.0, 40.0)).clicked() {
                            self.start_docker();
                            close = true;
                        }
                        if ui.add(egui::Button::new("Annuler").min_size(vec2(100.0, 40.0))).clicked() {
                            self.pending = None;
                            close = true;
                        }
                    });
                });
            if resp.should_close() && !close {
                self.pending = None; // Echap / clic hors de la fenetre
                close = true;
            }
            if close {
                self.show_docker_modal = false;
            }
        }

        if self.show_quit_modal {
            let mut close = false;
            let resp = egui::Modal::new(Id::new("quit_modal"))
                .frame(egui::Frame::NONE.fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(CornerRadius::same(18)).inner_margin(Margin::same(24)))
                .show(ctx, |ui| {
                    ui.set_width(400.0);
                    ui.label(RichText::new("Déploiement en cours").font(sb(18.0)).color(TEXT));
                    ui.add_space(8.0);
                    ui.label(RichText::new("Quitter maintenant annule le déploiement en cours.").color(TEXT_2));
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, "Continuer le déploiement", vec2(220.0, 40.0)).clicked() {
                            close = true;
                        }
                        if ui.add(egui::Button::new(RichText::new("Annuler et quitter").color(ERR)).min_size(vec2(150.0, 40.0))).clicked() {
                            self.quit_after_cancel = true;
                            self.cancel_run();
                            close = true;
                        }
                    });
                });
            if resp.should_close() || close {
                self.show_quit_modal = false;
            }
        }
    }
}

// ---------- Widgets ----------

/// Tuile de cible : icone, titre, sous-titre et interrupteur.
fn target_tile(ui: &mut Ui, value: &mut bool, disabled: bool, icon: &str, title: &str, subtitle: &str, color: Color32) {
    let w = ui.available_width();
    let sense = if disabled { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 62.0), sense);
    if resp.clicked() {
        *value = !*value;
    }
    if !disabled {
        resp.clone().on_hover_cursor(CursorIcon::PointingHand);
    }
    let on = *value;
    let hovered = resp.hovered() && !disabled;
    let mut p = ui.painter().clone();
    if disabled {
        p.multiply_opacity(0.5);
    }

    let fill = if on {
        tint(color, if hovered { 30 } else { 18 })
    } else if hovered {
        SURFACE_2
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if on { tint(color, 110) } else { BORDER_SOFT };
    p.rect_filled(rect, CornerRadius::same(12), fill);
    p.rect_stroke(rect, CornerRadius::same(12), Stroke::new(1.0, stroke), StrokeKind::Inside);

    let cy = rect.center().y;
    let ic = pos2(rect.left() + 32.0, cy);
    p.circle_filled(ic, 19.0, if on { tint(color, 50) } else { SURFACE_3 });
    p.text(ic, Align2::CENTER_CENTER, icon, prop(18.0), if on { color } else { MUTED });
    let x = rect.left() + 62.0;
    p.text(pos2(x, cy - 9.0), Align2::LEFT_CENTER, title, sb(14.5), if on { TEXT } else { TEXT_2 });
    p.text(pos2(x, cy + 11.0), Align2::LEFT_CENTER, subtitle, prop(12.0), MUTED);

    let sw = Rect::from_center_size(pos2(rect.right() - 34.0, cy), vec2(40.0, 22.0));
    switch(ui.ctx(), &p, sw, on, resp.id.with("switch"), color);
}

/// Ligne de la timeline (rectangle et clic).
fn step_row(ui: &mut Ui, s: &StepView, selected: bool, up: bool, down: bool, time: f64) -> Response {
    let running = matches!(s.state, StepState::Running(_));
    let progress = (running && !s.files.is_empty()).then_some(&s.files);
    let detail: Option<(String, Color32)> = match &s.state {
        StepState::Done(_, Some(n)) => Some((n.clone(), MUTED)),
        StepState::Skipped(r) => Some((r.clone(), MUTED)),
        StepState::Warning(r) => Some((r.clone(), WARN)),
        StepState::Failed(r) => Some((r.clone(), ERR)),
        _ => None,
    };
    let h = if progress.is_some() {
        66.0
    } else if detail.is_some() {
        50.0
    } else {
        36.0
    };
    let w = ui.available_width();
    let clickable = !matches!(s.state, StepState::Pending);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), if clickable { Sense::click() } else { Sense::hover() });
    let resp = if clickable { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    let hovered = resp.hovered() && clickable;
    let p = ui.painter();

    if selected {
        p.rect_filled(rect, CornerRadius::same(10), tint(ACCENT, 30));
        p.rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, tint(ACCENT, 140)), StrokeKind::Inside);
    } else if hovered {
        p.rect_filled(rect, CornerRadius::same(10), SURFACE_2);
    }

    let node = pos2(rect.left() + 22.0, rect.top() + 18.0);
    let reached = !matches!(s.state, StepState::Pending);
    let finished = !matches!(s.state, StepState::Pending | StepState::Running(_));
    let line = |on: bool| Stroke::new(2.0, if on { tint(OK, 120) } else { BORDER });
    // connecteurs (l'espacement entre lignes est comble vers le haut)
    if up {
        p.line_segment([pos2(node.x, rect.top() - 2.0), pos2(node.x, node.y - 11.0)], line(reached));
    }
    if down {
        p.line_segment([pos2(node.x, node.y + 11.0), pos2(node.x, rect.bottom())], line(finished));
    }

    match &s.state {
        StepState::Pending => {
            p.circle_filled(node, 9.0, SURFACE);
            p.circle_stroke(node, 9.0, Stroke::new(1.5, BORDER));
        }
        StepState::Running(_) => {
            let pulse = ((time * 2.4).sin() * 0.5 + 0.5) as f32;
            p.circle_filled(node, 10.0 + 5.0 * pulse, tint(ACCENT, (70.0 * (1.0 - pulse)) as u8));
            p.circle_filled(node, 10.0, tint(ACCENT, 60));
            p.circle_stroke(node, 10.0, Stroke::new(1.5, ACCENT));
            p.circle_filled(node, 4.0, ACCENT);
        }
        st => {
            let c = state_color(st);
            let bg = if matches!(st, StepState::Skipped(_)) { SURFACE_3 } else { c };
            let fg = if matches!(st, StepState::Skipped(_)) { MUTED } else { BG };
            p.circle_filled(node, 10.0, bg);
            glyph(p, st, node, 11.0, fg);
        }
    }

    let x = rect.left() + 44.0;
    let (title_color, font) = match &s.state {
        StepState::Pending | StepState::Skipped(_) => (MUTED, prop(13.5)),
        StepState::Running(_) => (TEXT, sb(13.5)),
        _ => (TEXT, prop(13.5)),
    };
    p.text(pos2(x, node.y), Align2::LEFT_CENTER, s.kind.label(), font, title_color);

    let duration = match &s.state {
        StepState::Running(t) => Some((fmt_dur(t.elapsed()), ACCENT)),
        StepState::Done(d, _) => Some((fmt_dur(*d), MUTED)),
        _ => None,
    };
    if let Some((d, c)) = duration {
        p.text(pos2(rect.right() - 12.0, node.y), Align2::RIGHT_CENTER, d, mono(11.5), c);
    }
    let text_w = rect.right() - 12.0 - x;
    if let Some((text, c)) = &detail {
        let g = one_line(ui, text, prop(12.0), *c, text_w);
        p.galley(pos2(x, node.y + 11.0), g, *c);
    }
    if let Some(files) = progress {
        let bar = Rect::from_min_size(pos2(x, node.y + 17.0), vec2(text_w, 5.0));
        segmented_bar(p, bar, files, time);
        // fichier en cours (ou dernier termine)
        let text = files
            .iter()
            .find(|f| f.state == FileState::Running)
            .map(|f| format!("{} · {}", f.name, file_stats(f).replace("  ·  ", " · ")))
            .unwrap_or_else(|| {
                let done = files.iter().filter(|f| f.state == FileState::Done).count();
                format!("{done} / {} fichiers", files.len())
            });
        let g = one_line(ui, &text, prop(11.5), TEXT_2, text_w);
        p.galley(pos2(x, bar.bottom() + 5.0), g, TEXT_2);
    }

    match &detail {
        Some((t, _)) if t.chars().count() > 45 => resp.on_hover_text(t),
        _ => resp,
    }
}

fn health_color(h: &Health) -> Color32 {
    match h {
        Health::Connecting => MUTED,
        Health::Unreachable(_) => WARN,
        Health::Starting => ACCENT,
        Health::Up => OK,
        Health::Missing | Health::Failed | Health::Stopped(_) => ERR,
    }
}

/// Pastille d'etat, pulsante pendant les etats transitoires.
pub(crate) fn status_dot(p: &egui::Painter, c: egui::Pos2, color: Color32, pulse: bool, time: f64) {
    if pulse {
        let k = ((time * 2.4).sin() * 0.5 + 0.5) as f32;
        p.circle_filled(c, 4.0 + 4.0 * k, tint(color, (90.0 * (1.0 - k)) as u8));
    }
    p.circle_filled(c, 4.0, color);
}

/// Onglet "Backend" : toujours teinte de la couleur d'etat (vert une fois Spring Boot demarre).
fn backend_tab(ui: &mut Ui, b: &Backend, active: bool, room: f32) -> Response {
    let color = health_color(&b.health);
    let font = sb(13.0);
    // temps de demarrage (fige une fois pret, en direct pendant le demarrage)
    let timing = match &b.health {
        Health::Up => b.startup_text().map(|t| format!("prêt en {t}")),
        Health::Starting => b
            .started
            .and_then(|t| (chrono::Local::now() - t).to_std().ok())
            .map(|d| format!("démarrage {}", fmt_dur(d))),
        _ => None,
    };
    let deployed = b.created.map(|t| format!("déployé {}", history::fmt_when(t)));
    // du plus complet au plus court, selon la place disponible
    let candidates: Vec<String> = [
        [deployed.clone(), timing.clone()],
        [timing.clone(), None],
        [None, None],
    ]
    .into_iter()
    .map(|parts| {
        std::iter::once("Backend".to_string())
            .chain(parts.into_iter().flatten())
            .collect::<Vec<_>>()
            .join("  ·  ")
    })
    .collect();
    let mut galley = ui.painter().layout_no_wrap(candidates[2].clone(), font.clone(), TEXT);
    for text in &candidates {
        let g = ui.painter().layout_no_wrap(text.clone(), font.clone(), TEXT);
        if g.size().x + 40.0 <= room {
            galley = g;
            break;
        }
    }
    let size = galley.size() + vec2(40.0, 12.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let time = ui.input(|i| i.time);
    let p = ui.painter();
    let fill = tint(color, if active { 44 } else if resp.hovered() { 30 } else { 18 });
    p.rect_filled(rect, CornerRadius::same(8), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0, tint(color, if active { 170 } else { 100 })),
        StrokeKind::Inside,
    );
    status_dot(p, pos2(rect.left() + 16.0, rect.center().y), color, b.health.busy(), time);
    p.galley(rect.min + vec2(28.0, 6.0), galley, if active { TEXT } else { TEXT_2 });
    let action = if active { "revenir au journal du déploiement" } else { "afficher les logs du conteneur" };
    resp.on_hover_text(format!("{} : {}\nClic : {action}", b.container, b.status_text()))
}

fn level_color(l: Level) -> Color32 {
    match l {
        Level::Ok => OK,
        Level::Warn => WARN,
        Level::Err => ERR,
    }
}

/// Remplissage des disques du Pi : une jauge par disque (vert, orange des 80 %, rouge des 90 %).
fn disk_gauges(ui: &mut Ui, disks: &[Disk]) {
    let alarm = disks.iter().map(Disk::level).max().unwrap_or(Level::Ok);
    let (fill, stroke) = match alarm {
        Level::Ok => (SURFACE, BORDER_SOFT),
        l => (tint(level_color(l), 18), tint(level_color(l), 110)),
    };
    let resp = chip(ui, fill, stroke, |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (k, d) in disks.iter().enumerate() {
            if k > 0 {
                ui.add_space(8.0);
            }
            let color = level_color(d.level());
            ui.label(RichText::new(&d.label).size(12.5).color(TEXT_2));
            let (rect, _) = ui.allocate_exact_size(vec2(56.0, 6.0), Sense::hover());
            let rect = rect.translate(vec2(0.0, 1.0));
            ui.painter().rect_filled(rect, CornerRadius::same(3), SURFACE_3);
            let w = rect.width() * d.fraction().clamp(0.0, 1.0);
            if w > 0.0 {
                let bar = Rect::from_min_size(rect.min, vec2(w.max(3.0), rect.height()));
                ui.painter().rect_filled(bar, CornerRadius::same(3), color);
            }
            let text = if d.level() == Level::Ok { TEXT } else { color };
            ui.label(RichText::new(format!("{:.0} %", d.fraction() * 100.0)).font(sb(12.5)).color(text));
        }
        ui.response()
    });
    let detail = disks
        .iter()
        .map(|d| {
            format!(
                "{} ({} monté sur {}) : {:.0} %\n{} utilisés sur {} · {} libres",
                d.label,
                d.source,
                d.mount,
                d.fraction() * 100.0,
                fmt_bytes(d.used),
                fmt_bytes(d.size),
                fmt_bytes(d.avail)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    resp.on_hover_text(format!("Remplissage des disques du Raspberry Pi\n\n{detail}"));
}

/// Onglet fixe "Terminal Pi", avec une pastille d'etat de la session ssh.
fn term_tab(ui: &mut Ui, status: &crate::term::Status, active: bool) -> Response {
    let color = status.color();
    let galley = ui.painter().layout_no_wrap("Terminal Pi".into(), sb(13.0), TEXT);
    let size = galley.size() + vec2(58.0, 12.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let time = ui.input(|i| i.time);
    if status.busy() {
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }
    let p = ui.painter();
    let (fill, stroke) = if active {
        (tint(ACCENT_2, 40), tint(ACCENT_2, 160))
    } else if resp.hovered() {
        (SURFACE_2, BORDER)
    } else {
        (SURFACE, BORDER_SOFT)
    };
    p.rect_filled(rect, CornerRadius::same(8), fill);
    p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, stroke), StrokeKind::Inside);
    p.text(pos2(rect.left() + 12.0, rect.center().y), Align2::LEFT_CENTER, "❯_", mono(12.5), ACCENT_2);
    p.galley(rect.min + vec2(36.0, 6.0), galley, if active { TEXT } else { TEXT_2 });
    status_dot(p, pos2(rect.right() - 13.0, rect.center().y), color, status.busy(), time);
    let hint = if active { String::new() } else { "\nClic : ouvrir un shell sur le Raspberry Pi".into() };
    resp.on_hover_text(format!("Terminal ssh : {}{hint}", status.text()))
}

/// Bandeau en tete des logs du backend : etat, date de deploiement et de demarrage.
fn backend_strip(ui: &mut Ui, b: &Backend) {
    let color = health_color(&b.health);
    let time = ui.input(|i| i.time);
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
        status_dot(ui.painter(), r.center(), color, b.health.busy(), time);
        ui.label(RichText::new(&b.container).font(mono(12.5)).color(TEXT));
        let status = ui.label(RichText::new(b.status_text()).font(sb(13.5)).color(color));
        if let Health::Unreachable(e) = &b.health {
            status.on_hover_text(e);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(id) = &b.id {
                ui.label(RichText::new(crate::backend::short_id(id)).font(mono(11.5)).color(MUTED))
                    .on_hover_text(id);
            }
            if let Some(t) = b.started {
                ui.label(RichText::new(format!("démarré à {}", t.format("%H:%M:%S"))).size(12.5).color(MUTED));
            }
            if let Some(t) = b.created {
                ui.label(
                    RichText::new(format!("Déployé {}", history::fmt_when(t)))
                        .font(sb(12.5))
                        .color(TEXT_2),
                )
                .on_hover_text(t.format("%d/%m/%Y %H:%M:%S").to_string());
            }
        });
    });
}

/// Onglet du terminal.
fn tab(ui: &mut Ui, text: &str, active: bool, accent: Option<Color32>) -> Response {
    let color = accent.unwrap_or(ACCENT);
    let galley = ui.painter().layout_no_wrap(text.to_string(), sb(13.0), TEXT);
    let size = galley.size() + vec2(24.0, 12.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let p = ui.painter();
    let (fill, text_color) = if active {
        (tint(color, 34), TEXT)
    } else if resp.hovered() {
        (SURFACE_2, TEXT)
    } else {
        (Color32::TRANSPARENT, MUTED)
    };
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if active {
        p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, tint(color, 120)), StrokeKind::Inside);
    }
    p.galley(rect.min + vec2(12.0, 6.0), galley, text_color);
    resp
}

/// Ligne de log : numero dans la goutiere + texte colore (selectionnable).
fn text_row(ui: &mut Ui, rect: Rect, line: &LogLine, n: usize) {
    let p = ui.painter();
    let band = match line.kind {
        LogKind::Err => Some(tint(ERR, 22)),
        LogKind::Warn => Some(tint(WARN, 14)),
        _ => None,
    };
    if let Some(c) = band {
        p.rect_filled(rect, CornerRadius::ZERO, c);
    }
    p.text(
        pos2(rect.left() + GUTTER - 14.0, rect.center().y),
        Align2::RIGHT_CENTER,
        n.to_string(),
        mono(11.0),
        tint(MUTED, 140),
    );
    let text_rect = Rect::from_min_max(pos2(rect.left() + GUTTER, rect.top()), rect.max);
    ui.scope_builder(
        UiBuilder::new().max_rect(text_rect).layout(Layout::left_to_right(Align::Center)),
        |ui| ui.add(egui::Label::new(log_job(line)).wrap_mode(TextWrapMode::Extend)),
    );
}

fn log_job(line: &LogLine) -> LayoutJob {
    let font = mono(LOG_FONT);
    let fmt = |color: Color32| TextFormat { font_id: font.clone(), color, ..Default::default() };
    let mut job = LayoutJob::default();
    match line.kind {
        LogKind::Cmd => {
            job.append("❯ ", 0.0, fmt(ACCENT));
            job.append(&line.text, 0.0, fmt(ACCENT_2));
        }
        LogKind::Info => job.append(&line.text, 0.0, fmt(TEXT)),
        LogKind::Ok => job.append(&line.text, 0.0, fmt(OK)),
        LogKind::Warn => job.append(&line.text, 0.0, fmt(WARN)),
        LogKind::Err => job.append(&line.text, 0.0, fmt(ERR)),
        LogKind::Out | LogKind::Header | LogKind::Transfer => {
            if line.spans.is_empty() {
                job.append(&line.text, 0.0, fmt(TERM_FG));
            }
            for span in &line.spans {
                let st = span.style;
                let mut fg = ansi_color(st.fg, st.bold).unwrap_or(if st.bold { Color32::WHITE } else { TERM_FG });
                let mut bg = ansi_color(st.bg, false).unwrap_or(Color32::TRANSPARENT);
                if st.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                    if fg == Color32::TRANSPARENT {
                        fg = TERM_BG;
                    }
                    if bg == Color32::TRANSPARENT {
                        bg = TERM_FG;
                    }
                }
                if st.dim {
                    fg = fg.gamma_multiply(0.6);
                }
                let mut f = fmt(fg);
                f.background = bg;
                f.italics = st.italic;
                if st.underline {
                    f.underline = Stroke::new(1.0, fg);
                }
                job.append(&line.text[span.range.clone()], 0.0, f);
            }
        }
    }
    job
}

/// Carte du dernier deploiement enregistre (affichee avant tout nouveau deploiement).
fn last_deploy_card(ui: &mut Ui, last: &history::LastDeploy) {
    let color = match last.status.as_str() {
        "success" => OK,
        "warning" | "cancelled" => WARN,
        _ => ERR,
    };
    let when = last.finished_at().map(history::fmt_when).unwrap_or_else(|| last.finished_at.clone());
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
            glow_dot(ui.painter(), r.center(), color);
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut when = when;
                if let Some(c) = when.get(0..1) {
                    when = c.to_uppercase() + &when[1..];
                }
                ui.label(RichText::new(when).font(sb(15.0)).color(TEXT));
                ui.label(
                    RichText::new(format!(
                        "{}  ·  durée {}",
                        last.status_label(),
                        fmt_secs(Duration::from_secs(last.duration_secs))
                    ))
                    .size(12.5)
                    .color(color),
                );
                ui.label(RichText::new(&last.plan).size(12.0).color(MUTED));
            });
        });
    });
}

/// Ligne-barre d'un fichier copie : suit la copie en direct puis en garde la trace
/// (taille, duree, debit moyen).
fn transfer_row(ui: &mut Ui, rect: Rect, f: &FileProgress, n: usize) {
    let time = ui.input(|i| i.time);
    let p = ui.painter();
    p.text(
        pos2(rect.left() + GUTTER - 14.0, rect.top() + 14.0),
        Align2::RIGHT_CENTER,
        n.to_string(),
        mono(11.0),
        tint(MUTED, 140),
    );

    let x = rect.left() + GUTTER;
    let right = (rect.right() - 24.0).min(x + 860.0).max(x + 200.0);
    let cy = rect.top() + 14.0;

    // icone d'etat
    let icon = pos2(x + 7.0, cy);
    match f.state {
        FileState::Done => {
            p.circle_filled(icon, 7.0, OK);
            draw_check(p, icon, 8.0, BG);
        }
        FileState::Failed => {
            p.circle_filled(icon, 7.0, ERR);
            draw_cross(p, icon, 7.5, BG);
        }
        FileState::Running => {
            let pulse = ((time * 2.4).sin() * 0.5 + 0.5) as f32;
            p.circle_filled(icon, 6.0 + 3.0 * pulse, tint(ACCENT, (70.0 * (1.0 - pulse)) as u8));
            p.circle_filled(icon, 4.0, ACCENT);
        }
        FileState::Pending => {
            p.circle_stroke(icon, 6.0, Stroke::new(1.5, BORDER));
        }
    }

    let name_color = if f.state == FileState::Pending { MUTED } else { TEXT };
    p.text(pos2(x + 22.0, cy), Align2::LEFT_CENTER, &f.name, mono(LOG_FONT), name_color);

    let pct = f.fraction().map(|x| format!("{:.0}%", x * 100.0)).unwrap_or_default();
    let stat_color = match f.state {
        FileState::Done => OK,
        FileState::Failed => ERR,
        FileState::Running => TEXT_2,
        FileState::Pending => MUTED,
    };
    let pct_w = 44.0;
    p.text(pos2(right, cy), Align2::RIGHT_CENTER, &pct, sb(12.5), if f.state == FileState::Done { OK } else { TEXT });
    p.text(pos2(right - pct_w, cy), Align2::RIGHT_CENTER, file_stats(f), prop(12.0), stat_color);

    let bar = Rect::from_min_max(pos2(x + 22.0, rect.top() + 27.0), pos2(right, rect.top() + 33.0));
    file_bar(p, bar, f, time);
}
