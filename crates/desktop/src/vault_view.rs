//! Settings Vault on the desktop: what the vault page shows. Reading, writing and storing
//! entries live in `hypatia_core::game_settings`; this keeps the page's own state (selection,
//! search, preview, last action) and turns it into a [`VaultFrame`] for `VaultBridge`.

use hypatia_core::game_settings::{
    ApplyOutcome, Block, ImportOutcome, Parts, SettingChange, VaultEntry, VaultError,
};
use hypatia_shared::Lang;
use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};

use crate::{VaultBridge, VaultChange, VaultItem};

/// Changes listed under the preview; the rest are counted.
pub const SHOWN_CHANGES: usize = 30;

/// The last thing the page did, shown under the account bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultStatus {
    Saved { account: String, updated: bool },
    SavedNew,
    Applied(ApplyOutcome),
    Renamed,
    Deleted,
    Exported { count: usize, path: String },
    Imported(ImportOutcome),
    Failed(VaultError),
}

/// Where the League client stands for the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    Offline,
    /// Champion select or a game.
    Busy,
    Ready,
}

/// What a preview was computed for; a new key means a new read of the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewKey {
    pub id: u64,
    pub saved_at: i64,
    pub parts: (bool, bool),
    pub account: String,
    /// Bumped after every write, so the next preview reads the account again.
    pub stamp: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Preview {
    #[default]
    None,
    Loading(PreviewKey),
    Ready(PreviewKey, Vec<SettingChange>),
    Failed(PreviewKey, VaultError),
}

#[derive(Debug)]
pub struct VaultView {
    pub busy: bool,
    pub status: Option<VaultStatus>,
    pub selected: Option<u64>,
    pub search: String,
    pub parts: Parts,
    pub preview: Preview,
    pub stamp: u64,
    /// The entry whose name fills the name field; another selection refills it.
    pub draft_for: Option<u64>,
    /// The client state at the last paint; coming back to `Ready` (after a game, say) reads
    /// the account again.
    pub last_client: Option<ClientState>,
    /// What the page was last painted from, so a refresh with nothing new skips the repaint.
    pub painted: Option<Painted>,
}

/// The inputs of a paint besides the view itself: demo, account, client, vault revision, language.
pub type Painted = (bool, String, ClientState, u64, Lang);

impl Default for VaultView {
    fn default() -> Self {
        Self {
            busy: false,
            status: None,
            selected: None,
            search: String::new(),
            parts: Parts::ALL,
            preview: Preview::None,
            stamp: 0,
            draft_for: None,
            last_client: None,
            painted: None,
        }
    }
}

/// Everything `VaultBridge` shows, computed without touching the window.
pub struct VaultFrame {
    pub account: String,
    pub can_write: bool,
    pub note: String,
    pub account_saved: bool,
    pub busy: bool,
    pub status: String,
    pub failed: bool,
    pub items: Vec<VaultItem>,
    pub backups: Vec<VaultItem>,
    pub total: i32,
    pub selected: String,
    pub current: VaultItem,
    pub current_name: String,
    /// Set when the name field must be refilled (another entry got selected).
    pub name_draft: Option<String>,
    pub preview_state: i32,
    pub preview_text: String,
    pub changes: Vec<VaultChange>,
    pub hidden_changes: i32,
}

impl VaultView {
    /// Notes the client state; entering `Ready` invalidates the preview, since the account's
    /// settings may have changed meanwhile (a game rewrites them when it closes).
    pub fn note_client(&mut self, client: ClientState) {
        if self.last_client != Some(client) {
            if client == ClientState::Ready {
                self.stamp += 1;
            }
            self.last_client = Some(client);
        }
    }

    /// Clears a preview that failed for a passing reason (client still loading, briefly
    /// unreachable) so the next paint reads again. False when there is nothing to retry.
    pub fn retry_failed(&mut self, key: &PreviewKey) -> bool {
        let passing = matches!(
            &self.preview,
            Preview::Failed(k, VaultError::NotReady | VaultError::Riot(_) | VaultError::ClientOffline | VaultError::NoAccount)
                if k == key
        );
        if passing {
            self.preview = Preview::None;
        }
        passing
    }

