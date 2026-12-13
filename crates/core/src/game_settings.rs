//! Settings Vault: League's in-game settings and hotkeys of any number of accounts, saved on this
//! PC and applied to whichever account is signed in.
//!
//! Riot keeps them per account, in the cloud, and the client hands them over through
//! `/lol-game-settings/v1/{game,input}-settings`. Saving reads both blocks of the signed-in
//! account (read-only `GET`) into a [`VaultEntry`] kept in `game_settings.json` beside Hypatia's
//! settings: the entry that follows that account is refreshed, or created, and extra named
//! entries can be kept beside it. Applying writes an entry back, on the player's confirmed click,
//! through a closed set of three calls ([`write_calls`]): `PATCH` of each block, then
//! `POST /lol-game-settings/v1/save`. Before any write the target account's own settings are kept
//! as a backup entry, so an apply can always be undone. Entries travel between PCs as an export
//! file ([`export_bytes`], [`parse_import`]). Screen resolution and window mode are not part of
//! these blocks: they stay with the PC (`game.cfg`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use hypatia_shared::{Lang, SourceId, SourceState, SourceStatus};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::lcu_actions::{LcuActionClient, ResolvedLcuCall};
use crate::settings::default_config_dir;
use crate::AppState;

/// Interface, sound and gameplay options (`FloatingText`, `General`, `HUD`, `Volume`…).
pub const GAME_SETTINGS_PATH: &str = "/lol-game-settings/v1/game-settings";
/// Hotkeys (`GameEvents`, `Quickbinds`, `ShopEvents`…).
pub const INPUT_SETTINGS_PATH: &str = "/lol-game-settings/v1/input-settings";
/// Asks the client to persist what was patched (to disk and to the account's cloud copy).
pub const SAVE_PATH: &str = "/lol-game-settings/v1/save";
/// `true` once the client has loaded the signed-in account's settings.
pub const READY_PATH: &str = "/lol-game-settings/v1/ready";
/// The signed-in account, read at each save so an entry is never labelled with a stale Riot ID.
const SUMMONER_PATH: &str = "/lol-summoner/v1/current-summoner";

/// Entries kept, backups aside; the vault refuses more rather than drop any.
pub const MAX_ENTRIES: usize = 100;
/// Automatic backups kept.
pub const MAX_BACKUPS: usize = 5;
/// Longest entry name, in characters.
pub const MAX_NAME_CHARS: usize = 48;
/// `format` field of an export file.
pub const EXPORT_FORMAT: &str = "hypatia-settings-vault";
const EXPORT_VERSION: u32 = 1;
const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024;

const MAX_SECTIONS: usize = 64;
const MAX_KEYS_PER_SECTION: usize = 512;
const MAX_KEY_LEN: usize = 96;
const MAX_STRING_LEN: usize = 512;

/// One block of League settings: section name to `key → scalar value`.
pub type SettingsSections = BTreeMap<String, BTreeMap<String, Value>>;

/// One saved set of game settings and hotkeys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultEntry {
    /// Unique, from the creation time in milliseconds.
    pub id: u64,
    /// Name the player gave it; empty shows the account instead.
    #[serde(default)]
    pub name: String,
    /// Riot ID (`Name#TAG`) of the account it was saved from; empty when unknown.
    #[serde(default)]
    pub account: String,
    /// Unix seconds of the last save.
    pub saved_at: i64,
    /// Saved by Hypatia just before another entry was applied over this account.
    #[serde(default)]
    pub backup: bool,
    /// The entry that "Save" refreshes for its account. Extra named entries do not follow it.
    #[serde(default)]
    pub follows_account: bool,
    #[serde(default)]
    pub game: SettingsSections,
    #[serde(default)]
    pub input: SettingsSections,
}

impl VaultEntry {
    /// Number of individual settings in the game block and in the hotkey block.
    pub fn counts(&self) -> (usize, usize) {
        (count(&self.game), count(&self.input))
    }

    /// `YYYY-MM-DD HH:MM` in UTC.
    pub fn saved_label(&self) -> String {
        format_utc(self.saved_at)
    }

    /// True when `query` (case ignored) appears in the name or the account.
    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || self.name.to_lowercase().contains(&query)
            || self.account.to_lowercase().contains(&query)
    }
}

fn count(sections: &SettingsSections) -> usize {
    sections.values().map(BTreeMap::len).sum()
}

/// Which blocks an apply writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    pub game: bool,
    pub input: bool,
}

impl Parts {
    pub const ALL: Parts = Parts {
        game: true,
        input: true,
    };

    fn any(self) -> bool {
        self.game || self.input
    }
}

/// What a save did.
#[derive(Debug, Clone, PartialEq)]
pub struct SaveOutcome {
    pub entry: VaultEntry,
    /// The account's existing entry was refreshed rather than a new one created.
    pub updated: bool,
}

/// What an apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Settings written and read back with the value sent.
    pub applied: usize,
    /// Settings the client did not keep (unknown to this client version, out of range…).
    pub not_kept: usize,
    /// The settings were read back after the write; `false` when that read failed, so
    /// `not_kept` is unknown (the write itself went through).
    pub verified: bool,
    /// The backup of the account's settings taken before the write.
    pub backup_id: u64,
}

