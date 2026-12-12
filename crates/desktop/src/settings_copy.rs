//! Settings Copy on the desktop: what the sheet shows. Reading, writing and storing profiles
//! live in `hypatia_core::game_settings`; this turns their outcome into the `SettingsCopyView`.

use hypatia_core::game_settings::{ApplyOutcome, GameSettingsProfile, SettingsCopyError};
use hypatia_shared::Lang;
use slint::{ModelRc, SharedString, VecModel};

use crate::{GameSettingsRow, SettingsCopyView};

/// The last thing the sheet did, shown under its Save button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyStatus {
    Saved { account: String },
    Applied(ApplyOutcome),
    Deleted,
    Failed(SettingsCopyError),
}

#[derive(Debug, Default)]
pub struct SettingsCopyState {
    pub busy: bool,
    pub status: Option<CopyStatus>,
}

/// Where the League client stands for Settings Copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    Offline,
    /// Champion select or a game.
    Busy,
    Ready,
}

impl SettingsCopyState {
    pub fn view(
        &self,
        profiles: &[GameSettingsProfile],
        account: &str,
        client: ClientState,
        lang: Lang,
    ) -> SettingsCopyView {
        let note = match client {
            ClientState::Ready => String::new(),
            ClientState::Offline => SettingsCopyError::ClientOffline.message(lang),
            ClientState::Busy => SettingsCopyError::InGame.message(lang),
        };
        let rows: Vec<GameSettingsRow> = profiles.iter().map(|p| row(p, lang)).collect();
        SettingsCopyView {
            account: account.into(),
            can_write: client == ClientState::Ready,
            note: note.into(),
            busy: self.busy,
            status: self.status_text(lang).into(),
            failed: matches!(self.status, Some(CopyStatus::Failed(_))),
            rows: ModelRc::new(VecModel::from(rows)),
        }
    }

    fn status_text(&self, lang: Lang) -> String {
        match &self.status {
            None => String::new(),
            Some(CopyStatus::Saved { account }) if account.is_empty() => lang
                .pick("Settings saved.", "Réglages enregistrés.")
                .to_string(),
            Some(CopyStatus::Saved { account }) => {
                if lang.is_fr() {
                    format!("Réglages de {account} enregistrés.")
                } else {
                    format!("Saved the settings of {account}.")
                }
            }
            Some(CopyStatus::Applied(outcome)) => {
                let mut text = if lang.is_fr() {
                    format!(
                        "{} réglages appliqués. Les anciens sont gardés en sauvegarde dans la liste.",
                        outcome.applied
                    )
                } else {
                    format!(
                        "Applied {} settings. The previous ones are kept as a backup in the list.",
                        outcome.applied
                    )
                };
                if outcome.not_kept > 0 {
                    text.push(' ');
                    text.push_str(&if lang.is_fr() {
                        format!(
                            "{} n'ont pas été repris par ce client (option absente de cette version).",
                            outcome.not_kept
                        )
                    } else {
                        format!(
                            "{} were not taken by this client (option missing from this version).",
                            outcome.not_kept
                        )
                    });
                }
                text
            }
            Some(CopyStatus::Deleted) => lang
                .pick("Profile deleted.", "Profil supprimé.")
                .to_string(),
            Some(CopyStatus::Failed(err)) => err.message(lang),
        }
    }
}

fn row(profile: &GameSettingsProfile, lang: Lang) -> GameSettingsRow {
    let (game, input) = profile.counts();
    let title = if profile.account.is_empty() {
        lang.pick("Unknown account", "Compte inconnu").to_string()
    } else {
        profile.account.clone()
    };
    let detail = if lang.is_fr() {
        format!(
            "{} UTC · {game} réglages · {input} raccourcis",
            profile.saved_label()
        )
    } else {
        format!(
            "{} UTC · {game} settings · {input} hotkeys",
            profile.saved_label()
        )
    };
    GameSettingsRow {
        id: SharedString::from(profile.id.to_string()),
        title: title.into(),
        detail: detail.into(),
        backup: profile.backup,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    fn profile(id: u64, account: &str, backup: bool) -> GameSettingsProfile {
        let (game, input) = hypatia_core::fixtures::demo_game_settings();
        GameSettingsProfile {
            id,
            account: account.into(),
            saved_at: 1_765_497_600,
            backup,
            game,
            input,
        }
    }

    #[test]
    fn the_view_follows_the_client_and_the_last_action() {
        let profiles = [profile(2, "Ahri Main#EUW", false), profile(1, "", true)];
        let mut state = SettingsCopyState::default();

        let view = state.view(&profiles, "Smurf#EUW", ClientState::Ready, Lang::En);
        assert!(view.can_write && view.note.is_empty() && view.status.is_empty());
        assert_eq!(view.rows.row_count(), 2);
        let first = view.rows.row_data(0).unwrap();
        assert_eq!(first.id, "2");
        assert_eq!(first.title, "Ahri Main#EUW");
        assert!(first.detail.starts_with("2025-12-12 00:00 UTC"));
        assert!(first.detail.ends_with("hotkeys"));
        let second = view.rows.row_data(1).unwrap();
        assert!(second.backup);
        assert_eq!(second.title, "Unknown account");

        let view = state.view(&profiles, "", ClientState::Busy, Lang::Fr);
        assert!(!view.can_write);
        assert!(view.note.contains("sélection des champions"));
        assert!(view.rows.row_data(0).unwrap().detail.contains("raccourcis"));

        state.status = Some(CopyStatus::Applied(ApplyOutcome {
            applied: 280,
            not_kept: 3,
            backup_id: 9,
        }));
        let view = state.view(&profiles, "Smurf#EUW", ClientState::Ready, Lang::En);
        assert!(view.status.starts_with("Applied 280 settings."));
        assert!(view.status.contains("3 were not taken"));
        assert!(!view.failed);

        state.status = Some(CopyStatus::Failed(SettingsCopyError::ClientOffline));
        let view = state.view(&[], "", ClientState::Offline, Lang::En);
        assert!(view.failed && !view.can_write);
        assert_eq!(view.rows.row_count(), 0);
    }
}
