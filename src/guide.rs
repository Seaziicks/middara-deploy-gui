//! Guide integre : se connecter au Raspberry Pi hors du reseau local (Tailscale) et emporter
//! l'application sur un autre PC. Les commandes reprennent l'utilisateur et l'hote configures.

use crate::config::Config;
use crate::theme::*;
use eframe::egui::{self, vec2, Align, Align2, CornerRadius, Layout, Margin, RichText, Sense, Stroke, Ui};

/// Affiche tant que PI_HOST n'est pas une adresse Tailscale.
const HOST_PLACEHOLDER: &str = "NOM-DU-PI.RESEAU.ts.net";
const USER_PLACEHOLDER: &str = "UTILISATEUR";
const DOWNLOAD_URL: &str = "https://tailscale.com/download";
const MAX_W: f32 = 820.0;

enum Block {
    Text(String),
    /// Commande ou extrait de fichier, avec un bouton "Copier".
    Code(String),
    Warn(String),
    Link(&'static str),
    /// Message d'erreur et sa solution.
    Fix(&'static str, String),
}

use Block::*;

struct Section {
    title: &'static str,
    blocks: Vec<Block>,
}

/// Adresse joignable par Tailscale : nom MagicDNS ou plage 100.64.0.0/10.
fn is_tailscale(host: &str) -> bool {
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]),
        Err(_) => host.ends_with(".ts.net"),
    }
}