/// What an import did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOutcome {
    pub added: usize,
    /// Entries identical to one already in the vault.
    pub skipped: usize,
    /// Entries left out because the vault holds [`MAX_ENTRIES`] already.
    pub full: usize,
}

/// Game settings or hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    Game,
    Input,
}

/// One setting an apply would change on the signed-in account.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingChange {
    pub block: Block,
    pub section: String,
    pub key: String,
    /// The account's value now; `None` when it has none.
    pub from: Option<Value>,
    pub to: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    /// No League client to talk to.
    ClientOffline,
    /// The client has not loaded the account's settings yet (still signing in).
    NotReady,
    /// Champion select or a game is running: the game owns its settings then.
    InGame,
    /// The entry is gone (deleted meanwhile).
    NotFound,
    /// Neither game settings nor hotkeys were chosen, or the entry holds none of them.
    NothingToApply,
    /// The client answered something that is not a settings block.
    Malformed,
    /// No League account is signed in (or the client has not said which yet).
    NoAccount,
    /// The vault already holds [`MAX_ENTRIES`] entries.
    Full,
    /// The client refused or could not be reached; the detail is Riot's.
    Riot(String),
    /// The client refused part of an apply; the account's previous settings are in the backups.
    WriteFailed(String),
    /// The export file could not be written or read; the detail is the system's.
    File(String),
    /// The chosen file is not a Hypatia settings export.
    NotAnExport,
}

impl VaultError {
    pub fn message(&self, lang: Lang) -> String {
        match self {
            Self::ClientOffline => lang
                .pick(
                    "Open the League client and sign in first.",
                    "Ouvrez le client League et connectez-vous d'abord.",
                )
                .to_string(),
            Self::NotReady => lang
                .pick(
                    "The League client is still loading this account's settings. Try again in a few seconds.",
                    "Le client League charge encore les réglages de ce compte. Réessayez dans quelques secondes.",
                )
                .to_string(),
            Self::InGame => lang
                .pick(
                    "Not during champion select or a game: the game would overwrite them. Try again from the lobby or the home screen.",
                    "Pas pendant la sélection des champions ni en partie : le jeu les écraserait. Réessayez depuis le salon ou l'accueil.",
                )
                .to_string(),
            Self::NotFound => lang
                .pick("This entry no longer exists.", "Cette entrée n'existe plus.")
                .to_string(),
            Self::NothingToApply => lang
                .pick(
                    "Choose game settings, hotkeys, or both.",
                    "Choisissez les réglages de jeu, les raccourcis, ou les deux.",
                )
                .to_string(),
            Self::Malformed => lang
                .pick(
                    "The League client sent settings Hypatia does not recognise.",
                    "Le client League a envoyé des réglages qu'Hypatia ne reconnaît pas.",
                )
                .to_string(),
            Self::NoAccount => lang
                .pick(
                    "No League account is signed in yet.",
                    "Aucun compte League n'est encore connecté.",
                )
                .to_string(),
            Self::Full => lang
                .pick(
                    "The vault is full (100 entries). Delete or export one first.",
                    "Le coffre est plein (100 entrées). Supprimez-en ou exportez-en une d'abord.",
                )
                .to_string(),
            Self::WriteFailed(detail) => format!(
                "{}: {detail}",
                lang.pick(
                    "The League client refused part of the change; the previous settings are in the backups",
                    "Le client League a refusé une partie du changement ; les anciens réglages sont dans les sauvegardes",
                )
            ),
            Self::Riot(detail) => format!(
                "{}: {detail}",
                lang.pick("The League client refused", "Le client League a refusé")
            ),
            Self::File(detail) => format!(
                "{}: {detail}",
                lang.pick("The file could not be used", "Le fichier n'a pas pu être utilisé")
            ),
            Self::NotAnExport => lang
                .pick(
                    "This file is not a Hypatia settings export.",
                    "Ce fichier n'est pas un export de réglages Hypatia.",
                )
                .to_string(),
        }
    }
}

/// True for the gameflow phases where settings must not be read or written.
pub fn phase_blocks_writes(phase: Option<&str>) -> bool {
    matches!(
        phase,
        Some("ChampSelect" | "GameStart" | "InProgress" | "Reconnect" | "WaitingForStats")
    )
}

/// True while the game itself (`League of Legends.exe`) runs. The gameflow phase alone is not
/// enough: a game can run while the client reports `None` (seen live), and the game rewrites its
/// settings when it closes, over anything applied meanwhile.
pub fn game_running(sources: &[SourceState]) -> bool {
    sources
        .iter()
        .any(|s| s.id == SourceId::LiveGame && s.status != SourceStatus::Offline)
}

/// True when the vault must neither read nor write the client: champion select, a game phase,
/// or the game process running. Demo mode follows its simulated phase only.
pub fn writes_blocked(app: &AppState) -> bool {
    let phase = app.store.read().unwrap().phase();
    phase_blocks_writes(phase.as_ref().map(|p| p.phase.as_str()))
        || app.is_in_game()
        || (!app.is_demo_active() && game_running(&app.discovery.get_sources()))
}

