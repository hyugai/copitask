use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::Deserialize;

const GITHUB_MAIN_COMMIT_URL: &str =
    "https://api.github.com/repos/hyugai/copitask/commits/main";
const GITHUB_HTTPS_REPO: &str = "https://github.com/hyugai/copitask.git";
const GITHUB_SSH_REPO: &str = "ssh://git@github.com/hyugai/copitask.git";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub remote_sha: String,
    pub short_sha: String,
    pub summary: String,
}

#[derive(Debug, Deserialize)]
struct GitHubCommitResponse {
    sha: String,
    commit: GitHubCommitMeta,
}

#[derive(Debug, Deserialize)]
struct GitHubCommitMeta {
    message: String,
}

pub fn build_commit() -> &'static str {
    option_env!("COPITASK_BUILD_COMMIT").unwrap_or("")
}

pub fn repo_dir() -> &'static str {
    option_env!("COPITASK_REPO_DIR").unwrap_or("")
}

pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Spawns a non-blocking background thread to check if `origin/main` has a newer commit.
pub fn spawn_update_check() -> Receiver<Option<UpdateInfo>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(check_main_update());
    });
    rx
}

pub fn check_main_update() -> Option<UpdateInfo> {
    let current = build_commit().trim();
    if current.is_empty() {
        return None;
    }

    let (remote_sha, summary) = fetch_remote_main_head()?;
    if remote_sha.is_empty() || remote_sha == current {
        return None;
    }

    let local_repo = Path::new(repo_dir());
    if local_repo.join(".git").exists() && is_git_ancestor(local_repo, &remote_sha, current) {
        return None;
    }

    Some(UpdateInfo {
        short_sha: short_sha(&remote_sha).to_string(),
        remote_sha,
        summary,
    })
}

fn fetch_remote_main_head() -> Option<(String, String)> {
    if let Some(res) = fetch_github_api_main() {
        return Some(res);
    }

    let local_repo = Path::new(repo_dir());
    if local_repo.join(".git").exists()
        && let Some(res) = fetch_git_ls_remote_main(Some(local_repo), "origin")
    {
        return Some(res);
    }

    fetch_git_ls_remote_main(None, GITHUB_SSH_REPO)
        .or_else(|| fetch_git_ls_remote_main(None, GITHUB_HTTPS_REPO))
}

fn fetch_github_api_main() -> Option<(String, String)> {
    let client = Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let resp = client
        .get(GITHUB_MAIN_COMMIT_URL)
        .header(reqwest::header::USER_AGENT, "copitask-updater")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let parsed: GitHubCommitResponse = resp.json().ok()?;
    let first_line = parsed
        .commit
        .message
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Some((parsed.sha, first_line))
}

