//! Settings Copy: carries League's in-game settings and hotkeys from one account to another.
//!
//! Riot keeps them per account, in the cloud, and the client hands them over through
//! `/lol-game-settings/v1/{game,input}-settings`. Saving reads both blocks of the signed-in
//! account (read-only `GET`) into a [`GameSettingsProfile`] kept in `game_settings.json` beside
//! Hypatia's settings. Applying writes one back, on the player's click, through a closed set of
//! three calls ([`write_calls`]): `PATCH` of each block, then `POST /lol-game-settings/v1/save`.
//! Before any write the target account's own settings are saved as a backup profile, so an
//! apply can always be undone. Screen resolution and window mode are not part of these blocks:
//! they stay with the PC (`game.cfg`).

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

/// Profiles kept in total; the oldest go first.
pub const MAX_PROFILES: usize = 30;
/// Automatic backups kept among them.
pub const MAX_BACKUPS: usize = 5;

const MAX_SECTIONS: usize = 64;
const MAX_KEYS_PER_SECTION: usize = 512;
const MAX_NAME_LEN: usize = 96;
const MAX_STRING_LEN: usize = 512;

/// One block of League settings: section name to `key → scalar value`.
pub type SettingsSections = BTreeMap<String, BTreeMap<String, Value>>;

/// A saved copy of one account's game settings and hotkeys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GameSettingsProfile {
    /// Unique, from the save time in milliseconds.
    pub id: u64,
    /// Riot ID (`Name#TAG`) of the account it was saved from; empty when unknown.
    #[serde(default)]
    pub account: String,
    /// Unix seconds.
    pub saved_at: i64,
    /// Saved by Hypatia just before another profile was applied over this account.
    #[serde(default)]
    pub backup: bool,
    #[serde(default)]
    pub game: SettingsSections,
    #[serde(default)]
    pub input: SettingsSections,
}

impl GameSettingsProfile {
    /// Number of individual settings in the game block and in the hotkey block.
    pub fn counts(&self) -> (usize, usize) {
        let count = |s: &SettingsSections| s.values().map(BTreeMap::len).sum();
        (count(&self.game), count(&self.input))
    }

    /// `YYYY-MM-DD HH:MM` in UTC.
    pub fn saved_label(&self) -> String {
        format_utc(self.saved_at)
    }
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

/// What an apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Settings written and read back with the value sent.
    pub applied: usize,
    /// Settings the client did not keep (unknown to this client version, out of range…).
    pub not_kept: usize,
    /// The backup of the account's settings taken before the write.
    pub backup_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsCopyError {
    /// No League client to talk to.
    ClientOffline,
    /// The client has not loaded the account's settings yet (still signing in).
    NotReady,
    /// Champion select or a game is running: the game owns its settings then.
    InGame,
    /// The profile is gone (deleted meanwhile).
    NotFound,
    /// Neither game settings nor hotkeys were chosen, or the profile holds none of them.
    NothingToApply,
    /// The client answered something that is not a settings block.
    Malformed,
    /// The client refused or could not be reached; the detail is Riot's.
    Riot(String),
}

impl SettingsCopyError {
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
                .pick("This profile no longer exists.", "Ce profil n'existe plus.")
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
            Self::Riot(detail) => format!(
                "{}: {detail}",
                lang.pick(
                    "The League client refused",
                    "Le client League a refusé"
                )
            ),
        }
    }
}

/// True for the gameflow phases where settings must not be written.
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

/// True when Settings Copy must neither read nor write: champion select, a game phase, or the
/// game process running. Demo mode follows its simulated phase only.
pub fn writes_blocked(app: &AppState) -> bool {
    let phase = app.store.read().unwrap().phase();
    phase_blocks_writes(phase.as_ref().map(|p| p.phase.as_str()))
        || app.is_in_game()
        || (!app.is_demo_active() && game_running(&app.discovery.get_sources()))
}