/// Turns a client payload into a settings block: an object of sections, each an object of
/// scalar values. Names are bounded and plain; nested or oversized values are left out.
pub fn sections_from_value(value: &Value) -> Result<SettingsSections, VaultError> {
    let obj = value.as_object().ok_or(VaultError::Malformed)?;
    if obj.len() > MAX_SECTIONS {
        return Err(VaultError::Malformed);
    }
    let mut out = SettingsSections::new();
    for (section, entries) in obj {
        if !plain_name(section) {
            continue;
        }
        let Some(entries) = entries.as_object() else {
            continue;
        };
        let mut kept = BTreeMap::new();
        for (key, val) in entries.iter().take(MAX_KEYS_PER_SECTION) {
            if plain_name(key) && scalar(val) {
                kept.insert(key.clone(), val.clone());
            }
        }
        if !kept.is_empty() {
            out.insert(section.clone(), kept);
        }
    }
    Ok(out)
}

fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_KEY_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' ' | '.' | '-'))
}

fn scalar(val: &Value) -> bool {
    match val {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => s.len() <= MAX_STRING_LEN,
        _ => false,
    }
}

fn sections_to_value(sections: &SettingsSections) -> Value {
    Value::Object(
        sections
            .iter()
            .map(|(name, entries)| {
                let entries: Map<String, Value> = entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (name.clone(), Value::Object(entries))
            })
            .collect(),
    )
}

/// A player-given name: trimmed, without control characters, at most [`MAX_NAME_CHARS`].
pub fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// The only League client writes the vault makes: a `PATCH` per chosen block, then `save`.
pub fn write_calls(entry: &VaultEntry, parts: Parts) -> Vec<ResolvedLcuCall> {
    let mut calls = Vec::with_capacity(3);
    if parts.game && !entry.game.is_empty() {
        calls.push(ResolvedLcuCall {
            method: Method::PATCH,
            path: GAME_SETTINGS_PATH.to_string(),
            body: Some(sections_to_value(&entry.game)),
        });
    }
    if parts.input && !entry.input.is_empty() {
        calls.push(ResolvedLcuCall {
            method: Method::PATCH,
            path: INPUT_SETTINGS_PATH.to_string(),
            body: Some(sections_to_value(&entry.input)),
        });
    }
    if !calls.is_empty() {
        calls.push(ResolvedLcuCall {
            method: Method::POST,
            path: SAVE_PATH.to_string(),
            body: None,
        });
    }
    calls
}

/// The settings of `wanted` that `current` does not already hold with the same value.
pub fn changes(
    block: Block,
    wanted: &SettingsSections,
    current: &SettingsSections,
) -> Vec<SettingChange> {
    let mut out = Vec::new();
    for (section, entries) in wanted {
        for (key, to) in entries {
            let from = current.get(section).and_then(|s| s.get(key));
            if !from.is_some_and(|f| same_value(f, to)) {
                out.push(SettingChange {
                    block,
                    section: section.clone(),
                    key: key.clone(),
                    from: from.cloned(),
                    to: to.clone(),
                });
            }
        }
    }
    out
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-6,
        _ => a == b,
    }
}

#[derive(Serialize, Deserialize)]
struct ExportFile {
    format: String,
    version: u32,
    entries: Vec<ExportedEntry>,
}

#[derive(Serialize, Deserialize)]
struct ExportedEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    saved_at: i64,
    #[serde(default)]
    game: Value,
    #[serde(default)]
    input: Value,
}

/// An export file holding `entries`: names, accounts, dates and both blocks, nothing else.
pub fn export_bytes(entries: &[VaultEntry]) -> Vec<u8> {
    let file = ExportFile {
        format: EXPORT_FORMAT.to_string(),
        version: EXPORT_VERSION,
        entries: entries
            .iter()
            .map(|e| ExportedEntry {
                name: e.name.clone(),
                account: e.account.clone(),
                saved_at: e.saved_at,
                game: sections_to_value(&e.game),
                input: sections_to_value(&e.input),
            })
            .collect(),
    };
    serde_json::to_vec_pretty(&file).unwrap_or_default()
}

/// Reads an export file into vault entries (ids still to assign), checked like client payloads.
pub fn parse_import(bytes: &[u8]) -> Result<Vec<VaultEntry>, VaultError> {
    let file: ExportFile = serde_json::from_slice(bytes).map_err(|_| VaultError::NotAnExport)?;
    if file.format != EXPORT_FORMAT || file.version == 0 || file.version > EXPORT_VERSION {
        return Err(VaultError::NotAnExport);
    }
    let mut out = Vec::new();
    for e in file.entries.into_iter().take(MAX_ENTRIES) {
        let game = sections_from_value(&e.game).unwrap_or_default();
        let input = sections_from_value(&e.input).unwrap_or_default();
        if game.is_empty() && input.is_empty() {
            continue;
        }
        let account = clean_name(&e.account);
        out.push(VaultEntry {
            id: 0,
            name: clean_name(&e.name),
            account,
            saved_at: e.saved_at.max(0),
            backup: false,
            follows_account: false,
            game,
            input,
        });
    }
    Ok(out)
}

/// The vault, persisted to one JSON file (or kept in memory only).
#[derive(Debug)]
struct VaultFile {
    /// Where the vault is saved; `None` keeps it in memory only (demo, or a file that could
    /// not be read, which is then left untouched).
    path: Option<PathBuf>,
    entries: Vec<VaultEntry>,
    /// Bumped on every change, so a view repaints only when the vault moved.
    revision: u64,
}