    /// Makes sure a present entry is selected: the kept one, else the account's, else the first.
    pub fn settle_selection(&mut self, entries: &[VaultEntry], account: &str) {
        if self
            .selected
            .is_some_and(|id| entries.iter().any(|e| e.id == id))
        {
            return;
        }
        self.selected = entries
            .iter()
            .find(|e| !e.backup && e.follows_account && e.account == account && !account.is_empty())
            .or_else(|| sorted_items(entries, account).first().copied())
            .map(|e| e.id);
    }

    /// The preview the page should show now, `None` when there is nothing to read.
    pub fn preview_key(
        &self,
        entries: &[VaultEntry],
        account: &str,
        client: ClientState,
    ) -> Option<PreviewKey> {
        if client != ClientState::Ready || !(self.parts.game || self.parts.input) {
            return None;
        }
        let entry = entries.iter().find(|e| Some(e.id) == self.selected)?;
        Some(PreviewKey {
            id: entry.id,
            saved_at: entry.saved_at,
            parts: (self.parts.game, self.parts.input),
            account: account.to_string(),
            stamp: self.stamp,
        })
    }

    /// True when `key` has no preview yet, loading or done.
    pub fn needs_preview(&self, key: &Option<PreviewKey>) -> bool {
        let Some(key) = key else {
            return false;
        };
        match &self.preview {
            Preview::None => true,
            Preview::Loading(k) | Preview::Ready(k, _) | Preview::Failed(k, _) => k != key,
        }
    }

    /// Builds what the page shows. Refills the name field only when the selection changed.
    pub fn frame(
        &mut self,
        entries: &[VaultEntry],
        account: &str,
        client: ClientState,
        lang: Lang,
    ) -> VaultFrame {
        let note = match client {
            ClientState::Ready => String::new(),
            ClientState::Offline => VaultError::ClientOffline.message(lang),
            ClientState::Busy => VaultError::InGame.message(lang),
        };
        let items: Vec<VaultItem> = sorted_items(entries, account)
            .into_iter()
            .filter(|e| e.matches(&self.search))
            .map(|e| item(e, account, lang))
            .collect();
        let backups: Vec<VaultItem> = entries
            .iter()
            .filter(|e| e.backup)
            .map(|e| item(e, account, lang))
            .collect();
        let total = entries.iter().filter(|e| !e.backup).count() as i32;
        let current_entry = entries.iter().find(|e| Some(e.id) == self.selected);
        let current = current_entry
            .map(|e| item(e, account, lang))
            .unwrap_or_default();
        let current_name = current_entry.map(|e| e.name.clone()).unwrap_or_default();
        let name_draft = (self.draft_for != self.selected).then(|| current_name.clone());
        self.draft_for = self.selected;

        let key = self.preview_key(entries, account, client);
        let (preview_state, preview_text, changes, hidden) = match (&key, &self.preview) {
            (None, _) => (0, String::new(), Vec::new(), 0),
            (Some(key), Preview::Ready(k, list)) if k == key => {
                let text = if list.is_empty() {
                    if lang.is_fr() {
                        format!("Rien ne change : {account} a déjà ces réglages.")
                    } else {
                        format!("Nothing changes: {account} already has these settings.")
                    }
                } else if lang.is_fr() {
                    format!("{} réglages changent.", list.len())
                } else {
                    format!("{} settings change.", list.len())
                };
                let shown = list
                    .iter()
                    .take(SHOWN_CHANGES)
                    .map(|c| change(c, lang))
                    .collect();
                let hidden = list.len().saturating_sub(SHOWN_CHANGES) as i32;
                (2, text, shown, hidden)
            }
            (Some(key), Preview::Failed(k, err)) if k == key => {
                (3, err.message(lang), Vec::new(), 0)
            }
            (Some(_), _) => (1, String::new(), Vec::new(), 0),
        };

        VaultFrame {
            account: account.to_string(),
            can_write: client == ClientState::Ready,
            note,
            account_saved: !account.is_empty()
                && entries
                    .iter()
                    .any(|e| !e.backup && e.follows_account && e.account == account),
            busy: self.busy,
            status: self.status_text(lang),
            failed: matches!(self.status, Some(VaultStatus::Failed(_))),
            items,
            backups,
            total,
            selected: self.selected.map(|id| id.to_string()).unwrap_or_default(),
            current,
            current_name,
            name_draft,
            preview_state,
            preview_text,
            changes,
            hidden_changes: hidden,
        }
    }