fn sections(cfg: &Config) -> Vec<Section> {
    let host = if is_tailscale(&cfg.pi.host) { cfg.pi.host.as_str() } else { HOST_PLACEHOLDER };
    let user = if cfg.pi.user.is_empty() { USER_PLACEHOLDER } else { cfg.pi.user.as_str() };
    let target = format!("{user}@{host}");
    vec![
        Section {
            title: "Installer Tailscale sur ce PC",
            blocks: vec![
                Text("Installez Tailscale, puis connectez-vous avec le même compte que le Raspberry Pi :".into()),
                Link(DOWNLOAD_URL),
                Text(
                    "Dans PowerShell, cherchez le nom du Pi dans la liste des machines, puis vérifiez qu'il répond. \
                     Son nom complet, en .ts.net, est dans la console d'administration Tailscale."
                        .into(),
                ),
                Code("tailscale status".into()),
                Code(format!("tailscale ping {host}")),
                Warn(
                    "Avant de partir, ouvrez la console d'administration Tailscale et choisissez « Disable key \
                     expiry » pour le Pi. Sinon, sa clé finit par expirer et il faut être sur place pour le \
                     reconnecter."
                        .into(),
                ),
            ],
        },
        Section {
            title: "Autoriser ce PC sur le Pi",
            blocks: vec![
                Text(
                    "L'application se connecte en ssh avec une clé, sans jamais demander de mot de passe. Si ce PC \
                     n'a pas encore de clé, créez-en une et laissez la phrase secrète vide :"
                        .into(),
                ),
                Code("ssh-keygen -t ed25519".into()),
                Text(
                    "Ajoutez ensuite la clé publique au Pi. Répondez « yes » à la question sur l'hôte, puis tapez le \
                     mot de passe du Pi :"
                        .into(),
                ),
                Code(format!(
                    "Get-Content \"$env:USERPROFILE\\.ssh\\id_ed25519.pub\" | ssh {target} \"umask 077; mkdir -p \
                     ~/.ssh; tr -d '\\r' >> ~/.ssh/authorized_keys\""
                )),
                Text(
                    "Si le Pi refuse les mots de passe, faites cet ajout depuis un PC déjà autorisé : dans son onglet \
                     « Terminal Pi », collez le contenu de id_ed25519.pub à la fin de ~/.ssh/authorized_keys."
                        .into(),
                ),
            ],
        },
        Section {
            title: "Indiquer l'adresse Tailscale à l'application",
            blocks: vec![
                Text(
                    "Dans le fichier .env.local du dossier deploy-gui (s'il n'existe pas, copiez .env.local.example), \
                     remplissez l'utilisateur et l'adresse du Pi :"
                        .into(),
                ),
                Code(format!("PI_USER={user}\nPI_HOST={host}")),
                Text(
                    "Dans le fichier .env (modèle : .env.example), remplissez DB_PASSWORD, le mot de passe actuel de \
                     la base de prod, et CORS_ALLOWED_ORIGINS, les adresses du site. Seul ce fichier est envoyé \
                     sur le Pi, à chaque déploiement."
                        .into(),
                ),
                Text(
                    "Relancez l'application : ces fichiers ne sont lus qu'au démarrage. Cette adresse fonctionne aussi à \
                     la maison, tant que Tailscale est actif sur ce PC."
                        .into(),
                ),
            ],
        },
        Section {
            title: "Vérifier la connexion",
            blocks: vec![
                Text(
                    "Ouvrez l'onglet « Terminal Pi ». Si ssh demande de confirmer l'hôte, répondez « yes ». Cliquez \
                     ensuite sur « Actualiser » dans l'onglet « Sauvegarde » : si le relevé s'affiche, les \
                     déploiements passeront aussi."
                        .into(),
                ),
                Text("Le même test dans PowerShell, qui doit afficher OK sans rien demander :".into()),
                Code(format!("ssh -o BatchMode=yes {target} \"echo OK\"")),
            ],
        },
        Section {
            title: "Emporter l'application sur un autre PC",
            blocks: vec![
                Text(
                    "Clonez les trois dépôts côte à côte : deploy-gui, middara-back et middara-client. Pour une autre \
                     organisation, modifiez [sources] dans deploy.toml."
                        .into(),
                ),
                Text(
                    "Git ne transporte ni .env ni .env.local : recréez-les à partir de leurs modèles (.example). L'exe n'y est pas non plus : \
                     avec Rust installé, compilez-le dans deploy-gui :"
                        .into(),
                ),
                Code("cargo b".into()),
                Text(
                    "Pour déployer, il faut aussi Docker Desktop, un JDK 21 et Node.js 22. Le terminal et l'état du \
                     Pi fonctionnent sans eux."
                        .into(),
                ),
                Text(
                    "« Synchro base » a besoin de la base locale. Démarrez-la, ou désactivez cette cible :".into(),
                ),
                Code(format!(
                    "docker compose -f \"{}\" up -d",
                    cfg.sources.back.join("docker/local/compose-local.yaml").display().to_string().replace('\\', "/")
                )),
                Warn(
                    "Ne copiez pas la clé privée (le fichier sans .pub) d'un PC à l'autre : créez une clé par PC. En \
                     cas de perte ou de vol, il suffira de retirer sa ligne de authorized_keys."
                        .into(),
                ),
            ],
        },
        Section {
            title: "En cas de problème",
            blocks: vec![
                Fix(
                    "failed to fetch oauth token",
                    "Le VPN d'entreprise coupe l'accès direct à Docker Hub. Mettez l'adresse du proxy dans BUILD_PROXY \
                     (fichier .env.local), puis relancez l'application : il ne sert que lorsqu'il est joignable."
                        .into(),
                ),
                Fix(
                    "Could not resolve hostname",
                    "Tailscale est arrêté sur ce PC, ou MagicDNS est désactivé. Dans ce second cas, mettez dans PI_HOST \
                     l'adresse en 100.x.y.z du Pi, donnée par « tailscale status »."
                        .into(),
                ),
                Fix(
                    "Connection timed out",
                    "Un VPN d'entreprise est actif et détourne l'adresse du Pi : coupez-le, puis cliquez sur « Reprendre » \
                     si un déploiement est en pause. Sinon, le Pi est éteint ou déconnecté de Tailscale, ou PI_HOST \
                     contient encore l'adresse du réseau local."
                        .into(),
                ),
                Fix(
                    "Host key verification failed",
                    "Ce PC n'a jamais accepté cette adresse : ouvrez « Terminal Pi » et répondez « yes ». Si ssh \
                     signale que l'identité de l'hôte a changé, ne continuez que si le Pi a été réinstallé."
                        .into(),
                ),
                Fix(
                    "Permission denied",
                    "La clé de ce PC n'est pas autorisée sur le Pi, ou elle a une phrase secrète. Reprenez l'étape 2."
                        .into(),
                ),
                Fix(
                    "Transfert très lent",
                    "Le débit montant de votre connexion limite l'envoi des images. Si « tailscale status » indique \
                     « relay » pour le Pi, la connexion n'est pas directe : essayez un autre réseau."
                        .into(),
                ),
            ],
        },
    ]
}