impl VaultFile {
    /// Opens the vault at `path`. A missing file is an empty vault. A file that is not a vault
    /// is moved aside (`game_settings.corrupt-<ms>.json`) rather than overwritten; one that
    /// cannot be read at all keeps the vault in memory for this run.
    fn open(path: Option<PathBuf>) -> Self {
        let mut entries = Vec::new();
        let mut keep_path = path.clone();
        if let Some(p) = path.as_deref() {
            match std::fs::read(p) {
                Ok(bytes) => match serde_json::from_slice::<Vec<VaultEntry>>(&bytes) {
                    Ok(read) => entries = read,
                    Err(err) => {
                        let aside = p.with_file_name(format!(
                            "{}.corrupt-{}.json",
                            p.file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("game_settings"),
                            now_ms()
                        ));
                        tracing::warn!(
                            "The settings vault is not readable ({err}); moving it to {}",
                            aside.display()
                        );
                        if std::fs::rename(p, &aside).is_err() {
                            keep_path = None;
                        }
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        "Could not read the settings vault ({err}); keeping it in memory"
                    );
                    keep_path = None;
                }
            }
        }
        let mut file = Self {
            path: keep_path,
            entries,
            revision: 0,
        };
        file.sort_and_trim();
        file
    }

    fn with_entries(entries: Vec<VaultEntry>) -> Self {
        let mut file = Self {
            path: None,
            entries,
            revision: 0,
        };
        file.sort_and_trim();
        file
    }

    /// Newest saved first. Keeps the five latest backups; entries are never dropped here (the
    /// vault refuses new ones when full) unless a hand-edited file holds more than allowed, and
    /// then the entries that follow an account are kept first.
    fn sort_and_trim(&mut self) {
        self.entries
            .sort_by_key(|e| std::cmp::Reverse((e.saved_at, e.id)));
        let mut backups = 0;
        self.entries.retain(|e| {
            if e.backup {
                backups += 1;
                backups <= MAX_BACKUPS
            } else {
                true
            }
        });
        let kept = self.entries.iter().filter(|e| !e.backup).count();
        if kept > MAX_ENTRIES {
            let mut extra = kept - MAX_ENTRIES;
            for follows in [false, true] {
                for i in (0..self.entries.len()).rev() {
                    let e = &self.entries[i];
                    if extra > 0 && !e.backup && e.follows_account == follows {
                        self.entries.remove(i);
                        extra -= 1;
                    }
                }
            }
        }
        self.revision += 1;
    }

    fn entry_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.backup).count()
    }

    fn get(&self, id: u64) -> Option<&VaultEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    fn unique_id(&self, mut id: u64) -> u64 {
        while self.entries.iter().any(|e| e.id == id) {
            id += 1;
        }
        id
    }

    /// Adds `entry`; refused when the vault is full (backups always fit: the oldest goes).
    fn insert(&mut self, mut entry: VaultEntry) -> Result<VaultEntry, VaultError> {
        if !entry.backup && self.entry_count() >= MAX_ENTRIES {
            return Err(VaultError::Full);
        }
        entry.id = self.unique_id(entry.id);
        self.entries.push(entry.clone());
        self.sort_and_trim();
        self.persist();
        Ok(entry)
    }

    /// Refreshes the entry following `entry.account`, or inserts `entry` as that entry.
    fn save_for_account(&mut self, mut entry: VaultEntry) -> Result<SaveOutcome, VaultError> {
        entry.follows_account = true;
        entry.backup = false;
        let existing = self.entries.iter_mut().find(|e| {
            e.follows_account
                && !e.backup
                && !entry.account.is_empty()
                && e.account == entry.account
        });
        if let Some(existing) = existing {
            existing.saved_at = entry.saved_at;
            existing.game = entry.game;
            existing.input = entry.input;
            let entry = existing.clone();
            self.sort_and_trim();
            self.persist();
            return Ok(SaveOutcome {
                entry,
                updated: true,
            });
        }
        Ok(SaveOutcome {
            entry: self.insert(entry)?,
            updated: false,
        })
    }

    fn rename(&mut self, id: u64, name: &str) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        entry.name = clean_name(name);
        self.revision += 1;
        self.persist();
        true
    }

    fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        let removed = self.entries.len() != before;
        if removed {
            self.revision += 1;
            self.persist();
        }
        removed
    }

    fn import(&mut self, entries: Vec<VaultEntry>, now_ms: u64) -> ImportOutcome {
        let mut outcome = ImportOutcome {
            added: 0,
            skipped: 0,
            full: 0,
        };
        for (n, mut entry) in entries.into_iter().enumerate() {
            let duplicate = self.entries.iter().any(|e| {
                !e.backup
                    && e.name == entry.name
                    && e.account == entry.account
                    && e.game == entry.game
                    && e.input == entry.input
            });
            if duplicate {
                outcome.skipped += 1;
                continue;
            }
            if self.entry_count() >= MAX_ENTRIES {
                outcome.full += 1;
                continue;
            }
            entry.id = self.unique_id(now_ms + n as u64);
            self.entries.push(entry);
            outcome.added += 1;
        }
        if outcome.added > 0 {
            self.sort_and_trim();
            self.persist();
        }
        outcome
    }

    fn persist(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let bytes = serde_json::to_vec_pretty(&self.entries).unwrap_or_default();
        if let Err(err) = write_atomic(path, &bytes) {
            tracing::warn!("Could not save the settings vault: {err}");
        }
    }
}

