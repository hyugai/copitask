pub mod auth;
pub mod gdrive;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use auth::AuthStore;
use gdrive::{DriveBackend, GoogleDriveClient, RemoteFile, UploadTarget};

const DEBOUNCE_DELAY: Duration = Duration::from_millis(1500);
const PERIODIC_POLL_INTERVAL: Duration = Duration::from_secs(60);
const MANIFEST_FILENAME: &str = ".sync_manifest.json";
const LOCK_FILENAME: &str = ".sync.lock";
const CLI_LOCK_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    LocalOnly,
    Syncing,
    Synced,
    Partial(String),
    Offline(String),
}

#[derive(Debug, Clone)]
pub enum SyncEvent {
    Status(SyncStatus),
    PulledUpdates { pulled: usize, conflicts: usize },
    AuthMessage { message: String, is_error: bool },
}

#[derive(Debug, Clone)]
enum SyncCommand {
    TriggerNow,
    TriggerDebounced,
    LoginInteractive,
    Logout,
    Shutdown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub pulled: usize,
    pub pushed: usize,
    pub conflicts: usize,
    pub skipped_duplicates: BTreeMap<String, usize>,
}

impl SyncStats {
    pub fn duplicate_warning(&self) -> Option<String> {
        if self.skipped_duplicates.is_empty() {
            return None;
        }
        let paths = self
            .skipped_duplicates
            .iter()
            .map(|(path, count)| format!("{count} copies of {path:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "Skipped {paths}. Move extra copies out of the Drive sync folder."
        ))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncManifest {
    #[serde(default)]
    pub root_id: Option<String>,
    #[serde(default)]
    pub entries: HashMap<String, ManifestEntry>,
    /// Reserve an ID on disk before creating a file so a lost response is safe to retry.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub pending_creates: HashMap<String, String>,
}

impl SyncManifest {
    /// Return the unambiguous file, or the number of copies requiring review.
    fn select_remote(
        &self,
        rel: &str,
        mut copies: Vec<RemoteFile>,
        local_exists: bool,
    ) -> Result<Option<RemoteFile>, usize> {
        if copies.len() > 1 {
            // Repeated list results for the same file are not separate copies.
            copies.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            copies.dedup();
        }
        let count = copies.len();
        if count < 2 {
            return Ok(copies.pop());
        }

        // Deleting just one copy would bring another back on the next sync.
        if !local_exists
            || copies[0].md5_checksum.is_empty()
            || copies
                .iter()
                .any(|file| file.md5_checksum != copies[0].md5_checksum)
        {
            return Err(count);
        }
        let tracked_id = self
            .entries
            .get(rel)
            .map(|entry| &entry.drive_file_id)
            .or_else(|| self.pending_creates.get(rel));
        copies
            .into_iter()
            .find(|file| Some(&file.id) == tracked_id)
            .map(Some)
            .ok_or(count)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    pub drive_file_id: String,
    pub local_hash: String,
    pub remote_md5: String,
    pub remote_modified_time: String,
}

impl ManifestEntry {
    fn from_file(file: &RemoteFile, bytes: &[u8]) -> Self {
        Self {
            drive_file_id: file.id.clone(),
            local_hash: sha256_hex(bytes),
            remote_md5: file.md5_checksum.clone(),
            remote_modified_time: file.modified_time.clone(),
        }
    }

    fn matches_remote(&self, file: &RemoteFile) -> bool {
        self.drive_file_id == file.id
            && self.remote_md5 == file.md5_checksum
            && self.remote_modified_time == file.modified_time
    }
}

pub struct SyncHandle {
    cmd_tx: Sender<SyncCommand>,
    event_rx: Receiver<SyncEvent>,
    worker: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    dirty_gen: Arc<AtomicU64>,
    synced_gen: Arc<AtomicU64>,
    signed_in: bool,
}

impl SyncHandle {
    pub fn spawn(data_dir: PathBuf) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<SyncCommand>();
        let (event_tx, event_rx) = mpsc::channel::<SyncEvent>();
        let cancel = Arc::new(AtomicBool::new(false));
        let dirty_gen = Arc::new(AtomicU64::new(0));
        let synced_gen = Arc::new(AtomicU64::new(0));
        let signed_in = AuthStore::default_store().is_some_and(|a| a.is_signed_in());

        let worker_cancel = Arc::clone(&cancel);
        let worker_dirty = Arc::clone(&dirty_gen);
        let worker_synced = Arc::clone(&synced_gen);
        let worker = thread::spawn(move || {
            run_sync_worker(data_dir, cmd_rx, event_tx, worker_cancel, worker_dirty, worker_synced);
        });

        // Implicit initial sync on startup
        let _ = cmd_tx.send(SyncCommand::TriggerNow);

        Self {
            cmd_tx,
            event_rx,
            worker: Some(worker),
            cancel,
            dirty_gen,
            synced_gen,
            signed_in,
        }
    }

    pub fn inert() -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        Self {
            cmd_tx,
            event_rx,
            worker: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dirty_gen: Arc::new(AtomicU64::new(0)),
            synced_gen: Arc::new(AtomicU64::new(0)),
            signed_in: false,
        }
    }

    pub fn notify_local_change(&self) {
        self.dirty_gen.fetch_add(1, Ordering::Release);
        let _ = self.cmd_tx.send(SyncCommand::TriggerDebounced);
    }

    pub fn trigger_login(&self) {
        let _ = self.cmd_tx.send(SyncCommand::LoginInteractive);
    }

    pub fn trigger_logout(&self) {
        let _ = self.cmd_tx.send(SyncCommand::Logout);
    }

    pub fn drain_events(&self) -> Vec<SyncEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    /// Signals the worker to cancel cooperatively without blocking the terminal teardown.
    /// Returns `true` when a detached background `copitask sync` should finish syncing.
    pub fn request_shutdown_for_exit(&mut self, was_syncing: bool, current_status: &SyncStatus) -> bool {
        self.cancel.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(SyncCommand::Shutdown);
        let has_unsynced_changes =
            self.dirty_gen.load(Ordering::Acquire) > self.synced_gen.load(Ordering::Acquire);
        let is_signed_in = self.signed_in || !matches!(current_status, SyncStatus::LocalOnly);
        self.worker.is_some() && is_signed_in && (was_syncing || has_unsynced_changes)
    }
}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(SyncCommand::Shutdown);
        // Intentionally do not block on `join()` so quitting or unwinding never freezes the terminal.
    }
}