/// Contenu du guide, defilant, dans toute la place disponible.
pub fn show(ui: &mut Ui, cfg: &Config) {
    egui::ScrollArea::vertical().id_salt("guide").auto_shrink(false).show(ui, |ui| {
        egui::Frame::NONE.inner_margin(Margin { left: 24, right: 24, top: 20, bottom: 24 }).show(ui, |ui| {
            ui.set_max_width(MAX_W);
            ui.label(RichText::new("Se connecter au Raspberry Pi à distance").font(sb(20.0)).color(TEXT));
            ui.label(
                RichText::new("Hors de la maison, l'application passe par le VPN Tailscale. À préparer avant de partir.")
                    .color(TEXT_2),
            );
            ui.add_space(8.0);
            current_address(ui, cfg);
            for (i, s) in sections(cfg).iter().enumerate() {
                ui.add_space(20.0);
                section(ui, i + 1, s);
            }
        });
    });
}

/// Adresse configuree, et si elle est utilisable hors du reseau local.
fn current_address(ui: &mut Ui, cfg: &Config) {
    if cfg.pi.host.is_empty() {
        return;
    }
    let (color, text) = if is_tailscale(&cfg.pi.host) {
        (OK, "adresse Tailscale, utilisable partout")
    } else {
        (WARN, "pas une adresse Tailscale : voir l'étape 3")
    };
    ui.horizontal_wrapped(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
        glow_dot(ui.painter(), r.center(), color);
        ui.label(RichText::new("Adresse actuelle :").color(TEXT_2));
        ui.label(RichText::new(&cfg.pi.host).font(mono(12.5)).color(TEXT));
        ui.label(RichText::new(text).color(color));
    });
}

fn section(ui: &mut Ui, n: usize, s: &Section) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 13.0, tint(ACCENT, 50));
        ui.painter().text(r.center(), Align2::CENTER_CENTER, n.to_string(), sb(13.0), TEXT);
        ui.label(RichText::new(s.title).font(sb(16.0)).color(TEXT));
    });
    egui::Frame::NONE.inner_margin(Margin { left: 34, right: 0, top: 2, bottom: 0 }).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        for b in &s.blocks {
            match b {
                Text(t) => {
                    ui.label(RichText::new(t).color(TEXT_2));
                }
                Code(c) => code(ui, c),
                Warn(t) => warn(ui, t),
                Link(url) => {
                    ui.hyperlink(*url);
                }
                Fix(error, t) => {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(*error).font(sb(13.5)).color(TEXT));
                        ui.label(RichText::new(t).color(TEXT_2));
                    });
                }
            }
        }
    });
}

fn code(ui: &mut Ui, text: &str) {
    egui::Frame::NONE
        .fill(TERM_BG)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin { left: 12, right: 8, top: 7, bottom: 7 })
        .show(ui, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if ui.button("Copier").clicked() {
                    ui.ctx().copy_text(text.to_string());
                }
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.add_space(5.0);
                    ui.add(egui::Label::new(RichText::new(text).font(mono(12.5)).color(TERM_FG)).wrap());
                });
            });
        });
}

fn warn(ui: &mut Ui, text: &str) {
    egui::Frame::NONE
        .fill(tint(WARN, 16))
        .stroke(Stroke::new(1.0, tint(WARN, 90)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).color(TEXT));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_addresses() {
        assert!(is_tailscale("raspberrypi.exemple.ts.net"));
        assert!(is_tailscale("100.64.0.1"));
        assert!(is_tailscale("100.127.3.4"));
        assert!(!is_tailscale("100.128.0.1"));
        assert!(!is_tailscale("192.168.0.10"));
        assert!(!is_tailscale("raspberrypi.local"));
    }

    /// Les commandes proposees visent l'adresse Tailscale configuree, jamais celle du reseau local.
    #[test]
    fn commands_use_tailscale_host() {
        let codes = |cfg: &Config| {
            sections(cfg)
                .into_iter()
                .flat_map(|s| s.blocks)
                .filter_map(|b| if let Code(c) = b { Some(c) } else { None })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut cfg = Config::default();
        assert!(codes(&cfg).contains(&format!("{USER_PLACEHOLDER}@{HOST_PLACEHOLDER}")));
        cfg.pi.user = "pi".into();
        cfg.pi.host = "192.168.0.10".into();
        assert!(!codes(&cfg).contains("192.168.0.10"));
        cfg.pi.host = "100.100.1.2".into();
        assert!(codes(&cfg).contains("ssh -o BatchMode=yes pi@100.100.1.2"));
    }
}