/// Writes through a temporary file beside `path`, named so it cannot be one of the player's.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.hypatia-{}.tmp", now_ms()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Saves, previews and applies vault entries. Demo mode uses its own in-memory vault, seeded
/// from the demo fixtures, and never talks to the client.
pub struct SettingsVault {
    file: Mutex<VaultFile>,
    demo: Mutex<VaultFile>,
    client: LcuActionClient,
}

impl SettingsVault {
    /// Opens the vault stored at `path`; `None` keeps it in memory only.
    pub fn open(path: Option<PathBuf>) -> Self {
        Self {
            file: Mutex::new(VaultFile::open(path)),
            demo: Mutex::new(VaultFile::with_entries(
                crate::fixtures::demo_vault_entries(),
            )),
            client: LcuActionClient::new(),
        }
    }

    pub fn default_path() -> PathBuf {
        default_config_dir().join("game_settings.json")
    }

    fn vault(&self, demo: bool) -> &Mutex<VaultFile> {
        if demo {
            &self.demo
        } else {
            &self.file
        }
    }

    /// Every entry, backups included, newest first.
    pub fn entries(&self, demo: bool) -> Vec<VaultEntry> {
        self.vault(demo).lock().unwrap().entries.clone()
    }

    /// Changes whenever the vault does (saves, renames, deletes, imports).
    pub fn revision(&self, demo: bool) -> u64 {
        self.vault(demo).lock().unwrap().revision
    }

    pub fn get(&self, demo: bool, id: u64) -> Option<VaultEntry> {
        self.vault(demo).lock().unwrap().get(id).cloned()
    }

    pub fn rename(&self, demo: bool, id: u64, name: &str) -> bool {
        self.vault(demo).lock().unwrap().rename(id, name)
    }

    pub fn delete(&self, demo: bool, id: u64) -> bool {
        self.vault(demo).lock().unwrap().remove(id)
    }

    /// Writes `ids` (or every entry but the backups when empty) to an export file at `path`.
    /// Backups are never exported.
    pub fn export(&self, demo: bool, ids: &[u64], path: &Path) -> Result<usize, VaultError> {
        let entries: Vec<VaultEntry> = self
            .entries(demo)
            .into_iter()
            .filter(|e| !e.backup && (ids.is_empty() || ids.contains(&e.id)))
            .collect();
        if entries.is_empty() {
            return Err(VaultError::NotFound);
        }
        write_atomic(path, &export_bytes(&entries)).map_err(|e| VaultError::File(e.to_string()))?;
        Ok(entries.len())
    }

    /// Adds the entries of the export file at `path`, skipping those already in the vault.
    pub fn import(&self, demo: bool, path: &Path) -> Result<ImportOutcome, VaultError> {
        let size = std::fs::metadata(path)
            .map_err(|e| VaultError::File(e.to_string()))?
            .len();
        if size > MAX_IMPORT_BYTES {
            return Err(VaultError::NotAnExport);
        }
        let bytes = std::fs::read(path).map_err(|e| VaultError::File(e.to_string()))?;
        let entries = parse_import(&bytes)?;
        Ok(self.vault(demo).lock().unwrap().import(entries, now_ms()))
    }

    /// Reads the signed-in account's settings into the entry that follows that account.
    pub async fn save_account(&self, app: &AppState) -> Result<SaveOutcome, VaultError> {
        let demo = app.is_demo_active();
        let entry = self.read_current(app, false).await?;
        self.vault(demo).lock().unwrap().save_for_account(entry)
    }

    /// Reads the signed-in account's settings into a new entry, beside the account's own.
    pub async fn save_new(&self, app: &AppState) -> Result<VaultEntry, VaultError> {
        let demo = app.is_demo_active();
        let entry = self.read_current(app, false).await?;
        self.vault(demo).lock().unwrap().insert(entry)
    }

    /// What applying entry `id` would change on the signed-in account. Only reads.
    pub async fn preview(
        &self,
        app: &AppState,
        id: u64,
        parts: Parts,
    ) -> Result<Vec<SettingChange>, VaultError> {
        let demo = app.is_demo_active();
        let entry = self.get(demo, id).ok_or(VaultError::NotFound)?;
        let current = self.read_current(app, false).await?;
        let mut out = Vec::new();
        if parts.game {
            out.extend(changes(Block::Game, &entry.game, &current.game));
        }
        if parts.input {
            out.extend(changes(Block::Input, &entry.input, &current.input));
        }
        Ok(out)
    }