/// Spawns a detached `copitask --data-dir <data_dir> sync` subprocess to complete syncing
/// after the TUI has already restored the terminal and exited.
pub fn spawn_detached_sync(data_dir: &Path) {
    let exe = crate::update::current_exe_path();
    let mut cmd = Command::new(exe);
    cmd.arg("--data-dir")
        .arg(data_dir)
        .arg("sync")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let _ = cmd.spawn();
}

fn lock_file(path: &Path, max_wait: Duration) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open sync lock {}", path.display()))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < max_wait => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

// Both locks are released on drop. Distinct local stores can share the same Drive login.
fn acquire_sync_locks(
    data_dir: &Path,
    auth: &AuthStore,
    max_wait: Duration,
) -> Result<Option<(File, File)>> {
    let start = Instant::now();
    let Some(local) = lock_file(&data_dir.join(LOCK_FILENAME), max_wait)? else {
        return Ok(None);
    };
    let shared = auth.tokens_path().with_file_name(".drive-sync.lock");
    Ok(lock_file(&shared, max_wait.saturating_sub(start.elapsed()))?.map(|drive| (local, drive)))
}

fn build_http_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("failed to build HTTP client")
}

fn run_sync_worker(
    data_dir: PathBuf,
    cmd_rx: Receiver<SyncCommand>,
    event_tx: Sender<SyncEvent>,
    cancel: Arc<AtomicBool>,
    dirty_gen: Arc<AtomicU64>,
    synced_gen: Arc<AtomicU64>,
) {
    let Some(auth) = AuthStore::default_store() else {
        let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
        return;
    };

    if !auth.is_signed_in() {
        let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
    }

    let mut pending_at: Option<Instant> = None;
    let mut last_sync = Instant::now();

    loop {
        let wait_timeout = if let Some(deadline) = pending_at {
            deadline.saturating_duration_since(Instant::now())
        } else if auth.is_signed_in() {
            let next_poll = last_sync + PERIODIC_POLL_INTERVAL;
            next_poll.saturating_duration_since(Instant::now())
        } else {
            Duration::from_secs(300)
        };

        let mut run_sync_now = false;
        match cmd_rx.recv_timeout(wait_timeout) {
            Ok(SyncCommand::TriggerNow) => {
                run_sync_now = true;
                pending_at = None;
            }
            Ok(SyncCommand::TriggerDebounced) => {
                pending_at = Some(Instant::now() + DEBOUNCE_DELAY);
            }
            Ok(SyncCommand::LoginInteractive) => {
                let _ = event_tx.send(SyncEvent::AuthMessage {
                    message: "Opening browser for Google Drive sign-in...".to_string(),
                    is_error: false,
                });
                let Ok(client) = build_http_client() else {
                    let _ = event_tx.send(SyncEvent::Status(SyncStatus::Offline(
                        "HTTP init failed".to_string(),
                    )));
                    let _ = event_tx.send(SyncEvent::AuthMessage {
                        message: "Google Drive sign-in failed: HTTP init failed".to_string(),
                        is_error: true,
                    });
                    continue;
                };
                match auth.interactive_login(&client, false, false) {
                    Ok(()) => {
                        let _ = event_tx.send(SyncEvent::AuthMessage {
                            message: "Signed in to Google Drive; auto-sync active".to_string(),
                            is_error: false,
                        });
                        run_sync_now = true;
                        pending_at = None;
                    }
                    Err(err) => {
                        let _ = event_tx.send(SyncEvent::AuthMessage {
                            message: format!("Google Drive sign-in failed: {err}"),
                            is_error: true,
                        });
                        if !auth.is_signed_in() {
                            let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
                        }
                    }
                }
            }
            Ok(SyncCommand::Logout) => {
                pending_at = None;
                match auth.logout() {
                    Ok(true) => {
                        let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
                        let _ = event_tx.send(SyncEvent::AuthMessage {
                            message: "Signed out of Google Drive (using local store)".to_string(),
                            is_error: false,
                        });
                    }
                    Ok(false) => {
                        let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
                        let _ = event_tx.send(SyncEvent::AuthMessage {
                            message: "Already signed out of Google Drive".to_string(),
                            is_error: false,
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(SyncEvent::AuthMessage {
                            message: format!("Sign-out failed: {err}"),
                            is_error: true,
                        });
                    }
                }
            }
            Ok(SyncCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if pending_at.is_some() || auth.is_signed_in() {
                    run_sync_now = true;
                    pending_at = None;
                }
            }
        }

        if run_sync_now && !cancel.load(Ordering::Acquire) {
            if !auth.is_signed_in() {
                let _ = event_tx.send(SyncEvent::Status(SyncStatus::LocalOnly));
                last_sync = Instant::now();
                continue;
            }
            let _locks = match acquire_sync_locks(&data_dir, &auth, Duration::ZERO) {
                Ok(Some(locks)) => locks,
                Ok(None) => {
                    pending_at = Some(Instant::now() + DEBOUNCE_DELAY);
                    continue;
                }
                Err(err) => {
                    let _ = event_tx.send(SyncEvent::Status(SyncStatus::Offline(format!(
                        "Sync paused: {err}"
                    ))));
                    last_sync = Instant::now();
                    continue;
                }
            };
            let gen_at_start = dirty_gen.load(Ordering::Acquire);
            let _ = event_tx.send(SyncEvent::Status(SyncStatus::Syncing));
            let Ok(client) = build_http_client() else {
                let _ = event_tx.send(SyncEvent::Status(SyncStatus::Offline(
                    "HTTP init failed".to_string(),
                )));
                last_sync = Instant::now();
                continue;
            };
            let mut drive = GoogleDriveClient::new(client, auth.clone());
            match sync_once_cancellable(&data_dir, &mut drive, &cancel) {
                Ok(stats) => {
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    if stats.pulled > 0 || stats.conflicts > 0 {
                        let _ = event_tx.send(SyncEvent::PulledUpdates {
                            pulled: stats.pulled,
                            conflicts: stats.conflicts,
                        });
                    }
                    let status = if let Some(reason) = stats.duplicate_warning() {
                        SyncStatus::Partial(reason)
                    } else {
                        synced_gen.store(gen_at_start, Ordering::Release);
                        SyncStatus::Synced
                    };
                    let _ = event_tx.send(SyncEvent::Status(status));
                }
                Err(err) => {
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = event_tx.send(SyncEvent::Status(SyncStatus::Offline(err.to_string())));
                }
            }
            last_sync = Instant::now();
        }
    }
}

pub fn cli_login(data_dir: &Path) -> Result<()> {
    let auth = AuthStore::default_store()
        .context("unable to resolve config directory ($XDG_CONFIG_HOME or $HOME)")?;
    let client = build_http_client()?;
    auth.interactive_login(&client, true, true)?;
    println!(
        "Signed in to Google Drive. Tokens saved to {}",
        auth.tokens_path().display()
    );

    fs::create_dir_all(data_dir.join("events"))?;
    fs::create_dir_all(data_dir.join("projects"))?;
    let _locks = acquire_sync_locks(data_dir, &auth, CLI_LOCK_WAIT)?
        .context("another copitask sync is still running")?;
    let mut drive = GoogleDriveClient::new(client, auth);
    match sync_once_cancellable(data_dir, &mut drive, &AtomicBool::new(false)) {
        Ok(stats) => {
            if let Some(warning) = stats.duplicate_warning() {
                eprintln!("Initial sync partially complete. {warning}");
                return Ok(());
            }
            println!(
                "Initial sync complete (pulled: {}, pushed: {}, conflicts: {}).",
                stats.pulled, stats.pushed, stats.conflicts
            );
        }
        Err(err) => {
            eprintln!("Initial sync deferred (local storage fallback active): {err}");
        }
    }
    Ok(())
}

pub fn cli_logout() -> Result<()> {
    let auth = AuthStore::default_store()
        .context("unable to resolve config directory ($XDG_CONFIG_HOME or $HOME)")?;
    if auth.logout()? {
        println!("Signed out of Google Drive.");
    } else {
        println!("Not currently signed in to Google Drive.");
    }
    Ok(())
}

pub fn cli_sync(data_dir: &Path) -> Result<SyncStats> {
    let auth = AuthStore::default_store()
        .context("unable to resolve config directory ($XDG_CONFIG_HOME or $HOME)")?;
    if !auth.is_signed_in() {
        anyhow::bail!("Not signed in to Google Drive. Run `copitask login` first.");
    }
    let _locks = acquire_sync_locks(data_dir, &auth, CLI_LOCK_WAIT)?
        .context("another copitask sync is still running")?;
    let client = build_http_client()?;
    let mut drive = GoogleDriveClient::new(client, auth);
    sync_once_cancellable(data_dir, &mut drive, &AtomicBool::new(false))
}

/// Performs one two-way sync pass between `data_dir` and `backend` using `.sync_manifest.json`.
#[cfg(test)]
pub fn sync_once(data_dir: &Path, backend: &mut dyn DriveBackend) -> Result<SyncStats> {
    sync_once_cancellable(data_dir, backend, &AtomicBool::new(false))
}

/// Performs one two-way sync pass, stopping cleanly between files when `cancel` is set
/// and saving completed manifest entries atomically before returning.
pub fn sync_once_cancellable(
    data_dir: &Path,
    backend: &mut dyn DriveBackend,
    cancel: &AtomicBool,
) -> Result<SyncStats> {
    fs::create_dir_all(data_dir.join("events"))?;
    fs::create_dir_all(data_dir.join("projects"))?;

    let mut manifest = load_manifest(data_dir)?;
    let local_files = scan_local_markdown(data_dir)?;
    let mut stats = SyncStats::default();
    if cancel.load(Ordering::Acquire) {
        save_manifest(data_dir, &manifest)?;
        return Ok(stats);
    }

    let first_sync = manifest.root_id.is_none() && manifest.entries.is_empty();
    let Some(listing) = backend.list_files(first_sync && !local_files.is_empty())? else {
        if first_sync {
            return Ok(stats);
        }
        bail!("Sync paused: original copitask folder missing. Check the Drive account and folder.");
    };
    if let Some(id) = &manifest.root_id {
        if *id != listing.root_id {
            bail!("Sync paused: Drive folder changed. Reconnect the original account and folder.");
        }
    } else if !first_sync {
        // Older manifests have only file IDs. Require evidence of continuity before
        // treating paths absent from a listing as deletions.
        let known_file = listing.files.iter().any(|file| {
            manifest
                .entries
                .get(&file.relative_path)
                .is_some_and(|entry| entry.drive_file_id == file.id)
        });
        if !known_file {
            bail!("Sync paused: cannot verify the original Drive folder from the old manifest.");
        }
    }
    manifest.root_id = Some(listing.root_id);
    let mut remote_files: BTreeMap<String, Vec<RemoteFile>> = BTreeMap::new();
    for file in listing.files {
        remote_files
            .entry(file.relative_path.clone())
            .or_default()
            .push(file);
    }

    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    all_paths.extend(local_files.keys().cloned());
    all_paths.extend(remote_files.keys().cloned());
    all_paths.extend(manifest.entries.keys().cloned());
    all_paths.extend(manifest.pending_creates.keys().cloned());

    for rel in all_paths {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let local = local_files.get(&rel);
        let prev = manifest.entries.get(&rel);
        let candidates = remote_files.remove(&rel).unwrap_or_default();
        let remote = match manifest.select_remote(&rel, candidates, local.is_some()) {
            Ok(file) => file,
            Err(count) => {
                stats.skipped_duplicates.insert(rel, count);
                continue;
            }
        };
        let remote = remote.as_ref();
        if remote.is_some() || local.is_none() {
            manifest.pending_creates.remove(&rel);
        }

        if let Some(file) = remote
            && !prev.is_some_and(|entry| entry.matches_remote(file))
        {
            let bytes = backend.download_file(&file.id)?;
            // The user can save while the network request runs. Compare the
            // latest bytes with the last synced version, not the earlier scan.
            let current = match fs::read(data_dir.join(&rel)) {
                Ok(content) => Some(content),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            };
            let entry = match current {
                Some(content) if content == bytes => ManifestEntry::from_file(file, &bytes),
                Some(content)
                    if !prev.is_some_and(|old| old.local_hash == sha256_hex(&content)) =>
                {
                    write_conflict_copy(data_dir, &rel, &bytes)?;
                    let updated =
                        backend.upload_file(&rel, UploadTarget::Update(&file.id), &content)?;
                    stats.pushed += 1;
                    stats.conflicts += 1;
                    ManifestEntry::from_file(&updated, &content)
                }
                _ => {
                    write_local_file(data_dir, &rel, &bytes)?;
                    stats.pulled += 1;
                    ManifestEntry::from_file(file, &bytes)
                }
            };
            manifest.entries.insert(rel, entry);
            continue;
        }

        // The remote version is unchanged or absent.
        match (local, remote) {
            (Some(hash), _) if prev.is_some_and(|old| old.local_hash == *hash) => {
                if remote.is_none() {
                    // A local edit during the listing takes priority over a remote deletion.
                    if sha256_file(&data_dir.join(&rel))? != *hash {
                        continue;
                    }
                    remove_local_file(data_dir, &rel)?;
                    manifest.entries.remove(&rel);
                    stats.pulled += 1;
                }
            }
            (Some(_), _) => {
                let bytes = read_local_file(data_dir, &rel)?;
                let target = if let Some(file) = remote {
                    UploadTarget::Update(&file.id)
                } else {
                    if !manifest.pending_creates.contains_key(&rel) {
                        manifest
                            .pending_creates
                            .insert(rel.clone(), backend.reserve_file_id()?);
                        save_manifest(data_dir, &manifest)?;
                    }
                    UploadTarget::Create(&manifest.pending_creates[&rel])
                };
                let updated = backend.upload_file(&rel, target, &bytes)?;
                manifest.pending_creates.remove(&rel);
                manifest
                    .entries
                    .insert(rel, ManifestEntry::from_file(&updated, &bytes));
                stats.pushed += 1;
            }
            (None, Some(file)) => {
                if !data_dir.join(&rel).try_exists()? {
                    backend.delete_file(&file.id)?;
                    manifest.entries.remove(&rel);
                    stats.pushed += 1;
                }
            }
            (None, None) => {
                manifest.entries.remove(&rel);
            }
        }
    }

    save_manifest(data_dir, &manifest)?;
    Ok(stats)
}

fn load_manifest(data_dir: &Path) -> Result<SyncManifest> {
    let path = data_dir.join(MANIFEST_FILENAME);
    if !path.is_file() {
        return Ok(SyncManifest::default());
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let manifest: SyncManifest = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(manifest)
}

fn save_manifest(data_dir: &Path, manifest: &SyncManifest) -> Result<()> {
    let path = data_dir.join(MANIFEST_FILENAME);
    let tmp_path = data_dir.join(format!("{MANIFEST_FILENAME}.tmp"));
    let json = serde_json::to_string_pretty(manifest)?;
    fs::write(&tmp_path, json).with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, &path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

fn scan_local_markdown(data_dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for section in ["events", "projects"] {
        let dir = data_dir.join(section);
        if dir.is_dir() {
            collect_md_recursive(data_dir, &dir, &mut out)?;
        }
    }
    Ok(out)
}

fn collect_md_recursive(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_md_recursive(root, &path, out)?;
        } else if path.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Ok(rel_path) = path.strip_prefix(root)
        {
            let rel = rel_path.to_string_lossy().replace('\\', "/");
            if !rel.contains(".conflict-") {
                let hash = sha256_file(&path)?;
                out.insert(rel, hash);
            }
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read as _;
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

fn read_local_file(data_dir: &Path, rel: &str) -> Result<Vec<u8>> {
    let full = data_dir.join(rel);
    fs::read(&full).with_context(|| format!("failed to read {}", full.display()))
}

fn write_local_file(data_dir: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let full = data_dir.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&full, bytes).with_context(|| format!("failed to write {}", full.display()))?;
    Ok(())
}

fn remove_local_file(data_dir: &Path, rel: &str) -> Result<()> {
    let full = data_dir.join(rel);
    if full.is_file() {
        fs::remove_file(&full).with_context(|| format!("failed to remove {}", full.display()))?;
    }
    let mut cursor = full.parent().map(Path::to_path_buf);
    while let Some(dir) = cursor {
        if dir == data_dir || dir == data_dir.join("events") || dir == data_dir.join("projects") {
            break;
        }
        let is_empty = fs::read_dir(&dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if !is_empty {
            break;
        }
        let _ = fs::remove_dir(&dir);
        cursor = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

fn write_conflict_copy(data_dir: &Path, rel: &str, remote_bytes: &[u8]) -> Result<()> {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stem = rel.strip_suffix(".md").unwrap_or(rel);
    let mut candidate = format!("{stem}.conflict-{epoch}.md");
    let mut idx = 2usize;
    while data_dir.join(&candidate).exists() {
        candidate = format!("{stem}.conflict-{epoch}-{idx}.md");
        idx += 1;
    }
    write_local_file(data_dir, &candidate, remote_bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "copitask_sync_test_{prefix}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Default)]
    struct MockDriveBackend {
        root_id: Option<String>,
        edit_on_download: Option<PathBuf>,
        files: HashMap<String, (RemoteFile, Vec<u8>)>,
        next_seq: usize,
        fail_list: bool,
        lose_create_response: bool,
        hide_files: bool,
    }

    impl MockDriveBackend {
        fn put_remote(&mut self, rel: &str, bytes: &[u8]) -> RemoteFile {
            self.next_seq += 1;
            let id = format!("id-{}", self.next_seq);
            let rf = RemoteFile {
                id: id.clone(),
                relative_path: rel.to_string(),
                md5_checksum: sha256_hex(bytes),
                modified_time: format!("2026-12-18T00:00:{:02}Z", self.next_seq),
            };
            self.files.insert(id, (rf.clone(), bytes.to_vec()));
            rf
        }
    }

    impl DriveBackend for MockDriveBackend {
        fn list_files(&mut self, create_root: bool) -> Result<Option<gdrive::DriveListing>> {
            if self.fail_list {
                anyhow::bail!("network offline");
            }
            if create_root || !self.files.is_empty() {
                self.root_id.get_or_insert_with(|| "root".to_string());
            }
            Ok(self.root_id.clone().map(|root_id| gdrive::DriveListing {
                root_id,
                files: if self.hide_files {
                    vec![]
                } else {
                    self.files.values().map(|(rf, _)| rf.clone()).collect()
                },
            }))
        }

        fn download_file(&mut self, file_id: &str) -> Result<Vec<u8>> {
            if let Some(path) = self.edit_on_download.take() {
                fs::write(path, b"new local edit")?;
            }
            self.files
                .get(file_id)
                .map(|(_, bytes)| bytes.clone())
                .context("missing remote file")
        }

        fn reserve_file_id(&mut self) -> Result<String> {
            self.next_seq += 1;
            Ok(format!("reserved-{}", self.next_seq))
        }

        fn upload_file(
            &mut self,
            relative_path: &str,
            target: UploadTarget<'_>,
            content: &[u8],
        ) -> Result<RemoteFile> {
            self.next_seq += 1;
            let id = match target {
                UploadTarget::Create(id) if self.files.contains_key(id) => bail!("ID already used"),
                UploadTarget::Update(id) if !self.files.contains_key(id) => bail!("no such file"),
                UploadTarget::Create(id) | UploadTarget::Update(id) => id.to_string(),
            };
            let rf = RemoteFile {
                id: id.clone(),
                relative_path: relative_path.to_string(),
                md5_checksum: sha256_hex(content),
                modified_time: format!("2026-12-18T00:00:{:02}Z", self.next_seq),
            };
            self.files.insert(id, (rf.clone(), content.to_vec()));
            if matches!(target, UploadTarget::Create(_))
                && std::mem::take(&mut self.lose_create_response)
            {
                bail!("lost create response");
            }
            Ok(rf)
        }

        fn delete_file(&mut self, file_id: &str) -> Result<()> {
            self.files.remove(file_id);
            Ok(())
        }
    }

    #[test]
    fn two_way_sync_pushes_pulls_deletes_and_creates_conflict_copies() {
        let tmp = TempDir::new("twoway");
        let mut drive = MockDriveBackend::default();

        // 1. Local file pushes to Drive; remote-only file pulls to local
        write_local_file(&tmp.path, "events/local.md", b"local v1").unwrap();
        drive.put_remote("projects/web/_project.md", b"remote v1");

        let s1 = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(
            s1,
            SyncStats {
                pulled: 1,
                pushed: 1,
                ..SyncStats::default()
            }
        );
        assert_eq!(
            fs::read(tmp.path.join("projects/web/_project.md")).unwrap(),
            b"remote v1"
        );
        assert!(drive.files.values().any(|(rf, b)| rf.relative_path == "events/local.md" && b == b"local v1"));

        // 2. Remote update pulls cleanly when local unchanged
        let web_id = drive
            .files
            .values()
            .find(|(rf, _)| rf.relative_path == "projects/web/_project.md")
            .unwrap()
            .0
            .id
            .clone();
        drive
            .upload_file(
                "projects/web/_project.md",
                UploadTarget::Update(&web_id),
                b"remote v2",
            )
            .unwrap();
        let s2 = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(s2.pulled, 1);
        assert_eq!(
            fs::read(tmp.path.join("projects/web/_project.md")).unwrap(),
            b"remote v2"
        );

        // 3. Conflict: both local and remote edit the same file -> keeps local & writes .conflict-*.md
        write_local_file(&tmp.path, "events/local.md", b"local conflict").unwrap();
        let local_id = drive
            .files
            .values()
            .find(|(rf, _)| rf.relative_path == "events/local.md")
            .unwrap()
            .0
            .id
            .clone();
        drive
            .upload_file(
                "events/local.md",
                UploadTarget::Update(&local_id),
                b"remote conflict",
            )
            .unwrap();
        let s3 = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(s3.conflicts, 1);
        assert_eq!(
            fs::read(tmp.path.join("events/local.md")).unwrap(),
            b"local conflict"
        );
        let conflict_files: Vec<_> = fs::read_dir(tmp.path.join("events"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .collect();
        assert_eq!(conflict_files.len(), 1);
        assert_eq!(fs::read(conflict_files[0].path()).unwrap(), b"remote conflict");

        // 4. Local deletion propagates to Drive when remote unchanged
        fs::remove_file(tmp.path.join("events/local.md")).unwrap();
        let s4 = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(s4.pushed, 1);
        assert!(!drive.files.values().any(|(rf, _)| rf.relative_path == "events/local.md"));

        // 5. Offline failure leaves local files intact
        drive.fail_list = true;
        assert!(sync_once(&tmp.path, &mut drive).is_err());
        assert_eq!(
            fs::read(tmp.path.join("projects/web/_project.md")).unwrap(),
            b"remote v2"
        );
    }

    #[test]
    fn cancel_flag_stops_sync_and_saves_manifest_and_lock_is_exclusive() {
        let tmp = TempDir::new("sync_cancel_lock");
        let mut drive = MockDriveBackend::default();
        fs::create_dir_all(tmp.path.join("events")).unwrap();
        fs::create_dir_all(tmp.path.join("projects")).unwrap();
        write_local_file(&tmp.path, "events/a.md", b"a").unwrap();
        write_local_file(&tmp.path, "events/b.md", b"b").unwrap();

        // Pre-canceled sync skips uploading files and writes valid manifest without crashing
        let cancel = AtomicBool::new(true);
        let stats = sync_once_cancellable(&tmp.path, &mut drive, &cancel).unwrap();
        assert_eq!(stats.pushed, 0);
        assert_eq!(stats.pulled, 0);
        assert!(drive.files.is_empty());
        assert!(tmp.path.join(MANIFEST_FILENAME).is_file());

        // Lockfile prevents overlapping sync passes until dropped
        let auth = AuthStore::new(tmp.path.clone());
        let lock1 = acquire_sync_locks(&tmp.path, &auth, Duration::ZERO).unwrap();
        assert!(lock1.is_some());
        let lock2 = acquire_sync_locks(&tmp.path, &auth, Duration::ZERO).unwrap();
        assert!(lock2.is_none());
        let other = TempDir::new("other_store");
        assert!(
            acquire_sync_locks(&other.path, &auth, Duration::ZERO)
                .unwrap()
                .is_none()
        );
        drop(lock1);
        let lock3 = acquire_sync_locks(&other.path, &auth, Duration::ZERO).unwrap();
        assert!(lock3.is_some());

        // request_shutdown_for_exit returns false for inert / LocalOnly handle
        let mut inert = SyncHandle::inert();
        inert.notify_local_change();
        assert!(!inert.request_shutdown_for_exit(true, &SyncStatus::LocalOnly));
    }

    #[test]
    fn missing_or_different_drive_root_preserves_local_files_and_manifest() {
        let tmp = TempDir::new("missing_root");
        let mut drive = MockDriveBackend::default();
        let rel = "events/sample.md";
        write_local_file(&tmp.path, rel, b"sample").unwrap();
        sync_once(&tmp.path, &mut drive).unwrap();
        let manifest = load_manifest(&tmp.path).unwrap();
        for root_id in [None, Some("another-account".into())] {
            let mut other = MockDriveBackend {
                root_id,
                ..Default::default()
            };
            assert!(sync_once(&tmp.path, &mut other).is_err());
            assert!(other.files.is_empty());
            assert_eq!(read_local_file(&tmp.path, rel).unwrap(), b"sample");
            assert_eq!(load_manifest(&tmp.path).unwrap(), manifest);
        }

        // Deleting the last file in the original folder is still a real deletion.
        drive.files.clear();
        assert_eq!(sync_once(&tmp.path, &mut drive).unwrap().pulled, 1);
        assert!(!tmp.path.join(rel).exists());
    }

    #[test]
    fn conflicting_drive_copies_skip_only_their_own_path() {
        let tmp = TempDir::new("duplicate_path");
        let mut drive = MockDriveBackend::default();
        let rel = "events/sample.md";
        write_local_file(&tmp.path, rel, b"original").unwrap();
        sync_once(&tmp.path, &mut drive).unwrap();
        let before = load_manifest(&tmp.path).unwrap();
        let extra = drive.put_remote(rel, b"second");
        write_local_file(&tmp.path, rel, b"local").unwrap();
        write_local_file(&tmp.path, "events/send.md", b"send").unwrap();
        drive.put_remote("events/get.md", b"get");

        let stats = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!((stats.pulled, stats.pushed, stats.conflicts), (1, 1, 0));
        assert_eq!(stats.skipped_duplicates[rel], 2);
        let warning = stats.duplicate_warning().unwrap();
        assert!(warning.contains(rel) && warning.contains("2 copies"));
        assert_eq!(read_local_file(&tmp.path, rel).unwrap(), b"local");
        assert_eq!(read_local_file(&tmp.path, "events/get.md").unwrap(), b"get");
        let after = load_manifest(&tmp.path).unwrap();
        assert_eq!(before.entries[rel], after.entries[rel]);
        assert_eq!(
            drive
                .download_file(&after.entries[rel].drive_file_id)
                .unwrap(),
            b"original"
        );
        assert_eq!(drive.download_file(&extra.id).unwrap(), b"second");
        drive.delete_file(&extra.id).unwrap();
        let retry = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(retry.pushed, 1);
        assert!(retry.duplicate_warning().is_none());
    }

    #[test]
    fn identical_copies_use_the_tracked_id_and_never_delete_an_extra() {
        let tmp = TempDir::new("identical");
        let mut drive = MockDriveBackend::default();
        let rel = "projects/demo/main.md";
        let extra = drive.put_remote(rel, b"same");
        let tracked = drive.put_remote(rel, b"same");
        let third = drive.put_remote(rel, b"same");
        write_local_file(&tmp.path, rel, b"same").unwrap();

        // Equal bytes alone cannot identify an untracked file.
        assert_eq!(
            sync_once(&tmp.path, &mut drive).unwrap().skipped_duplicates[rel],
            3
        );
        let mut manifest = SyncManifest::default();
        manifest
            .entries
            .insert(rel.into(), ManifestEntry::from_file(&tracked, b"same"));
        save_manifest(&tmp.path, &manifest).unwrap();
        assert_eq!(
            sync_once(&tmp.path, &mut drive).unwrap(),
            SyncStats::default()
        );
        assert_eq!(
            load_manifest(&tmp.path).unwrap().entries[rel].drive_file_id,
            tracked.id
        );

        fs::remove_file(tmp.path.join(rel)).unwrap();
        assert_eq!(
            sync_once(&tmp.path, &mut drive).unwrap().skipped_duplicates[rel],
            3
        );
        assert_eq!(drive.files.len(), 3);
        write_local_file(&tmp.path, rel, b"edited").unwrap();
        let stats = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(stats.pushed, 1);
        assert_eq!(drive.download_file(&tracked.id).unwrap(), b"edited");
        assert_eq!(drive.download_file(&extra.id).unwrap(), b"same");
        assert_eq!(drive.download_file(&third.id).unwrap(), b"same");
    }

    #[test]
    fn repeated_list_entries_and_missing_checksums_are_handled_conservatively() {
        let rel = "events/example.md";
        let mut drive = MockDriveBackend::default();
        let mut first = drive.put_remote(rel, b"first");
        let mut other = drive.put_remote(rel, b"other");
        let mut manifest = SyncManifest::default();
        manifest
            .entries
            .insert(rel.into(), ManifestEntry::from_file(&first, b"first"));
        assert_eq!(
            manifest.select_remote(rel, vec![first.clone(), first.clone()], true),
            Ok(Some(first.clone()))
        );
        first.md5_checksum.clear();
        other.md5_checksum.clear();
        assert_eq!(
            manifest.select_remote(rel, vec![first, other], true),
            Err(2)
        );
    }

    #[test]
    fn lost_create_response_reuses_reserved_id_until_file_is_visible() {
        let tmp = TempDir::new("lost_create");
        let rel = "events/sample.md";
        let mut drive = MockDriveBackend {
            lose_create_response: true,
            ..Default::default()
        };
        write_local_file(&tmp.path, rel, b"same").unwrap();
        let err = sync_once(&tmp.path, &mut drive).unwrap_err();
        assert_eq!(err.to_string(), "lost create response");
        let pending = load_manifest(&tmp.path).unwrap().pending_creates[rel].clone();
        assert!(drive.files.contains_key(&pending));

        // Even if a stale listing misses the first upload, the retry cannot create a second file.
        drive.hide_files = true;
        let err = sync_once(&tmp.path, &mut drive).unwrap_err();
        assert_eq!(err.to_string(), "ID already used");
        assert_eq!(drive.files.len(), 1);
        drive.hide_files = false;
        assert_eq!(
            sync_once(&tmp.path, &mut drive).unwrap(),
            SyncStats::default()
        );
        let manifest = load_manifest(&tmp.path).unwrap();
        assert!(manifest.pending_creates.is_empty());
        assert_eq!(manifest.entries[rel].drive_file_id, pending);
    }

    #[test]
    fn old_manifest_requires_a_matching_file_before_binding_to_a_folder() {
        let tmp = TempDir::new("legacy_manifest");
        let mut drive = MockDriveBackend::default();
        write_local_file(&tmp.path, "events/sample.md", b"sample").unwrap();
        sync_once(&tmp.path, &mut drive).unwrap();
        let mut old = load_manifest(&tmp.path).unwrap();
        old.root_id = None;
        save_manifest(&tmp.path, &old).unwrap();
        let mut other = MockDriveBackend::default();
        other.put_remote("events/other.md", b"unrelated");
        assert!(sync_once(&tmp.path, &mut other).is_err());
        assert_eq!(load_manifest(&tmp.path).unwrap(), old);
        sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(load_manifest(&tmp.path).unwrap().root_id, drive.root_id);
    }

    #[test]
    fn local_save_during_download_keeps_both_versions() {
        let tmp = TempDir::new("edit_during_download");
        let rel = "events/sample.md";
        let mut drive = MockDriveBackend::default();
        write_local_file(&tmp.path, rel, b"initial").unwrap();
        sync_once(&tmp.path, &mut drive).unwrap();
        let file = drive.files.keys().next().unwrap().clone();
        drive
            .upload_file(rel, UploadTarget::Update(&file), b"remote edit")
            .unwrap();
        drive.edit_on_download = Some(tmp.path.join(rel));
        let result = sync_once(&tmp.path, &mut drive).unwrap();
        assert_eq!(result.conflicts, 1);
        assert_eq!(read_local_file(&tmp.path, rel).unwrap(), b"new local edit");
        assert_eq!(drive.download_file(&file).unwrap(), b"new local edit");
        let copy = fs::read_dir(tmp.path.join("events"))
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .unwrap();
        assert_eq!(fs::read(copy.path()).unwrap(), b"remote edit");
        assert_eq!(
            sync_once(&tmp.path, &mut drive).unwrap(),
            SyncStats::default()
        );
    }
}