/// Turns a client payload into a settings block: an object of sections, each an object of
/// scalar values. Names are bounded and plain; nested or oversized values are left out.
pub fn sections_from_value(value: &Value) -> Result<SettingsSections, SettingsCopyError> {
    let obj = value.as_object().ok_or(SettingsCopyError::Malformed)?;
    if obj.len() > MAX_SECTIONS {
        return Err(SettingsCopyError::Malformed);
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
        && name.len() <= MAX_NAME_LEN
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

/// The only League client writes Settings Copy makes: a `PATCH` per chosen block, then `save`.
pub fn write_calls(profile: &GameSettingsProfile, parts: Parts) -> Vec<ResolvedLcuCall> {
    let mut calls = Vec::with_capacity(3);
    if parts.game && !profile.game.is_empty() {
        calls.push(ResolvedLcuCall {
            method: Method::PATCH,
            path: GAME_SETTINGS_PATH.to_string(),
            body: Some(sections_to_value(&profile.game)),
        });
    }
    if parts.input && !profile.input.is_empty() {
        calls.push(ResolvedLcuCall {
            method: Method::PATCH,
            path: INPUT_SETTINGS_PATH.to_string(),
            body: Some(sections_to_value(&profile.input)),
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

/// Counts the settings of `wanted` that `got` holds with the same value, and those it does not.
fn compare(wanted: &SettingsSections, got: &SettingsSections) -> (usize, usize) {
    let mut same = 0;
    let mut differ = 0;
    for (section, entries) in wanted {
        for (key, val) in entries {
            let kept = got
                .get(section)
                .and_then(|s| s.get(key))
                .is_some_and(|g| same_value(g, val));
            if kept {
                same += 1;
            } else {
                differ += 1;
            }
        }
    }
    (same, differ)
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-6,
        _ => a == b,
    }
}

/// The profile list, persisted to one JSON file (or kept in memory only).
#[derive(Debug)]
struct ProfileFile {
    path: Option<PathBuf>,
    profiles: Vec<GameSettingsProfile>,
}

impl ProfileFile {
    fn open(path: Option<PathBuf>) -> Self {
        let profiles = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<Vec<GameSettingsProfile>>(&bytes).ok())
            .unwrap_or_default();
        let mut file = Self { path, profiles };
        file.sort_and_trim();
        file
    }

    fn sort_and_trim(&mut self) {
        self.profiles.sort_by_key(|p| std::cmp::Reverse(p.id));
        let mut backups = 0;
        self.profiles.retain(|p| {
            if p.backup {
                backups += 1;
                backups <= MAX_BACKUPS
            } else {
                true
            }
        });
        self.profiles.truncate(MAX_PROFILES);
    }

    fn insert(&mut self, mut profile: GameSettingsProfile) -> u64 {
        // Two saves in the same millisecond keep distinct ids.
        while self.profiles.iter().any(|p| p.id == profile.id) {
            profile.id += 1;
        }
        let id = profile.id;
        self.profiles.push(profile);
        self.sort_and_trim();
        self.persist();
        id
    }

    fn remove(&mut self, id: u64) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.id != id);
        let removed = self.profiles.len() != before;
        if removed {
            self.persist();
        }
        removed
    }

    fn persist(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Err(err) = write_atomic(path, &self.profiles) {
            tracing::warn!("Could not save game settings profiles: {err}");
        }
    }
}

fn write_atomic(path: &Path, profiles: &[GameSettingsProfile]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(profiles)?)?;
    std::fs::rename(&tmp, path)
}

/// Saves and applies Game Settings Profiles. Demo mode uses its own in-memory list and never
/// talks to the client.
pub struct SettingsCopy {
    file: Mutex<ProfileFile>,
    demo: Mutex<ProfileFile>,
    client: LcuActionClient,
}

impl SettingsCopy {
    /// Opens the profiles stored at `path`; `None` keeps them in memory only.
    pub fn open(path: Option<PathBuf>) -> Self {
        Self {
            file: Mutex::new(ProfileFile::open(path)),
            demo: Mutex::new(ProfileFile::open(None)),
            client: LcuActionClient::new(),
        }
    }

    pub fn default_path() -> PathBuf {
        default_config_dir().join("game_settings.json")
    }

    fn list(&self, demo: bool) -> &Mutex<ProfileFile> {
        if demo {
            &self.demo
        } else {
            &self.file
        }
    }

    /// Saved profiles, newest first.
    pub fn profiles(&self, demo: bool) -> Vec<GameSettingsProfile> {
        self.list(demo).lock().unwrap().profiles.clone()
    }

    pub fn delete(&self, demo: bool, id: u64) -> bool {
        self.list(demo).lock().unwrap().remove(id)
    }

    /// Reads the signed-in account's settings and keeps them as a new profile.
    pub async fn save_current(
        &self,
        app: &AppState,
    ) -> Result<GameSettingsProfile, SettingsCopyError> {
        let demo = app.is_demo_active();
        let profile = self.read_current(app, false).await?;
        let id = self.list(demo).lock().unwrap().insert(profile.clone());
        Ok(GameSettingsProfile { id, ..profile })
    }

    /// Writes profile `id` over the signed-in account's settings, after saving those as a
    /// backup profile, then reads them back to count what the client kept.
    pub async fn apply(
        &self,
        app: &AppState,
        id: u64,
        parts: Parts,
    ) -> Result<ApplyOutcome, SettingsCopyError> {
        if !parts.any() {
            return Err(SettingsCopyError::NothingToApply);
        }
        let demo = app.is_demo_active();
        let profile = self
            .list(demo)
            .lock()
            .unwrap()
            .profiles
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or(SettingsCopyError::NotFound)?;
        let calls = write_calls(&profile, parts);
        if calls.is_empty() {
            return Err(SettingsCopyError::NothingToApply);
        }
        let wanted_game = if parts.game {
            profile.game.clone()
        } else {
            SettingsSections::new()
        };
        let wanted_input = if parts.input {
            profile.input.clone()
        } else {
            SettingsSections::new()
        };

        let backup = self.read_current(app, true).await?;
        let backup_id = self.list(demo).lock().unwrap().insert(backup);

        if demo {
            let (game, input) = profile.counts();
            let applied = if parts.game { game } else { 0 } + if parts.input { input } else { 0 };
            return Ok(ApplyOutcome {
                applied,
                not_kept: 0,
                backup_id,
            });
        }

        if writes_blocked(app) {
            return Err(SettingsCopyError::InGame);
        }
        let (port, token) = lcu_endpoint(app)?;
        let lang = app.lang();
        self.client
            .execute_calls_localized(port, token.as_deref(), &calls, lang)
            .await
            .map_err(|e| SettingsCopyError::Riot(e.to_string()))?;

        let after = self.read_current(app, false).await?;
        let (same_game, differ_game) = compare(&wanted_game, &after.game);
        let (same_input, differ_input) = compare(&wanted_input, &after.input);
        Ok(ApplyOutcome {
            applied: same_game + same_input,
            not_kept: differ_game + differ_input,
            backup_id,
        })
    }

    async fn read_current(
        &self,
        app: &AppState,
        backup: bool,
    ) -> Result<GameSettingsProfile, SettingsCopyError> {
        if writes_blocked(app) {
            return Err(SettingsCopyError::InGame);
        }
        let account = app
            .get_summary()
            .summoner
            .as_ref()
            .filter(|s| !s.display_name.is_empty())
            .map(|s| {
                if s.tag_line.is_empty() {
                    s.display_name.clone()
                } else {
                    format!("{}#{}", s.display_name, s.tag_line)
                }
            })
            .unwrap_or_default();
        let saved_at_ms = now_ms();
        let (game, input) = if app.is_demo_active() {
            crate::fixtures::demo_game_settings()
        } else {
            let (port, token) = lcu_endpoint(app)?;
            let get = |path: &'static str| {
                let token = token.clone();
                async move {
                    let (status, _, body) = app
                        .riot_client
                        .get(port, token.as_deref(), path)
                        .await
                        .map_err(|e| SettingsCopyError::Riot(e.to_string()))?;
                    if !status.is_success() {
                        return Err(SettingsCopyError::Riot(format!("HTTP {}", status.as_u16())));
                    }
                    Ok(body)
                }
            };
            if get(READY_PATH).await?.as_bool() == Some(false) {
                return Err(SettingsCopyError::NotReady);
            }
            let game = sections_from_value(&get(GAME_SETTINGS_PATH).await?)?;
            let input = sections_from_value(&get(INPUT_SETTINGS_PATH).await?)?;
            (game, input)
        };
        if game.is_empty() && input.is_empty() {
            return Err(SettingsCopyError::NotReady);
        }
        Ok(GameSettingsProfile {
            id: saved_at_ms,
            account,
            saved_at: (saved_at_ms / 1000) as i64,
            backup,
            game,
            input,
        })
    }
}

