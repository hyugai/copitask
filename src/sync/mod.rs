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

use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use auth::AuthStore;
use gdrive::{DriveBackend, GoogleDriveClient, RemoteFile};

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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncManifest {
    #[serde(default)]
    pub entries: HashMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    pub drive_file_id: String,
    pub local_hash: String,
    pub remote_md5: String,
    pub remote_modified_time: String,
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
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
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

struct SyncLock(File);

impl Drop for SyncLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_sync_lock(data_dir: &Path, max_wait: Duration) -> Option<SyncLock> {
    let lock_path = data_dir.join(LOCK_FILENAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .ok()?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Some(SyncLock(file)),
            Err(_) if start.elapsed() < max_wait => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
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
            let Some(_lock) = acquire_sync_lock(&data_dir, Duration::ZERO) else {
                // Another copitask / detached sync process is already running.
                last_sync = Instant::now();
                continue;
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
                    synced_gen.store(gen_at_start, Ordering::Release);
                    let _ = event_tx.send(SyncEvent::Status(SyncStatus::Synced));
                    if stats.pulled > 0 || stats.conflicts > 0 {
                        let _ = event_tx.send(SyncEvent::PulledUpdates {
                            pulled: stats.pulled,
                            conflicts: stats.conflicts,
                        });
                    }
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
    let mut drive = GoogleDriveClient::new(client, auth);
    match sync_once_cancellable(data_dir, &mut drive, &AtomicBool::new(false)) {
        Ok(stats) => {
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
    let _lock = acquire_sync_lock(data_dir, CLI_LOCK_WAIT)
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
    let remote_list = backend.list_files()?;
    let mut remote_files: BTreeMap<String, RemoteFile> = BTreeMap::new();
    for rf in remote_list {
        remote_files.insert(rf.relative_path.clone(), rf);
    }

    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    all_paths.extend(local_files.keys().cloned());
    all_paths.extend(remote_files.keys().cloned());
    all_paths.extend(manifest.entries.keys().cloned());

    let mut stats = SyncStats::default();

    for rel in all_paths {
        if cancel.load(Ordering::Acquire) {
            save_manifest(data_dir, &manifest)?;
            return Ok(stats);
        }
        let local = local_files.get(&rel);
        let remote = remote_files.get(&rel);
        let prev = manifest.entries.get(&rel).cloned();

        match (local, remote, prev) {
            (Some(local_hash), Some(rf), Some(entry)) => {
                let local_changed = local_hash != &entry.local_hash;
                let remote_changed = rf.md5_checksum != entry.remote_md5
                    || rf.modified_time != entry.remote_modified_time;

                match (local_changed, remote_changed) {
                    (false, false) => {}
                    (true, false) => {
                        let bytes = read_local_file(data_dir, &rel)?;
                        let updated = backend.upload_file(&rel, Some(&rf.id), &bytes)?;
                        manifest.entries.insert(
                            rel,
                            ManifestEntry {
                                drive_file_id: updated.id,
                                local_hash: local_hash.clone(),
                                remote_md5: updated.md5_checksum,
                                remote_modified_time: updated.modified_time,
                            },
                        );
                        stats.pushed += 1;
                    }
                    (false, true) => {
                        let remote_bytes = backend.download_file(&rf.id)?;
                        write_local_file(data_dir, &rel, &remote_bytes)?;
                        manifest.entries.insert(
                            rel,
                            ManifestEntry {
                                drive_file_id: rf.id.clone(),
                                local_hash: sha256_hex(&remote_bytes),
                                remote_md5: rf.md5_checksum.clone(),
                                remote_modified_time: rf.modified_time.clone(),
                            },
                        );
                        stats.pulled += 1;
                    }
                    (true, true) => {
                        let bytes = read_local_file(data_dir, &rel)?;
                        let remote_bytes = backend.download_file(&rf.id)?;
                        if remote_bytes == bytes {
                            manifest.entries.insert(
                                rel,
                                ManifestEntry {
                                    drive_file_id: rf.id.clone(),
                                    local_hash: local_hash.clone(),
                                    remote_md5: rf.md5_checksum.clone(),
                                    remote_modified_time: rf.modified_time.clone(),
                                },
                            );
                        } else {
                            write_conflict_copy(data_dir, &rel, &remote_bytes)?;
                            let updated = backend.upload_file(&rel, Some(&rf.id), &bytes)?;
                            manifest.entries.insert(
                                rel,
                                ManifestEntry {
                                    drive_file_id: updated.id,
                                    local_hash: local_hash.clone(),
                                    remote_md5: updated.md5_checksum,
                                    remote_modified_time: updated.modified_time,
                                },
                            );
                            stats.pushed += 1;
                            stats.conflicts += 1;
                        }
                    }
                }
            }
            (Some(local_hash), Some(rf), None) => {
                let bytes = read_local_file(data_dir, &rel)?;
                let remote_bytes = backend.download_file(&rf.id)?;
                if remote_bytes == bytes {
                    manifest.entries.insert(
                        rel,
                        ManifestEntry {
                            drive_file_id: rf.id.clone(),
                            local_hash: local_hash.clone(),
                            remote_md5: rf.md5_checksum.clone(),
                            remote_modified_time: rf.modified_time.clone(),
                        },
                    );
                } else {
                    write_conflict_copy(data_dir, &rel, &remote_bytes)?;
                    let updated = backend.upload_file(&rel, Some(&rf.id), &bytes)?;
                    manifest.entries.insert(
                        rel,
                        ManifestEntry {
                            drive_file_id: updated.id,
                            local_hash: local_hash.clone(),
                            remote_md5: updated.md5_checksum,
                            remote_modified_time: updated.modified_time,
                        },
                    );
                    stats.pushed += 1;
                    stats.conflicts += 1;
                }
            }
            (Some(local_hash), None, Some(entry)) => {
                if local_hash != &entry.local_hash {
                    let bytes = read_local_file(data_dir, &rel)?;
                    let created = backend.upload_file(&rel, None, &bytes)?;
                    manifest.entries.insert(
                        rel,
                        ManifestEntry {
                            drive_file_id: created.id,
                            local_hash: local_hash.clone(),
                            remote_md5: created.md5_checksum,
                            remote_modified_time: created.modified_time,
                        },
                    );
                    stats.pushed += 1;
                } else {
                    remove_local_file(data_dir, &rel)?;
                    manifest.entries.remove(&rel);
                    stats.pulled += 1;
                }
            }
            (Some(local_hash), None, None) => {
                let bytes = read_local_file(data_dir, &rel)?;
                let created = backend.upload_file(&rel, None, &bytes)?;
                manifest.entries.insert(
                    rel,
                    ManifestEntry {
                        drive_file_id: created.id,
                        local_hash: local_hash.clone(),
                        remote_md5: created.md5_checksum,
                        remote_modified_time: created.modified_time,
                    },
                );
                stats.pushed += 1;
            }
            (None, Some(rf), Some(entry)) => {
                let remote_changed = rf.md5_checksum != entry.remote_md5
                    || rf.modified_time != entry.remote_modified_time;
                if remote_changed {
                    let remote_bytes = backend.download_file(&rf.id)?;
                    write_local_file(data_dir, &rel, &remote_bytes)?;
                    manifest.entries.insert(
                        rel,
                        ManifestEntry {
                            drive_file_id: rf.id.clone(),
                            local_hash: sha256_hex(&remote_bytes),
                            remote_md5: rf.md5_checksum.clone(),
                            remote_modified_time: rf.modified_time.clone(),
                        },
                    );
                    stats.pulled += 1;
                } else {
                    backend.delete_file(&rf.id)?;
                    manifest.entries.remove(&rel);
                    stats.pushed += 1;
                }
            }
            (None, Some(rf), None) => {
                let remote_bytes = backend.download_file(&rf.id)?;
                write_local_file(data_dir, &rel, &remote_bytes)?;
                manifest.entries.insert(
                    rel,
                    ManifestEntry {
                        drive_file_id: rf.id.clone(),
                        local_hash: sha256_hex(&remote_bytes),
                        remote_md5: rf.md5_checksum.clone(),
                        remote_modified_time: rf.modified_time.clone(),
                    },
                );
                stats.pulled += 1;
            }
            (None, None, Some(_)) => {
                manifest.entries.remove(&rel);
            }
            (None, None, None) => {}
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
        files: HashMap<String, (RemoteFile, Vec<u8>)>,
        next_seq: usize,
        fail_list: bool,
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
        fn list_files(&mut self) -> Result<Vec<RemoteFile>> {
            if self.fail_list {
                anyhow::bail!("network offline");
            }
            Ok(self.files.values().map(|(rf, _)| rf.clone()).collect())
        }

        fn download_file(&mut self, file_id: &str) -> Result<Vec<u8>> {
            self.files
                .get(file_id)
                .map(|(_, bytes)| bytes.clone())
                .context("missing remote file")
        }

        fn upload_file(
            &mut self,
            relative_path: &str,
            existing_id: Option<&str>,
            content: &[u8],
        ) -> Result<RemoteFile> {
            self.next_seq += 1;
            let id = existing_id
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("id-{}", self.next_seq));
            let rf = RemoteFile {
                id: id.clone(),
                relative_path: relative_path.to_string(),
                md5_checksum: sha256_hex(content),
                modified_time: format!("2026-12-18T00:00:{:02}Z", self.next_seq),
            };
            self.files.insert(id, (rf.clone(), content.to_vec()));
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
                conflicts: 0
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
            .upload_file("projects/web/_project.md", Some(&web_id), b"remote v2")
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
            .upload_file("events/local.md", Some(&local_id), b"remote conflict")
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
        let lock1 = acquire_sync_lock(&tmp.path, Duration::ZERO);
        assert!(lock1.is_some());
        let lock2 = acquire_sync_lock(&tmp.path, Duration::ZERO);
        assert!(lock2.is_none());
        drop(lock1);
        let lock3 = acquire_sync_lock(&tmp.path, Duration::ZERO);
        assert!(lock3.is_some());

        // request_shutdown_for_exit returns false for inert / LocalOnly handle
        let mut inert = SyncHandle::inert();
        inert.notify_local_change();
        assert!(!inert.request_shutdown_for_exit(true, &SyncStatus::LocalOnly));
    }
}
