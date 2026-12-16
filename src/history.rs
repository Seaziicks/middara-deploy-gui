//! Dernier deploiement : conserve dans `.deploy-gui-last.json` a la racine du projet,
//! pour l'afficher a la reouverture de l'application.

use crate::config::Config;
use crate::runner::Outcome;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone)]
pub struct LastDeploy {
    /// RFC 3339
    pub finished_at: String,
    /// success | warning | db_failed | failed | cancelled
    pub status: String,
    pub duration_secs: u64,
    pub plan: String,
}

impl LastDeploy {
    pub fn new(outcome: &Outcome, finished_at: DateTime<Local>, duration_secs: u64, plan: String) -> Self {
        let status = match outcome {
            Outcome::Success => "success",
            Outcome::SuccessWithWarning(_) => "warning",
            Outcome::DbSyncFailed => "db_failed",
            Outcome::Failed => "failed",
            Outcome::Cancelled => "cancelled",
        };
        Self { finished_at: finished_at.to_rfc3339(), status: status.into(), duration_secs, plan }
    }

    pub fn finished_at(&self) -> Option<DateTime<Local>> {
        DateTime::parse_from_rfc3339(&self.finished_at).ok().map(|d| d.with_timezone(&Local))
    }

    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "success" => "réussi",
            "warning" => "réussi avec avertissement",
            "db_failed" => "OK, synchro base en échec",
            "failed" => "en échec",
            "cancelled" => "annulé",
            _ => "inconnu",
        }
    }
}

fn path(cfg: &Config) -> PathBuf {
    cfg.project_dir.join(".deploy-gui-last.json")
}

pub fn load(cfg: &Config) -> Option<LastDeploy> {
    let txt = std::fs::read_to_string(path(cfg)).ok()?;
    serde_json::from_str(&txt).ok()
}

pub fn save(cfg: &Config, last: &LastDeploy) {
    if let Ok(txt) = serde_json::to_string_pretty(last) {
        let _ = std::fs::write(path(cfg), txt);
    }
}

/// "aujourd'hui à 22:14", "hier à 09:03", "le 17/11/2026 à 18:40"
pub fn fmt_when(dt: DateTime<Local>) -> String {
    let today = Local::now().date_naive();
    let day = dt.date_naive();
    let hm = dt.format("%H:%M");
    if day == today {
        format!("aujourd'hui à {hm}")
    } else if today.pred_opt() == Some(day) {
        format!("hier à {hm}")
    } else {
        format!("le {} à {hm}", dt.format("%d/%m/%Y"))
    }
}