    fn status_text(&self, lang: Lang) -> String {
        let fr = lang.is_fr();
        match &self.status {
            None => String::new(),
            Some(VaultStatus::Saved { account, updated }) => match (fr, updated) {
                (false, false) => format!("Saved the settings of {account} in the vault."),
                (false, true) => format!("Updated the entry of {account}."),
                (true, false) => format!("Réglages de {account} ajoutés au coffre."),
                (true, true) => format!("Entrée de {account} mise à jour."),
            },
            Some(VaultStatus::SavedNew) => lang
                .pick(
                    "Saved as a new entry. Give it a name to find it again.",
                    "Enregistré comme nouvelle entrée. Donnez-lui un nom pour la retrouver.",
                )
                .to_string(),
            Some(VaultStatus::Applied(outcome)) => {
                let mut text = if fr {
                    format!(
                        "{} réglages appliqués. Les anciens sont gardés en sauvegarde.",
                        outcome.applied
                    )
                } else {
                    format!(
                        "Applied {} settings. The previous ones are kept as a backup.",
                        outcome.applied
                    )
                };
                if !outcome.verified {
                    text.push(' ');
                    text.push_str(lang.pick(
                        "Hypatia could not read them back to check.",
                        "Hypatia n'a pas pu les relire pour vérifier.",
                    ));
                } else if outcome.not_kept > 0 {
                    text.push(' ');
                    text.push_str(&if fr {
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
            Some(VaultStatus::Renamed) => lang.pick("Renamed.", "Renommé.").to_string(),
            Some(VaultStatus::Deleted) => {
                lang.pick("Entry deleted.", "Entrée supprimée.").to_string()
            }
            Some(VaultStatus::Exported { count, path }) => {
                if fr {
                    format!("{count} entrée(s) exportée(s) dans {path}")
                } else {
                    format!(
                        "Exported {count} entr{} to {path}",
                        if *count == 1 { "y" } else { "ies" }
                    )
                }
            }
            Some(VaultStatus::Imported(outcome)) => {
                let mut text = match (fr, outcome.skipped) {
                    (false, 0) => format!("Imported {} entries.", outcome.added),
                    (false, n) => format!(
                        "Imported {} entries; {n} already in the vault were skipped.",
                        outcome.added
                    ),
                    (true, 0) => format!("{} entrées importées.", outcome.added),
                    (true, n) => format!(
                        "{} entrées importées ; {n} déjà présentes ont été ignorées.",
                        outcome.added
                    ),
                };
                if outcome.full > 0 {
                    text.push(' ');
                    text.push_str(&if fr {
                        format!(
                            "{} n'ont pas pu entrer : le coffre est plein (100 entrées).",
                            outcome.full
                        )
                    } else {
                        format!(
                            "{} did not fit: the vault is full (100 entries).",
                            outcome.full
                        )
                    });
                }
                text
            }
            Some(VaultStatus::Failed(err)) => err.message(lang),
        }
    }
}

/// Pushes a frame into the page.
pub fn show(bridge: &VaultBridge<'_>, frame: VaultFrame) {
    bridge.set_account(frame.account.into());
    bridge.set_can_write(frame.can_write);
    bridge.set_note(frame.note.into());
    bridge.set_account_saved(frame.account_saved);
    bridge.set_busy(frame.busy);
    bridge.set_status(frame.status.into());
    bridge.set_failed(frame.failed);
    bridge.set_items(ModelRc::new(VecModel::from(frame.items)));
    bridge.set_backups(ModelRc::new(VecModel::from(frame.backups)));
    bridge.set_total(frame.total);
    bridge.set_selected(frame.selected.into());
    bridge.set_current(frame.current);
    bridge.set_current_name(frame.current_name.into());
    if let Some(draft) = frame.name_draft {
        bridge.set_name_draft(draft.into());
        bridge.set_confirm_apply(false);
        bridge.set_confirm_delete(false);
    }
    bridge.set_preview_state(frame.preview_state);
    bridge.set_preview_text(frame.preview_text.into());
    bridge.set_changes(ModelRc::new(VecModel::from(frame.changes)));
    bridge.set_hidden_changes(frame.hidden_changes);
}

/// Entries but backups: the signed-in account's first, then by title.
fn sorted_items<'a>(entries: &'a [VaultEntry], account: &str) -> Vec<&'a VaultEntry> {
    let mut items: Vec<&VaultEntry> = entries.iter().filter(|e| !e.backup).collect();
    items.sort_by_key(|e| {
        (
            account.is_empty() || e.account != account,
            !e.follows_account,
            title_of(e).to_lowercase(),
        )
    });
    items
}

fn title_of(entry: &VaultEntry) -> String {
    if !entry.name.is_empty() {
        entry.name.clone()
    } else {
        entry.account.clone()
    }
}

fn item(entry: &VaultEntry, account: &str, lang: Lang) -> VaultItem {
    let (game, input) = entry.counts();
    let title = match title_of(entry) {
        t if t.is_empty() => lang.pick("Unknown account", "Compte inconnu").to_string(),
        t => t,
    };
    let detail = if lang.is_fr() {
        format!(
            "{} UTC · {game} réglages · {input} raccourcis",
            entry.saved_label()
        )
    } else {
        format!(
            "{} UTC · {game} settings · {input} hotkeys",
            entry.saved_label()
        )
    };
    VaultItem {
        id: SharedString::from(entry.id.to_string()),
        title: title.into(),
        account: entry.account.clone().into(),
        detail: detail.into(),
        backup: entry.backup,
        follows: entry.follows_account,
        signed_in: !account.is_empty() && entry.account == account,
    }
}

fn change(change: &SettingChange, lang: Lang) -> VaultChange {
    let prefix = match change.block {
        Block::Game => "",
        Block::Input => lang.pick("Keys · ", "Touches · "),
    };
    VaultChange {
        label: format!("{prefix}{} · {}", change.section, change.key).into(),
        from: value_label(change.from.as_ref(), lang).into(),
        to: value_label(Some(&change.to), lang).into(),
    }
}

/// A setting value as the page shows it: ON/OFF, numbers without trailing zeros, raw key names.
pub fn value_label(value: Option<&Value>, lang: Lang) -> String {
    match value {
        None => "—".to_string(),
        Some(Value::Bool(true)) => lang.pick("ON", "OUI").to_string(),
        Some(Value::Bool(false)) => lang.pick("OFF", "NON").to_string(),
        Some(Value::Number(n)) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(f)) => {
                let text = format!("{f:.2}");
                text.trim_end_matches('0').trim_end_matches('.').to_string()
            }
            _ => n.to_string(),
        },
        Some(Value::String(s)) if s.is_empty() => lang.pick("(none)", "(aucune)").to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypatia_core::fixtures::{demo_game_settings, demo_vault_entries};
    use hypatia_core::game_settings::changes;
    use serde_json::json;

    const ME: &str = "HypatiaObserver#EUW";

    #[test]
    fn lists_entries_with_the_signed_in_account_first() {
        let entries = demo_vault_entries();
        let mut view = VaultView::default();
        view.settle_selection(&entries, ME);
        assert_eq!(view.selected, Some(4), "the account's own entry");

        let frame = view.frame(&entries, ME, ClientState::Ready, Lang::En);
        let titles: Vec<_> = frame.items.iter().map(|i| i.title.to_string()).collect();
        assert_eq!(titles, [ME, "ARAM setup", "Second Demo#EUW"]);
        assert!(frame.items[0].signed_in && frame.items[0].follows);
        assert_eq!(frame.backups.len(), 1);
        assert_eq!(frame.total, 3);
        assert!(frame.account_saved && frame.can_write);
        assert_eq!(frame.name_draft.as_deref(), Some(""));
        assert_eq!(frame.preview_state, 1, "waiting for the account's settings");

        // Same selection: the name field is left as the player typed it.
        let again = view.frame(&entries, ME, ClientState::Ready, Lang::En);
        assert!(again.name_draft.is_none());

        view.search = "aram".into();
        let found = view.frame(&entries, ME, ClientState::Ready, Lang::Fr);
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.items[0].title, "ARAM setup");
        assert!(found.items[0].detail.contains("raccourcis"));
    }