    /// Writes entry `id` over the signed-in account's settings, after keeping those as a backup
    /// entry, then reads them back to count what the client kept.
    pub async fn apply(
        &self,
        app: &AppState,
        id: u64,
        parts: Parts,
    ) -> Result<ApplyOutcome, VaultError> {
        if !parts.any() {
            return Err(VaultError::NothingToApply);
        }
        let demo = app.is_demo_active();
        let entry = self.get(demo, id).ok_or(VaultError::NotFound)?;
        let calls = write_calls(&entry, parts);
        if calls.is_empty() {
            return Err(VaultError::NothingToApply);
        }
        let pick = |block: &SettingsSections, on: bool| {
            if on {
                block.clone()
            } else {
                SettingsSections::new()
            }
        };
        let wanted_game = pick(&entry.game, parts.game);
        let wanted_input = pick(&entry.input, parts.input);

        let backup = self.read_current(app, true).await?;
        let backup_id = self.vault(demo).lock().unwrap().insert(backup)?.id;
        let total = count(&wanted_game) + count(&wanted_input);

        if demo {
            return Ok(ApplyOutcome {
                applied: total,
                not_kept: 0,
                backup_id,
                verified: true,
            });
        }

        // The backup read takes a moment, and discovery's snapshot can be seconds old: check
        // again right before writing, with a fresh look at the process table.
        if writes_blocked(app) || crate::discovery::process::game_process_running() {
            return Err(VaultError::InGame);
        }
        let (port, token) = lcu_endpoint(app)?;
        self.client
            .execute_calls_localized(port, token.as_deref(), &calls, app.lang())
            .await
            .map_err(|e| VaultError::WriteFailed(e.to_string()))?;

        // The write went through: a failed read-back only leaves the count unchecked.
        match self.read_current(app, false).await {
            Ok(after) => {
                let not_kept = changes(Block::Game, &wanted_game, &after.game).len()
                    + changes(Block::Input, &wanted_input, &after.input).len();
                Ok(ApplyOutcome {
                    applied: total - not_kept,
                    not_kept,
                    backup_id,
                    verified: true,
                })
            }
            Err(_) => Ok(ApplyOutcome {
                applied: total,
                not_kept: 0,
                backup_id,
                verified: false,
            }),
        }
    }

    async fn read_current(&self, app: &AppState, backup: bool) -> Result<VaultEntry, VaultError> {
        if writes_blocked(app) {
            return Err(VaultError::InGame);
        }
        let saved_at_ms = now_ms();
        let (account, game, input) = if app.is_demo_active() {
            let account = app
                .get_summary()
                .summoner
                .as_ref()
                .map(|s| riot_id(&s.display_name, &s.tag_line))
                .unwrap_or_default();
            let (game, input) = crate::fixtures::demo_game_settings();
            (account, game, input)
        } else {
            let (port, token) = lcu_endpoint(app)?;
            let get = |path: &'static str| {
                let token = token.clone();
                async move {
                    let (status, _, body) = app
                        .riot_client
                        .get(port, token.as_deref(), path)
                        .await
                        .map_err(|e| VaultError::Riot(e.to_string()))?;
                    if !status.is_success() {
                        return Err(VaultError::Riot(format!("HTTP {}", status.as_u16())));
                    }
                    Ok(body)
                }
            };
            // Asked now, not taken from the cached summary: after switching accounts the cache
            // can still name the previous one.
            let summoner = match get(SUMMONER_PATH).await {
                Err(VaultError::Riot(detail)) if detail == "HTTP 404" => Value::Null,
                other => other?,
            };
            let text = |key: &str| {
                summoner
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            };
            let account = riot_id(text("gameName"), text("tagLine"));
            if get(READY_PATH).await?.as_bool() == Some(false) {
                return Err(VaultError::NotReady);
            }
            let game = sections_from_value(&get(GAME_SETTINGS_PATH).await?)?;
            let input = sections_from_value(&get(INPUT_SETTINGS_PATH).await?)?;
            (account, game, input)
        };
        if account.is_empty() {
            return Err(VaultError::NoAccount);
        }
        if game.is_empty() && input.is_empty() {
            return Err(VaultError::NotReady);
        }
        Ok(VaultEntry {
            id: saved_at_ms,
            name: String::new(),
            account,
            saved_at: (saved_at_ms / 1000) as i64,
            backup,
            follows_account: false,
            game,
            input,
        })
    }
}

/// `Name#TAG`, or `Name` alone without a tag; empty without a name.
fn riot_id(name: &str, tag: &str) -> String {
    match (name.trim(), tag.trim()) {
        ("", _) => String::new(),
        (name, "") => name.to_string(),
        (name, tag) => format!("{name}#{tag}"),
    }
}

