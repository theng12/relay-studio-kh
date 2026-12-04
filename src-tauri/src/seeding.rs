//! Extension worker credentials entered once in Relay, kept in a private file in Relay's own
//! support folder (mode 0600), and seeded into the extension when a profile is prepared, through
//! the extension's own worker. The token is never returned to the page after saving.
use serde::Serialize;
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// Unified covers image + video + audio; legacy kinds remain valid for backwards compatibility.
pub(crate) const KINDS: [&str; 4] = ["unified", "image", "video", "audio"];
const FOLDER_KINDS: [&str; 4] = ["unified", "image", "video", "audio"];
const FILE_VERSION: u8 = 1;

static STORE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
pub(crate) fn init_store(path: PathBuf) {
    let _ = STORE.set(path);
}
fn store_path() -> Result<&'static PathBuf, String> {
    STORE.get().ok_or_else(|| "Relay's worker credential file is unavailable.".to_string())
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
struct Stored {
    worker_id: String,
    token: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct CredentialFile {
    version: u8,
    workers: BTreeMap<String, Stored>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    by_worker: BTreeMap<String, Stored>,
}

impl CredentialFile {
    fn empty() -> Self {
        Self {
            version: FILE_VERSION,
            workers: BTreeMap::new(),
            by_worker: BTreeMap::new(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Status {
    kind: &'static str,
    worker_id: Option<String>,
    has_token: bool,
    /// True when the file exists but cannot be read or parsed; the token must be saved again.
    unreadable: bool,
}

#[derive(Debug)]
enum ReadOutcome {
    Found(Stored),
    Missing,
    Unreadable,
}

fn label(kind: &str) -> &'static str {
    match kind {
        "unified" => "Story Studio",
        "image" => "Image",
        "video" => "Video",
        _ => "Audio",
    }
}
fn load_file(path: &Path) -> Result<CredentialFile, ReadOutcome> {
    match crate::storage::read_private(path) {
        Ok(bytes) => {
            let file: CredentialFile =
                serde_json::from_slice(&bytes).map_err(|_| ReadOutcome::Unreadable)?;
            (file.version == FILE_VERSION).then_some(file).ok_or(ReadOutcome::Unreadable)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(CredentialFile::empty()),
        Err(_) => Err(ReadOutcome::Unreadable),
    }
}

fn save_file(path: &Path, file: &CredentialFile) -> Result<(), String> {
    let bytes = serde_json::to_vec(file)
        .map_err(|_| "Could not encode the worker credentials.".to_string())?;
    crate::storage::write_private(path, &bytes)
        .map_err(|_| "Relay could not save the worker token in its data folder.".to_string())
}

fn valid(stored: &Stored) -> bool {
    !stored.worker_id.is_empty() && !stored.token.is_empty() && stored.worker_id.len() <= 160
}

fn read(kind: &str) -> ReadOutcome {
    let Ok(path) = store_path() else {
        return ReadOutcome::Unreadable;
    };
    match load_file(path) {
        Ok(file) => match file.workers.get(kind) {
            Some(stored) if valid(stored) => ReadOutcome::Found(stored.clone()),
            Some(_) => ReadOutcome::Unreadable,
            None => ReadOutcome::Missing,
        },
        Err(outcome) => outcome,
    }
}

fn read_for_at(path: &Path, kind: &str, worker_id: &str) -> ReadOutcome {
    match load_file(path) {
        Ok(file) => {
            if let Some(stored) = file.by_worker.get(worker_id) {
                return if valid(stored) && stored.worker_id == worker_id {
                    ReadOutcome::Found(stored.clone())
                } else {
                    ReadOutcome::Unreadable
                };
            }
            match file.workers.get(kind) {
                Some(stored) if valid(stored) => ReadOutcome::Found(stored.clone()),
                Some(_) => ReadOutcome::Unreadable,
                None => ReadOutcome::Missing,
            }
        }
        Err(outcome) => outcome,
    }
}

fn read_for(kind: &str, worker_id: &str) -> ReadOutcome {
    let Ok(path) = store_path() else {
        return ReadOutcome::Unreadable;
    };
    read_for_at(path, kind, worker_id)
}

fn write_at(path: &Path, kind: &str, worker_id: &str, token: &str) -> Result<(), String> {
    let mut file = match load_file(path) {
        Ok(file) => file,
        Err(_) => CredentialFile::empty(),
    };
    let entry = Stored {
        worker_id: worker_id.to_string(),
        token: token.to_string(),
    };
    file.by_worker.insert(worker_id.to_string(), entry.clone());
    file.workers.insert(kind.to_string(), entry);
    save_file(path, &file)
}

fn write(kind: &str, worker_id: &str, token: &str) -> Result<(), String> {
    let path = store_path()?;
    write_at(path, kind, worker_id, token)
}

fn remove(kind: &str) -> Result<(), String> {
    let path = store_path()?;
    let mut file = match load_file(path) {
        Ok(file) => file,
        Err(_) => CredentialFile::empty(),
    };
    if let Some(removed) = file.workers.remove(kind) {
        file.by_worker.remove(&removed.worker_id);
    }
    save_file(path, &file)
}

pub(crate) fn status_all() -> Vec<Status> {
    KINDS
        .iter()
        .map(|kind| match read(kind) {
            ReadOutcome::Found(stored) => Status {
                kind,
                worker_id: Some(stored.worker_id),
                has_token: true,
                unreadable: false,
            },
            ReadOutcome::Missing => Status { kind, worker_id: None, has_token: false, unreadable: false },
            ReadOutcome::Unreadable => Status { kind, worker_id: None, has_token: false, unreadable: true },
        })
        .collect()
}

/// The stored credential for a kind, for the pairing check: (worker id, token).
pub(crate) fn stored(kind: &str) -> Option<(String, String)> {
    match read(kind) {
        ReadOutcome::Found(entry) => Some((entry.worker_id, entry.token)),
        _ => None,
    }
}

fn stored_for_at(path: &Path, kind: &str, worker_id: &str) -> Option<(String, String)> {
    match read_for_at(path, kind, worker_id) {
        ReadOutcome::Found(entry) if entry.worker_id == worker_id => Some((entry.worker_id, entry.token)),
        _ => None,
    }
}

/// The stored credential for a specific worker id, falling back to `kind` for v1 files.
pub(crate) fn stored_for(kind: &str, worker_id: &str) -> Option<(String, String)> {
    let path = store_path().ok()?;
    stored_for_at(path, kind, worker_id)
}

/// Stores a token minted through the local pairing file.
pub(crate) fn store_credential(kind: &str, worker_id: &str, token: &str) -> Result<(), String> {
    valid_kind(kind)?;
    write(kind, worker_id, token)
}

fn valid_kind(kind: &str) -> Result<(), String> {
    KINDS.contains(&kind).then_some(()).ok_or_else(|| "Unknown extension kind.".to_string())
}

pub(crate) fn save(kind: &str, worker_id: &str, token: &str) -> Result<(), String> {
    valid_kind(kind)?;
    let worker_id = worker_id.trim();
    let token = token.trim();
    if worker_id.is_empty() || worker_id.len() > 160 {
        return Err("Enter the worker id Gateway showed with this token.".into());
    }
    if token.is_empty() {
        return Err("Enter the worker token.".into());
    }
    write(kind, worker_id, token)
}

pub(crate) fn clear(kind: &str) -> Result<(), String> {
    valid_kind(kind)?;
    remove(kind)
}

/// The storage write for one extension. Each extension keeps its own shape; never invent fields.
/// The extension's local-storage connection block for one kind.
fn local_values(kind: &str, stored: &Stored, origin: &str, machine_id: &str) -> Option<serde_json::Value> {
    let worker_id = serde_json::Value::String(stored.worker_id.clone());
    let token = serde_json::Value::String(stored.token.clone());
    let origin = serde_json::Value::String(origin.to_string());
    let machine = serde_json::Value::String(machine_id.to_string());
    Some(match kind {
        "unified" => serde_json::json!({
            "unifiedGatewayToken": token,
            "gatewayRelayMachineId": machine,
        }),
        "image" => serde_json::json!({
            "gatewayConnection": {
                "gatewayModeEnabled": true,
                "gatewayUrl": origin,
                "gatewayToken": token,
                "gatewayWorkerId": worker_id,
            },
            "imageGeneratorWorkMode": "gateway",
            "gatewayRelayMachineId": machine,
        }),
        "video" => serde_json::json!({
            "gatewayWorkerToken": token,
            "gatewayRelayMachineId": machine,
        }),
        "audio" => serde_json::json!({
            "gatewayModeEnabled": true,
            "gatewayBaseUrl": origin,
            "gatewayWorkerId": worker_id,
            "gatewayWorkerToken": token,
            "gatewayRelayMachineId": machine,
        }),
        _ => return None,
    })
}

/// Fields merged into the synced settings object (`unifiedSettings` for unified, `settings` for legacy video/audio).
fn settings_patch(kind: &str, stored: &Stored, origin: &str) -> Option<serde_json::Value> {
    Some(match kind {
        "unified" => serde_json::json!({
            "gatewayAuto": true,
            "gatewayUrl": origin,
            "gatewayWorkerId": stored.worker_id,
            "gatewayKind": "all",
        }),
        "image" => return None,
        "video" => serde_json::json!({
            "mode": "gateway",
            "gatewayUrl": origin,
            "gatewayWorkerId": stored.worker_id,
        }),
        "audio" => serde_json::json!({ "mode": "gateway" }),
        _ => return None,
    })
}

/// Digest of the credential file: a token change re-prepares every profile, a no-op does not.
pub(crate) fn credentials_digest() -> String {
    let bytes = store_path()
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .unwrap_or_default();
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// Writes one extension's connection through its own service worker, then reads it back. The
/// worker is the only context allowed to write storage in a headless preparation browser, where
/// Chrome's own storage API reports no browser context. A worker that is not up yet is retried.
/// Returns (seeded and verified, the honest row line, the extension's readiness reason).
pub(crate) fn seed_via_worker(
    devtools: &mut super::devtools::Devtools,
    kind: &str,
    extension_id: &str,
    bound_worker_id: Option<&str>,
    origin: &str,
    machine_id: &str,
) -> (bool, String, Option<String>) {
    let Some(bound) = bound_worker_id.filter(|value| !value.is_empty()) else {
        return (false, format!("{}: not seeded — no worker id is bound to this account", label(kind)), None);
    };
    let stored = match read_for(kind, bound) {
        ReadOutcome::Found(value) => value,
        ReadOutcome::Missing => return (false, format!("{}: not seeded — no worker token saved in Relay", label(kind)), None),
        ReadOutcome::Unreadable => return (false, format!("{}: not seeded — its saved worker token could not be read; save it again", label(kind)), None),
    };
    if stored.worker_id != bound {
        return (false, format!("{}: not seeded — the saved token belongs to worker {}, not {}", label(kind), stored.worker_id, bound), None);
    }
    let Some(local) = local_values(kind, &stored, origin, machine_id) else {
        return (false, format!("{}: not seeded — unsupported kind", label(kind)), None);
    };
    let sync_key = if kind == "unified" { "unifiedSettings" } else { "settings" };
    let expression = seed_expression_with_key(sync_key, &local, settings_patch(kind, &stored, origin).as_ref());
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        match devtools.eval_in_extension(extension_id, &expression) {
            Ok(value) => {
                let readiness = readiness_reason(&value);
                return if holds_connection(kind, &value) {
                    (true, format!("{}: seeded as {}", label(kind), bound), readiness)
                } else {
                    (false, format!("{}: written but the extension does not hold the connection (read-back failed)", label(kind)), readiness)
                };
            }
            Err(error) => last = error,
        }
    }
    (false, format!("{}: not seeded — {last}", label(kind)), None)
}

/// The worker expression: merge the synced settings patch, write local, then read both back so
/// Relay verifies the extension's own view rather than its intention.
fn seed_expression_with_key(sync_key: &str, local: &serde_json::Value, patch: Option<&serde_json::Value>) -> String {
    let local = serde_json::to_string(local).unwrap_or_else(|_| "{}".into());
    let merge = match patch {
        Some(patch) => format!(
            "const prevSync = await chrome.storage.sync.get('{sync_key}');const settings = prevSync && typeof prevSync.{sync_key} === 'object' && prevSync.{sync_key} ? prevSync.{sync_key} : {{}};Object.assign(settings, {});await chrome.storage.sync.set({{ {sync_key}: settings }});",
            serde_json::to_string(patch).unwrap_or_else(|_| "{}".into())
        ),
        None => String::new(),
    };
    format!(
        "(async () => {{{merge}await chrome.storage.local.set({local});const local = await chrome.storage.local.get(null);const afterSync = await chrome.storage.sync.get('{sync_key}');return {{ local, settings: (afterSync && afterSync.{sync_key}) || {{}} }};}})()"
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn seed_expression(local: &serde_json::Value, patch: Option<&serde_json::Value>) -> String {
    seed_expression_with_key("settings", local, patch)
}

fn holds_connection(kind: &str, value: &serde_json::Value) -> bool {
    let has = |value: &serde_json::Value, key: &str| {
        value.get(key).and_then(serde_json::Value::as_str).is_some_and(|text| !text.is_empty())
    };
    let local = value.get("local").cloned().unwrap_or(serde_json::Value::Null);
    let settings = value.get("settings").cloned().unwrap_or(serde_json::Value::Null);
    match kind {
        "unified" => {
            settings.get("gatewayAuto").and_then(serde_json::Value::as_bool) == Some(true)
                && has(&settings, "gatewayUrl")
                && has(&settings, "gatewayWorkerId")
                && has(&local, "unifiedGatewayToken")
        }
        "image" => {
            let connection = local.get("gatewayConnection").cloned().unwrap_or(serde_json::Value::Null);
            local.get("imageGeneratorWorkMode").and_then(serde_json::Value::as_str) == Some("gateway")
                && has(&connection, "gatewayUrl")
                && has(&connection, "gatewayWorkerId")
                && has(&connection, "gatewayToken")
        }
        "video" => {
            settings.get("mode").and_then(serde_json::Value::as_str) == Some("gateway")
                && has(&settings, "gatewayUrl")
                && has(&settings, "gatewayWorkerId")
                && has(&local, "gatewayWorkerToken")
        }
        "audio" => {
            settings.get("mode").and_then(serde_json::Value::as_str) == Some("gateway")
                && has(&local, "gatewayBaseUrl")
                && has(&local, "gatewayWorkerId")
                && has(&local, "gatewayWorkerToken")
        }
        _ => false,
    }
}

/// The extension's own readiness object, if it published one.
fn readiness_reason(value: &serde_json::Value) -> Option<String> {
    let local = value.get("local")?;
    let readiness = local.get("gatewayReadiness")?;
    let readiness = match readiness {
        serde_json::Value::String(text) => serde_json::from_str(text).unwrap_or(serde_json::Value::Null),
        other => other.clone(),
    };
    (readiness.get("ready").and_then(serde_json::Value::as_bool) == Some(false))
        .then(|| readiness.get("reason").and_then(serde_json::Value::as_str).map(str::to_string))
        .flatten()
}

#[tauri::command]
pub(crate) async fn extension_worker_status(window: tauri::WebviewWindow) -> Result<Vec<Status>, String> {
    super::local_only(&window)?;
    Ok(status_all())
}

#[tauri::command]
pub(crate) async fn save_extension_worker(
    window: tauri::WebviewWindow,
    kind: String,
    worker_id: String,
    token: String,
) -> Result<Vec<Status>, String> {
    super::local_only(&window)?;
    save(&kind, &worker_id, &token)?;
    Ok(status_all())
}

#[tauri::command]
pub(crate) async fn clear_extension_worker(window: tauri::WebviewWindow, kind: String) -> Result<Vec<Status>, String> {
    super::local_only(&window)?;
    clear(&kind)?;
    Ok(status_all())
}

/// True when the folder belongs to the kind (used to match Chrome's loaded ids to kinds).
pub(crate) fn kind_for_dir(directory: &Path) -> Option<&'static str> {
    let parent = directory.parent()?.file_name()?.to_str()?;
    FOLDER_KINDS.iter().copied().find(|kind| *kind == parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relay-seed-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("extension-workers.json")
    }

    #[test]
    fn credential_file_round_trips_and_never_parses_garbage() {
        let path = temp_path("roundtrip");
        let mut file = CredentialFile::empty();
        file.workers.insert("image".into(), Stored { worker_id: "local-image-1".into(), token: "ekw_secret".into() });
        save_file(&path, &file).unwrap();
        let loaded = load_file(&path).unwrap();
        assert_eq!(loaded.workers.get("image").unwrap().worker_id, "local-image-1");
        std::fs::write(&path, b"not json").unwrap();
        assert!(matches!(load_file(&path), Err(ReadOutcome::Unreadable)));
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600, "credential files are readable only by this user");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn read_back_must_show_the_connection_or_it_is_not_seeded() {
        let seeded = serde_json::json!({
            "local": { "gatewayWorkerToken": "t", "gatewayBaseUrl": "http://127.0.0.1:8787", "gatewayWorkerId": "w" },
            "settings": { "mode": "gateway" }
        });
        assert!(holds_connection("audio", &seeded));
        let missing = serde_json::json!({ "local": { "gatewayWorkerId": "w" }, "settings": { "mode": "gateway" } });
        assert!(!holds_connection("audio", &missing));
    }

    #[test]
    fn readiness_reports_the_extensions_own_reason() {
        let value = serde_json::json!({ "local": { "gatewayReadiness": { "ready": false, "reason": "No open Flow tab." } } });
        assert_eq!(readiness_reason(&value).as_deref(), Some("No open Flow tab."));
        let ready = serde_json::json!({ "local": { "gatewayReadiness": { "ready": true } } });
        assert!(readiness_reason(&ready).is_none());
    }

    #[test]
    fn private_writes_are_0600_and_atomic() {
        let path = temp_path("private");
        crate::storage::write_private(&path, b"secret").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(crate::storage::read_private(&path).unwrap(), b"secret");
        assert!(!path.with_extension("pending").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn seed_expression_with_patch_has_no_duplicate_const_bindings() {
        let expr = seed_expression(
            &serde_json::json!({ "gatewayWorkerToken": "t" }),
            Some(&serde_json::json!({ "mode": "gateway", "gatewayUrl": "http://127.0.0.1:8787" })),
        );
        assert_eq!(expr.matches("const sync ").count(), 0);
        assert_eq!(expr.matches("const prevSync ").count(), 1);
        assert_eq!(expr.matches("const afterSync ").count(), 1);
    }

    #[test]
    fn unified_seeding_builds_and_verifies_unified_storage_keys() {
        let stored = Stored { worker_id: "studio-unified-1".into(), token: "ekw_u".into() };
        let local = local_values("unified", &stored, "http://127.0.0.1:8787", "m1").unwrap();
        let patch = settings_patch("unified", &stored, "http://127.0.0.1:8787").unwrap();
        let expr = seed_expression_with_key("unifiedSettings", &local, Some(&patch));
        assert!(expr.contains("unifiedSettings"));
        assert!(expr.contains("unifiedGatewayToken"));
        let readback = serde_json::json!({ "local": local, "settings": patch });
        assert!(holds_connection("unified", &readback));
    }

    #[test]
    fn per_worker_credentials_do_not_overwrite_each_other_and_fall_back_to_v1_kind() {
        let path = temp_path("per-worker");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Existing v1 JSON without `by_worker` still parses and resolves matching worker_id.
        let v1 = r#"{"version":1,"workers":{"unified":{"worker_id":"story-studio-1","token":"ekw_v1"}}}"#;
        crate::storage::write_private(&path, v1.as_bytes()).unwrap();
        assert_eq!(
            stored_for_at(&path, "unified", "story-studio-1"),
            Some(("story-studio-1".into(), "ekw_v1".into()))
        );
        assert_eq!(stored_for_at(&path, "unified", "story-studio-2"), None);

        // Storing multiple unified workers keeps both tokens intact without overwriting each other.
        write_at(&path, "unified", "story-studio-1", "ekw_one").unwrap();
        write_at(&path, "unified", "story-studio-2", "ekw_two").unwrap();
        assert_eq!(
            stored_for_at(&path, "unified", "story-studio-1"),
            Some(("story-studio-1".into(), "ekw_one".into()))
        );
        assert_eq!(
            stored_for_at(&path, "unified", "story-studio-2"),
            Some(("story-studio-2".into(), "ekw_two".into()))
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