    #[test]
    fn previews_follow_the_selection_parts_and_writes() {
        let entries = demo_vault_entries();
        let mut view = VaultView {
            selected: Some(3),
            ..VaultView::default()
        };
        let key = view.preview_key(&entries, ME, ClientState::Ready);
        assert!(view.needs_preview(&key));
        assert!(view.preview_key(&entries, ME, ClientState::Busy).is_none());

        let (game, input) = demo_game_settings();
        let second = entries.iter().find(|e| e.id == 3).unwrap();
        let mut list = changes(Block::Game, &second.game, &game);
        list.extend(changes(Block::Input, &second.input, &input));
        view.preview = Preview::Ready(key.clone().unwrap(), list.clone());
        assert!(!view.needs_preview(&key));

        let frame = view.frame(&entries, ME, ClientState::Ready, Lang::En);
        assert_eq!(frame.preview_state, 2);
        assert_eq!(
            frame.preview_text,
            format!("{} settings change.", list.len())
        );
        let volume = frame
            .changes
            .iter()
            .find(|c| c.label == "Volume · MasterVolume")
            .unwrap();
        assert_eq!((volume.from.as_str(), volume.to.as_str()), ("0.42", "0.8"));
        assert!(frame
            .changes
            .iter()
            .any(|c| c.label.starts_with("Keys · Quickbinds")));

        // Back from a game: the account is read again.
        view.note_client(ClientState::Ready);
        view.note_client(ClientState::Busy);
        assert!(view.preview_key(&entries, ME, ClientState::Busy).is_none());
        view.note_client(ClientState::Ready);
        let after_game = view.preview_key(&entries, ME, ClientState::Ready);
        assert!(view.needs_preview(&after_game));

        // A passing failure is retried, a lasting one is not.
        let after_game = after_game.unwrap();
        view.preview = Preview::Failed(after_game.clone(), VaultError::NotReady);
        assert!(!view.needs_preview(&Some(after_game.clone())));
        assert!(view.retry_failed(&after_game));
        assert!(view.needs_preview(&Some(after_game.clone())));
        view.preview = Preview::Failed(after_game.clone(), VaultError::NotFound);
        assert!(!view.retry_failed(&after_game));

        view.parts.input = false;
        assert!(view.needs_preview(&view.preview_key(&entries, ME, ClientState::Ready)));
        view.parts.input = true;
        view.stamp += 1;
        assert!(view.needs_preview(&view.preview_key(&entries, ME, ClientState::Ready)));
    }