fn lcu_endpoint(app: &AppState) -> Result<(u16, Option<String>), VaultError> {
    let lcu = app.discovery.lcu_args().ok_or(VaultError::ClientOffline)?;
    let port = lcu.app_port.ok_or(VaultError::ClientOffline)?;
    Ok((port, lcu.remoting_auth_token))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// `YYYY-MM-DD HH:MM` (UTC) for Unix seconds.
fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: u64, account: &str, backup: bool) -> VaultEntry {
        let (game, input) = crate::fixtures::demo_game_settings();
        VaultEntry {
            id,
            name: String::new(),
            account: account.into(),
            saved_at: 1_765_497_600,
            backup,
            follows_account: false,
            game,
            input,
        }
    }

    #[test]
    fn keeps_plain_scalar_settings_only() {
        let raw = json!({
            "HUD": { "ShowTimestamps": true, "Movement Mode": 1, "nested": { "x": 1 } },
            "Volume": { "MasterVolume": 0.42, "list": [1, 2] },
            "Weird/Section": { "a": 1 },
            "Empty": {},
            "NotAnObject": 3,
        });
        let sections = sections_from_value(&raw).unwrap();
        assert_eq!(sections.keys().collect::<Vec<_>>(), ["HUD", "Volume"]);
        assert_eq!(sections["HUD"].len(), 2);
        assert_eq!(sections["HUD"]["Movement Mode"], json!(1));
        assert_eq!(sections["Volume"].len(), 1);
        assert_eq!(sections_from_value(&json!([1])), Err(VaultError::Malformed));
    }

    #[test]
    fn writes_only_the_chosen_blocks_then_saves() {
        let e = entry(1, "Demo#EUW", false);
        let calls = write_calls(&e, Parts::ALL);
        let shape: Vec<_> = calls
            .iter()
            .map(|c| (c.method.clone(), c.path.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (Method::PATCH, GAME_SETTINGS_PATH),
                (Method::PATCH, INPUT_SETTINGS_PATH),
                (Method::POST, SAVE_PATH),
            ]
        );
        assert_eq!(
            calls[0].body.as_ref().unwrap()["HUD"]["ShowTimestamps"],
            json!(true)
        );
        let hotkeys = write_calls(
            &e,
            Parts {
                game: false,
                input: true,
            },
        );
        assert_eq!(hotkeys.len(), 2);
        assert_eq!(hotkeys[0].path, INPUT_SETTINGS_PATH);
        assert!(write_calls(
            &e,
            Parts {
                game: false,
                input: false
            }
        )
        .is_empty());
    }

    #[test]
    fn lists_what_would_change() {
        let wanted = entry(1, "", false).game;
        let mut current = wanted.clone();
        current
            .get_mut("Volume")
            .unwrap()
            .insert("MasterVolume".into(), json!(0.1));
        current.get_mut("HUD").unwrap().remove("ShowTimestamps");
        let found = changes(Block::Game, &wanted, &current);
        assert_eq!(found.len(), 2);
        let volume = found.iter().find(|c| c.key == "MasterVolume").unwrap();
        assert_eq!(volume.section, "Volume");
        assert_eq!(volume.from, Some(json!(0.1)));
        assert_eq!(volume.to, json!(0.42));
        let missing = found.iter().find(|c| c.key == "ShowTimestamps").unwrap();
        assert_eq!(missing.from, None);
        // Integers and floats of equal value match.
        let a: SettingsSections = [("S".into(), [("k".into(), json!(1))].into())].into();
        let b: SettingsSections = [("S".into(), [("k".into(), json!(1.0))].into())].into();
        assert!(changes(Block::Game, &a, &b).is_empty());
    }

    #[test]
    fn blocks_reads_and_writes_in_champ_select_and_games() {
        for phase in [
            "ChampSelect",
            "GameStart",
            "InProgress",
            "Reconnect",
            "WaitingForStats",
        ] {
            assert!(phase_blocks_writes(Some(phase)), "{phase}");
        }
        for phase in [None, Some("None"), Some("Lobby"), Some("EndOfGame")] {
            assert!(!phase_blocks_writes(phase));
        }
    }

    #[test]
    fn a_running_game_blocks_whatever_the_phase() {
        let source = |id, status| SourceState {
            id,
            status,
            pid: None,
            port: None,
            protocol: None,
            since: 0,
            events_total: 0,
            bytes_total: 0,
            credential: None,
        };
        let idle = [
            source(SourceId::LeagueClient, SourceStatus::Live),
            source(SourceId::LiveGame, SourceStatus::Offline),
        ];
        assert!(!game_running(&idle));
        let playing = [
            source(SourceId::LeagueClient, SourceStatus::Live),
            source(SourceId::LiveGame, SourceStatus::Live),
        ];
        assert!(game_running(&playing));
        assert!(game_running(&[source(
            SourceId::LiveGame,
            SourceStatus::Discovered
        )]));
    }

    #[test]
    fn saving_refreshes_the_account_entry_and_keeps_named_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game_settings.json");
        let mut vault = VaultFile::open(Some(path.clone()));

        let first = vault
            .save_for_account(entry(10, "Main#EUW", false))
            .unwrap();
        assert!(!first.updated && first.entry.follows_account);
        assert!(vault.rename(first.entry.id, "  Main\tsetup  "));
        let extra = vault.insert(entry(11, "Main#EUW", false)).unwrap();

        let mut newer = entry(20, "Main#EUW", false);
        newer.saved_at += 3600;
        newer
            .game
            .get_mut("Volume")
            .unwrap()
            .insert("MasterVolume".into(), json!(0.9));
        let second = vault.save_for_account(newer).unwrap();
        assert!(second.updated);
        assert_eq!(second.entry.id, first.entry.id, "same entry, refreshed");
        assert_eq!(second.entry.name, "Mainsetup");
        assert_eq!(second.entry.game["Volume"]["MasterVolume"], json!(0.9));

        let other = vault
            .save_for_account(entry(30, "Smurf#EUW", false))
            .unwrap();
        assert!(!other.updated);

        let reopened = VaultFile::open(Some(path));
        assert_eq!(reopened.entries.len(), 3);
        let extra_now = reopened.get(extra.id).unwrap();
        assert!(!extra_now.follows_account);
        assert_eq!(extra_now.game["Volume"]["MasterVolume"], json!(0.42));
    }

    #[test]
    fn keeps_five_backups_and_bumps_equal_ids() {
        let mut vault = VaultFile::open(None);
        for id in 1..=8 {
            vault.insert(entry(id, "A#1", true)).unwrap();
        }
        vault.insert(entry(100, "A#1", false)).unwrap();
        assert_eq!(vault.insert(entry(100, "A#1", false)).unwrap().id, 101);
        let ids: Vec<_> = vault.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, [101, 100, 8, 7, 6, 5, 4]);
        assert!(vault.remove(100));
        assert!(!vault.remove(100));
    }

    #[test]
    fn export_then_import_round_trips_and_skips_duplicates() {
        let mut named = entry(1, "Main#EUW", false);
        named.name = "Ranked".into();
        let bytes = export_bytes(&[named.clone(), entry(2, "Smurf#EUW", false)]);
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains(EXPORT_FORMAT));
        assert!(!text.contains("\"id\""), "ids stay local");

        let parsed = parse_import(&bytes).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "Ranked");
        assert_eq!(parsed[0].game, named.game);

        let mut vault = VaultFile::open(None);
        vault.insert(named).unwrap();
        let outcome = vault.import(parsed, 5_000);
        assert_eq!(
            outcome,
            ImportOutcome {
                added: 1,
                skipped: 1,
                full: 0,
            }
        );
        assert!(vault
            .entries
            .iter()
            .filter(|e| e.id >= 5_000)
            .all(|e| !e.follows_account));

        assert_eq!(parse_import(b"{}"), Err(VaultError::NotAnExport));
        assert_eq!(
            parse_import(br#"{"format":"other","version":1,"entries":[]}"#),
            Err(VaultError::NotAnExport)
        );
        let hostile = json!({
            "format": EXPORT_FORMAT,
            "version": 1,
            "entries": [{ "name": "x", "game": { "HUD": { "ok": 1, "bad": { "deep": 1 } } } }],
        });
        let parsed = parse_import(hostile.to_string().as_bytes()).unwrap();
        assert_eq!(parsed[0].game["HUD"].len(), 1);
    }

    #[test]
    fn a_full_vault_refuses_new_entries_instead_of_dropping_any() {
        let mut vault = VaultFile::open(None);
        let mine = vault
            .save_for_account(entry(1, "Main#EUW", false))
            .unwrap()
            .entry;
        for id in 2..=MAX_ENTRIES as u64 {
            let mut snapshot = entry(id, "Main#EUW", false);
            snapshot.saved_at += id as i64;
            snapshot.name = format!("Snapshot {id}");
            vault.insert(snapshot).unwrap();
        }
        assert_eq!(vault.entry_count(), MAX_ENTRIES);
        assert_eq!(
            vault.insert(entry(500, "Main#EUW", false)),
            Err(VaultError::Full)
        );
        assert_eq!(
            vault.save_for_account(entry(501, "Other#EUW", false)),
            Err(VaultError::Full)
        );
        // Refreshing the account's own entry still works, and a backup still fits.
        assert!(
            vault
                .save_for_account(entry(502, "Main#EUW", false))
                .unwrap()
                .updated
        );
        assert!(vault.insert(entry(503, "Main#EUW", true)).is_ok());
        assert!(
            vault.get(mine.id).is_some(),
            "the oldest-created entry stays"
        );

        let mut extra = entry(600, "Friend#EUW", false);
        extra.name = "Friend".into();
        let outcome = vault.import(vec![extra], 9_000);
        assert_eq!((outcome.added, outcome.full), (0, 1));
    }

    #[test]
    fn a_corrupt_vault_file_is_moved_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game_settings.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let mut vault = VaultFile::open(Some(path.clone()));
        assert!(vault.entries.is_empty());
        vault.insert(entry(1, "Main#EUW", false)).unwrap();

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let aside = names
            .iter()
            .find(|n| n.starts_with("game_settings.corrupt-"))
            .expect("the bad file is kept");
        assert_eq!(
            std::fs::read(dir.path().join(aside)).unwrap(),
            b"{ not json"
        );
        assert_eq!(VaultFile::open(Some(path)).entries.len(), 1);
        assert!(
            !names.iter().any(|n| n.ends_with(".tmp")),
            "no temporary file left behind"
        );
    }

    #[test]
    fn riot_ids_need_a_name() {
        assert_eq!(riot_id("Main", "EUW"), "Main#EUW");
        assert_eq!(riot_id(" Main ", ""), "Main");
        assert_eq!(riot_id("", "EUW"), "");
    }

    #[test]
    fn names_are_cleaned_and_searchable() {
        assert_eq!(clean_name("  Ranked\n setup "), "Ranked setup");
        assert_eq!(clean_name(&"x".repeat(80)).chars().count(), MAX_NAME_CHARS);
        let mut e = entry(1, "Main Account#EUW", false);
        e.name = "ARAM".into();
        assert!(e.matches("aram") && e.matches("main acc") && e.matches(""));
        assert!(!e.matches("smurf"));
    }

    #[test]
    fn formats_dates_in_utc() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_765_497_600 + 3_723), "2025-12-12 01:02");
        assert_eq!(format_utc(951_825_600), "2000-02-29 12:00");
    }
}