fn lcu_endpoint(app: &AppState) -> Result<(u16, Option<String>), SettingsCopyError> {
    let lcu = app
        .discovery
        .lcu_args()
        .ok_or(SettingsCopyError::ClientOffline)?;
    let port = lcu.app_port.ok_or(SettingsCopyError::ClientOffline)?;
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

    fn profile(id: u64, backup: bool) -> GameSettingsProfile {
        let (game, input) = crate::fixtures::demo_game_settings();
        GameSettingsProfile {
            id,
            account: "Demo#EUW".into(),
            saved_at: 1_765_497_600,
            backup,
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
        assert_eq!(
            sections_from_value(&json!([1])),
            Err(SettingsCopyError::Malformed)
        );
    }

    #[test]
    fn writes_only_the_chosen_blocks_then_saves() {
        let p = profile(1, false);
        let calls = write_calls(&p, Parts::ALL);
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
            &p,
            Parts {
                game: false,
                input: true,
            },
        );
        assert_eq!(hotkeys.len(), 2);
        assert_eq!(hotkeys[0].path, INPUT_SETTINGS_PATH);
        assert!(write_calls(
            &p,
            Parts {
                game: false,
                input: false
            }
        )
        .is_empty());
    }

    #[test]
    fn counts_what_the_client_kept() {
        let wanted = profile(1, false).game;
        let mut got = wanted.clone();
        got.get_mut("Volume")
            .unwrap()
            .insert("MasterVolume".into(), json!(0.1));
        got.get_mut("HUD").unwrap().remove("ShowTimestamps");
        let total: usize = wanted.values().map(BTreeMap::len).sum();
        assert_eq!(compare(&wanted, &got), (total - 2, 2));
        // Integers and floats of equal value match.
        let a: SettingsSections = [("S".into(), [("k".into(), json!(1))].into())].into();
        let b: SettingsSections = [("S".into(), [("k".into(), json!(1.0))].into())].into();
        assert_eq!(compare(&a, &b), (1, 0));
    }

    #[test]
    fn blocks_writes_in_champ_select_and_games() {
        for phase in ["ChampSelect", "GameStart", "InProgress", "Reconnect"] {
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
        let starting = [source(SourceId::LiveGame, SourceStatus::Discovered)];
        assert!(game_running(&starting));
    }

    #[test]
    fn persists_newest_first_and_trims_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game_settings.json");
        let mut file = ProfileFile::open(Some(path.clone()));
        for id in 1..=8 {
            file.insert(profile(id, true));
        }
        file.insert(profile(100, false));
        assert_eq!(file.insert(profile(100, false)), 101, "same id is bumped");

        let reopened = ProfileFile::open(Some(path));
        let ids: Vec<_> = reopened.profiles.iter().map(|p| p.id).collect();
        assert_eq!(ids, [101, 100, 8, 7, 6, 5, 4]);
        assert!(reopened.profiles[2..].iter().all(|p| p.backup));

        let mut reopened = reopened;
        assert!(reopened.remove(100));
        assert!(!reopened.remove(100));
    }

    #[test]
    fn formats_dates_in_utc() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_765_497_600 + 3_723), "2025-12-12 01:02");
        assert_eq!(format_utc(951_825_600), "2000-02-29 12:00");
    }
}