    #[test]
    fn reports_the_last_action_and_why_writing_is_off() {
        let entries = demo_vault_entries();
        let mut view = VaultView::default();
        let frame = view.frame(&entries, "", ClientState::Offline, Lang::En);
        assert!(!frame.can_write && !frame.account_saved);
        assert!(frame.note.contains("Open the League client"));

        view.status = Some(VaultStatus::Saved {
            account: ME.into(),
            updated: true,
        });
        let frame = view.frame(&entries, ME, ClientState::Ready, Lang::Fr);
        assert_eq!(frame.status, format!("Entrée de {ME} mise à jour."));

        view.status = Some(VaultStatus::Imported(ImportOutcome {
            added: 2,
            skipped: 1,
            full: 3,
        }));
        let frame = view.frame(&entries, ME, ClientState::Ready, Lang::En);
        assert!(frame.status.contains("1 already in the vault"));
        assert!(frame.status.contains("3 did not fit"));

        view.status = Some(VaultStatus::Failed(VaultError::InGame));
        assert!(view.frame(&entries, ME, ClientState::Busy, Lang::En).failed);
    }

    #[test]
    fn values_read_plainly() {
        assert_eq!(value_label(Some(&json!(true)), Lang::En), "ON");
        assert_eq!(value_label(Some(&json!(false)), Lang::Fr), "NON");
        assert_eq!(
            value_label(Some(&json!(0.4399999976158142)), Lang::En),
            "0.44"
        );
        assert_eq!(value_label(Some(&json!(1.0)), Lang::En), "1");
        assert_eq!(value_label(Some(&json!(50)), Lang::En), "50");
        assert_eq!(
            value_label(Some(&json!("[Ctrl][3]")), Lang::En),
            "[Ctrl][3]"
        );
        assert_eq!(value_label(Some(&json!("")), Lang::Fr), "(aucune)");
        assert_eq!(value_label(None, Lang::En), "—");
    }
}