fn fetch_git_ls_remote_main(repo: Option<&Path>, remote: &str) -> Option<(String, String)> {
    let mut cmd = Command::new("git");
    if let Some(repo_path) = repo {
        cmd.arg("-C").arg(repo_path);
    }
    let output = cmd
        .args(["ls-remote", "--heads", remote, "main"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    parse_ls_remote_sha(&stdout).map(|sha| (sha, "New commit on main".to_string()))
}

fn parse_ls_remote_sha(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn is_git_ancestor(repo: &Path, candidate_sha: &str, descendant_sha: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", candidate_sha, descendant_sha])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Updates `copitask` from the `main` branch and reinstalls the binary via Cargo.
pub fn run_update() -> Result<()> {
    let local_repo = Path::new(repo_dir());
    if local_repo.join(".git").exists() {
        println!("Updating copitask from {} (branch: main)...", local_repo.display());
        run_checked(
            Command::new("git")
                .arg("-C")
                .arg(local_repo)
                .args(["fetch", "origin", "main"]),
            "git fetch origin main",
        )?;
        run_checked(
            Command::new("git")
                .arg("-C")
                .arg(local_repo)
                .args(["checkout", "main"]),
            "git checkout main",
        )?;
        run_checked(
            Command::new("git")
                .arg("-C")
                .arg(local_repo)
                .args(["pull", "--ff-only", "origin", "main"]),
            "git pull --ff-only origin main",
        )?;
        run_checked(
            Command::new("cargo")
                .arg("install")
                .arg("--path")
                .arg(local_repo)
                .arg("--force"),
            "cargo install --path",
        )?;
        println!("copitask updated to latest main.");
        return Ok(());
    }

    println!("Updating copitask from GitHub (branch: main)...");
    let https_ok = Command::new("cargo")
        .args(["install", "--git", GITHUB_HTTPS_REPO, "--branch", "main", "--force"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if https_ok {
        println!("copitask updated to latest main.");
        return Ok(());
    }

    run_checked(
        Command::new("cargo").args([
            "install",
            "--git",
            GITHUB_SSH_REPO,
            "--branch",
            "main",
            "--force",
        ]),
        "cargo install --git (ssh)",
    )?;
    println!("copitask updated to latest main.");
    Ok(())
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to run `{label}`"))?;
    if !status.success() {
        bail!("`{label}` failed with exit status {status}");
    }
    Ok(())
}

/// Strips Linux's trailing ` (deleted)` suffix from `/proc/self/exe` after an in-place upgrade,
/// returning `copitask` (for `PATH` lookup) if the resolved path does not exist.
fn clean_exe_path(exe: std::path::PathBuf) -> std::path::PathBuf {
    let cleaned = strip_deleted_suffix(exe);
    if cleaned.exists() {
        cleaned
    } else {
        std::path::PathBuf::from("copitask")
    }
}

fn strip_deleted_suffix(exe: std::path::PathBuf) -> std::path::PathBuf {
    const SUFFIX: &[u8] = b" (deleted)";
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = exe.as_os_str().as_bytes();
        if let Some(stripped) = bytes.strip_suffix(SUFFIX) {
            return std::path::PathBuf::from(std::ffi::OsStr::from_bytes(stripped));
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(s) = exe.to_str()
            && let Some(stripped) = s.strip_suffix(" (deleted)")
        {
            return std::path::PathBuf::from(stripped);
        }
    }
    exe
}

/// Returns the current executable path with any trailing ` (deleted)` suffix cleaned up,
/// falling back to `"copitask"` on `PATH` when the binary path does not exist.
pub fn current_exe_path() -> std::path::PathBuf {
    match std::env::current_exe() {
        Ok(exe) => clean_exe_path(exe),
        Err(_) => std::path::PathBuf::from("copitask"),
    }
}

/// Replaces the current process with the freshly installed `copitask` binary.
pub fn restart_after_update(original_args: &[String]) -> Result<()> {
    let exe = current_exe_path();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let err = Command::new(&exe).args(original_args).exec();
        Err(anyhow::anyhow!("failed to restart {}: {err}", exe.display()))
    }
    #[cfg(not(unix))]
    {
        Command::new(&exe).args(original_args).spawn()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ls_remote_output_and_short_sha() {
        let raw = "abc1234567890def\trefs/heads/main\n";
        let sha = parse_ls_remote_sha(raw).unwrap();
        assert_eq!(sha, "abc1234567890def");
        assert_eq!(short_sha(&sha), "abc1234");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(parse_ls_remote_sha(""), None);
    }

    #[test]
    fn decodes_github_commit_payload() {
        let payload = r#"{
            "sha": "9f8e7d6c5b4a3210",
            "commit": {
                "message": "Add popup updater\n\nDetailed body"
            }
        }"#;
        let parsed: GitHubCommitResponse = serde_json::from_str(payload).unwrap();
        assert_eq!(parsed.sha, "9f8e7d6c5b4a3210");
        assert_eq!(
            parsed.commit.message.lines().next().unwrap(),
            "Add popup updater"
        );
    }

    #[test]
    fn checks_remote_ancestry_against_build_commit_not_head() {
        let dir = std::env::temp_dir().join(format!(
            "copitask_update_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init"]).status.success());
        assert!(git(&["config", "user.email", "test@example.com"]).status.success());
        assert!(git(&["config", "user.name", "Test"]).status.success());

        std::fs::write(dir.join("a.txt"), "one").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-m", "c1"]).status.success());
        let c1 = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();

        std::fs::write(dir.join("a.txt"), "two").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-m", "c2"]).status.success());
        let c2 = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();

        // When binary was built at c1 and remote is at c2 (even though local HEAD is already c2),
        // c2 is NOT an ancestor of c1 -> update should still be reported.
        assert!(!is_git_ancestor(&dir, &c2, &c1));
        // When binary is ahead at c2 and remote is at c1 -> c1 IS an ancestor of c2 (suppress popup).
        assert!(is_git_ancestor(&dir, &c1, &c2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleans_deleted_suffix_from_current_exe_path() {
        let dir = std::env::temp_dir().join(format!(
            "copitask_deleted_exe_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake_bin = dir.join("copitask");
        std::fs::write(&fake_bin, b"").unwrap();

        let deleted_path = std::path::PathBuf::from(format!("{} (deleted)", fake_bin.display()));
        assert_eq!(strip_deleted_suffix(deleted_path.clone()), fake_bin);
        assert_eq!(clean_exe_path(deleted_path), fake_bin);
        assert_eq!(clean_exe_path(fake_bin.clone()), fake_bin);

        let missing = dir.join("missing (deleted)");
        assert_eq!(
            clean_exe_path(missing),
            std::path::PathBuf::from("copitask")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
