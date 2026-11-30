//! Git helpers used by the pool services.
//!
//! Extracted verbatim (minus the Tauri `ToolContext` cancellation knob)
//! from the desktop-side `pool_org` tool. The service layer owns the
//! cancellation token; callers pass an `Option<Arc<AtomicBool>>` that
//! ticks every 100 ms while the subprocess runs.

use crate::proc::{std_command, tokio_command};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::time::Duration;

/// Keep non-ASCII paths unescaped in line-based output.
const UNQUOTED_PATHS: [&str; 2] = ["-c", "core.quotepath=false"];

fn tokio_git_command() -> tokio::process::Command {
    let mut cmd = tokio_command("git");
    cmd.args(UNQUOTED_PATHS);
    cmd
}

fn std_git_command() -> std::process::Command {
    let mut cmd = std_command("git");
    cmd.args(UNQUOTED_PATHS);
    cmd
}

/// Run `git <args>` inside `dir` with an async cancellation check.
///
/// Returns the raw `Output` so callers can decide how to present
/// stdout/stderr back to the user.
pub async fn run_git(
    dir: &Path,
    args: &[&str],
    cancel: Option<Arc<AtomicBool>>,
) -> anyhow::Result<Output> {
    if let Some(flag) = cancel.as_ref() {
        if flag.load(Ordering::Relaxed) {
            anyhow::bail!("Operation cancelled by user");
        }
    }

    let mut cmd = tokio_git_command();
    cmd.args(args).current_dir(dir).kill_on_drop(true);

    let cancel_flag = cancel.clone();
    let output = tokio::select! {
        biased;
        _ = async move {
            while cancel_flag
                .as_ref()
                .map(|f| !f.load(Ordering::Relaxed))
                .unwrap_or(true)
            {
                if cancel_flag.is_none() {
                    // No cancel knob wired — this arm should never fire.
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } => {
            anyhow::bail!("Operation cancelled by user");
        }
        result = cmd.output() => result?,
    };

    Ok(output)
}

/// Outcome of [`ensure_git_repo`]: tells the service layer whether it
/// had to create a new repo (so it can mention that in the user-facing
/// summary) or whether the directory was already a repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitInitOutcome {
    /// The directory was not a project directory before (created).
    Initialised,
    /// `.git` was already present — nothing changed.
    AlreadyInitialised,
}

/// Make sure `dir` exists and is a git repository. Creates `.gitignore`
/// (containing `.koi-worktrees/`) and an empty initial commit if the
/// repo is freshly created.
///
/// Returns an error if `dir` cannot be created, if `git init` fails,
/// or if the operation is cancelled.
pub async fn ensure_git_repo(
    dir: &Path,
    cancel: Option<Arc<AtomicBool>>,
) -> anyhow::Result<GitInitOutcome> {
    std::fs::create_dir_all(dir)?;

    if dir.join(".git").exists() {
        return Ok(GitInitOutcome::AlreadyInitialised);
    }

    let init = run_git(dir, &["init"], cancel.clone()).await?;
    if !init.status.success() {
        let stderr = String::from_utf8_lossy(&init.stderr);
        anyhow::bail!("git init failed: {}", stderr);
    }

    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        std::fs::write(&gitignore, ".koi-worktrees/\n")?;
    }
    // These two calls are best-effort: even if the user has no git
    // identity configured the pool can still proceed; the service
    // layer only reports the initial `git init` success.
    let _ = run_git(dir, &["add", ".gitignore"], cancel.clone()).await;
    let _ = run_git(
        dir,
        &["commit", "-m", "Initial commit", "--allow-empty"],
        cancel,
    )
    .await;
    Ok(GitInitOutcome::Initialised)
}

/// Per-branch merge result for [`merge_koi_branches`].
#[derive(Debug, Clone)]
pub struct MergeBranchResult {
    pub branch: String,
    pub outcome: MergeOutcome,
}

#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Merged,
    Conflict { message: String },
    Error { message: String },
}

/// Branch name for a Koi todo worktree: `koi/<safe-name>-<short-id>`.
pub fn koi_branch_name(koi_name: &str, todo_id: &str) -> String {
    let short_id: String = todo_id.chars().take(8).collect();
    let safe_name: String = koi_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("koi/{}-{}", safe_name, short_id)
}

/// Walk `koi/*` branches and merge into `main` (or `master`).
/// When `only_branch` is set, merge that branch only (incremental integration).
pub async fn merge_koi_branches(
    dir: &Path,
    cancel: Option<Arc<AtomicBool>>,
    only_branch: Option<&str>,
) -> anyhow::Result<Vec<MergeBranchResult>> {
    let mut branches = list_koi_branches(dir, cancel.clone()).await?;
    if let Some(want) = only_branch.map(str::trim).filter(|s| !s.is_empty()) {
        branches.retain(|b| b == want);
        if branches.is_empty() {
            anyhow::bail!("Branch '{}' not found among koi/* branches", want);
        }
    }
    if branches.is_empty() {
        return Ok(Vec::new());
    }

    // D3.2: never merge on an unknown branch. If both main and master
    // checkouts fail (dirty tree / neither exists), abort instead of
    // silently merging into whatever HEAD happens to be — that produced
    // false-positive `Merged` outcomes.
    let checkout_main = run_git(dir, &["checkout", "main"], cancel.clone()).await;
    let cancelled = cancel
        .as_ref()
        .map(|f| f.load(Ordering::Relaxed))
        .unwrap_or(false);
    if cancelled {
        anyhow::bail!("Operation cancelled by user");
    }
    if checkout_main.is_err() {
        let checkout_master = run_git(dir, &["checkout", "master"], cancel.clone()).await;
        if checkout_master.is_err() {
            anyhow::bail!(
                "Cannot checkout main or master before merging (dirty working tree or missing base branch); aborting to avoid merging into an unknown branch"
            );
        }
    }

    let mut results = Vec::new();
    for branch in branches {
        if cancel
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            anyhow::bail!("Operation cancelled by user");
        }
        let merge_msg = format!("Merge {}", branch);
        let merge = run_git(
            dir,
            &["merge", "--no-ff", &branch, "-m", &merge_msg],
            cancel.clone(),
        )
        .await;
        let outcome = match merge {
            Ok(o) if o.status.success() => MergeOutcome::Merged,
            Ok(o) => {
                let _ = run_git(dir, &["merge", "--abort"], cancel.clone()).await;
                MergeOutcome::Conflict {
                    message: String::from_utf8_lossy(&o.stderr).trim().to_string(),
                }
            }
            Err(e) => {
                if e.to_string().contains("Operation cancelled by user") {
                    anyhow::bail!("Operation cancelled by user");
                }
                MergeOutcome::Error {
                    message: e.to_string(),
                }
            }
        };
        results.push(MergeBranchResult { branch, outcome });
    }
    Ok(results)
}

/// Create a short-lived git worktree for a Koi to work inside. The
/// worktree lives under `<project_dir>/../.koi-worktrees/<safe-name>-<short-id>`
/// and is placed on a fresh `koi/<safe-name>-<short-id>` branch.
///
/// Returns `None` when `project_dir` is not a git repository or when
/// the `git worktree add` command fails for any reason (the coordinator
/// silently falls back to running inside the main `project_dir` in that
/// case — matching the old `KoiRuntime::setup_worktree` behaviour).
pub fn setup_worktree(
    project_dir: &Path,
    koi_name: &str,
    todo_id: &str,
) -> Option<std::path::PathBuf> {
    if !project_dir.join(".git").exists() {
        return None;
    }
    let branch_name = koi_branch_name(koi_name, todo_id);
    let short_id: String = todo_id.chars().take(8).collect();
    let safe_name: String = koi_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let wt_dir = project_dir
        .parent()
        .unwrap_or(project_dir)
        .join(".koi-worktrees")
        .join(format!("{}-{}", safe_name, short_id));

    let mut cmd = std_git_command();
    let output = cmd
        .args([
            "worktree",
            "add",
            &wt_dir.to_string_lossy(),
            "-b",
            &branch_name,
        ])
        .current_dir(project_dir)
        .output();

    match output {
        Ok(o) if o.status.success() => {
            tracing::info!(target: "pool::git", "worktree created at {} (branch {branch_name})", wt_dir.display());
            Some(wt_dir)
        }
        Ok(o) => {
            tracing::warn!(
                target: "pool::git",
                "failed to create worktree: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            None
        }
        Err(e) => {
            tracing::warn!(target: "pool::git", "git worktree command failed: {e}");
            None
        }
    }
}

/// Commit any pending changes inside the worktree and then remove it.
/// Always a best-effort operation — failures are logged at `warn!`
/// because losing a worktree is recoverable from the user's side.
pub fn cleanup_worktree(worktree_path: &Path, koi_name: &str, task: &str) {
    if !worktree_path.exists() {
        return;
    }

    // A linked worktree carries a `.git` *file* pointing back at the owning
    // repository. Anything else — a main working tree (`.git` is a
    // directory) or a plain non-repo fallback dir — must never be
    // auto-committed or removed here: the coordinator falls back to the
    // pool's project directory when worktree setup fails, and treating that
    // as a worktree would commit the user's uncommitted changes and try to
    // `worktree remove` the main repository.
    let git_link = worktree_path.join(".git");
    if !git_link.is_file() {
        tracing::warn!(
            target: "pool::git",
            path = %worktree_path.display(),
            "cleanup_worktree skipped: not a linked worktree (.git {})",
            if git_link.is_dir() {
                "is a directory (main working tree)"
            } else {
                "does not exist (not a git repository)"
            }
        );
        return;
    }

    let task_preview: String = if task.chars().count() > 72 {
        task.chars().take(72).collect()
    } else {
        task.to_string()
    };
    let commit_msg = format!("koi/{}: {}", koi_name, task_preview);

    let mut add = std_git_command();
    let _ = add.args(["add", "-A"]).current_dir(worktree_path).output();
    let mut commit = std_git_command();
    let _ = commit
        .args(["commit", "-m", &commit_msg, "--allow-empty"])
        .current_dir(worktree_path)
        .output();

    // `git worktree remove` needs a repository context. The usual layout
    // (`<project>/../.koi-worktrees/<name>`) has a NON-repo parent, so running
    // it from there always failed with `fatal: not a git repository` and
    // stale worktrees piled up. Resolve the owning repository from the
    // worktree's `.git` file instead and run the removal from there.
    let parent = worktree_path.parent().unwrap_or(worktree_path);
    let remove_cwd = worktree_owner_repo(worktree_path).unwrap_or_else(|| parent.to_path_buf());
    let mut remove = std_git_command();
    let output = remove
        .args([
            "worktree",
            "remove",
            &worktree_path.to_string_lossy(),
            "--force",
        ])
        .current_dir(&remove_cwd)
        .output();
    match output {
        Ok(o) if o.status.success() => {
            tracing::info!(target: "pool::git", "worktree removed: {}", worktree_path.display());
        }
        Ok(o) => {
            tracing::warn!(
                target: "pool::git",
                "failed to remove worktree {}: {}",
                worktree_path.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Err(e) => {
            tracing::warn!(target: "pool::git", "git worktree remove command failed: {e}");
        }
    }
}

/// Resolve the main repository that owns a linked worktree by parsing its
/// `.git` file (`gitdir: <main>/.git/worktrees/<name>`). Returns `None` when
/// the path is not a linked worktree (caller falls back to the parent dir).
fn worktree_owner_repo(worktree_path: &Path) -> Option<PathBuf> {
    let gitfile = std::fs::read_to_string(worktree_path.join(".git")).ok()?;
    let gitdir = gitfile.trim().strip_prefix("gitdir:")?.trim();
    let gitdir = Path::new(gitdir);
    // <main>/.git/worktrees/<name> → <main>
    let worktrees_dir = gitdir.parent()?; // <main>/.git/worktrees
    let git_dir = worktrees_dir.parent()?; // <main>/.git
    let repo = git_dir.parent()?; // <main>
    Some(repo.to_path_buf())
}

async fn list_koi_branches(
    dir: &Path,
    cancel: Option<Arc<AtomicBool>>,
) -> anyhow::Result<Vec<String>> {
    let out = run_git(dir, &["branch", "--list", "koi/*"], cancel).await?;
    if !out.status.success() {
        anyhow::bail!(
            "Failed to list git branches: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(normalize_branch_list_line)
        .filter(|l| !l.is_empty())
        .collect())
}

fn normalize_branch_list_line(line: &str) -> String {
    line.trim()
        .trim_start_matches("* ")
        .trim_start_matches("+ ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{cleanup_worktree, normalize_branch_list_line};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git")
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("piscis-wt-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_init_commit(dir: &Path) {
        assert!(run(dir, &["init"]).status.success(), "git init");
        assert!(run(dir, &["config", "user.email", "test@piscis.local"])
            .status
            .success());
        assert!(run(dir, &["config", "user.name", "piscis-test"])
            .status
            .success());
        std::fs::write(dir.join("tracked.txt"), "v1").unwrap();
        assert!(run(dir, &["add", "-A"]).status.success());
        assert!(run(dir, &["commit", "-m", "init"]).status.success());
    }

    fn head_count(dir: &Path) -> String {
        String::from_utf8(run(dir, &["rev-list", "--count", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn normalizes_current_and_linked_worktree_branch_markers() {
        assert_eq!(
            normalize_branch_list_line("+ koi/Coder-12345678"),
            "koi/Coder-12345678"
        );
        assert_eq!(
            normalize_branch_list_line("* koi/Reviewer-12345678"),
            "koi/Reviewer-12345678"
        );
        assert_eq!(
            normalize_branch_list_line("  koi/Architect-12345678"),
            "koi/Architect-12345678"
        );
    }

    /// Regression (engine root cause behind the test1 "three-branch" blockage):
    /// when worktree setup fails the coordinator falls back to the pool's
    /// project directory — cleanup must NEVER auto-commit the user's dirty
    /// main working tree or try to remove it.
    #[test]
    fn cleanup_worktree_never_touches_main_working_tree() {
        let main = scratch_dir("main-tree");
        git_init_commit(&main);
        std::fs::write(main.join("tracked.txt"), "user-uncommitted").unwrap();
        let commits_before = head_count(&main);

        cleanup_worktree(&main, "AI工程师", "some task");

        assert!(main.exists(), "main working tree must survive cleanup");
        assert_eq!(
            head_count(&main),
            commits_before,
            "cleanup must not auto-commit the main working tree"
        );
        assert_eq!(
            std::fs::read_to_string(main.join("tracked.txt")).unwrap(),
            "user-uncommitted",
            "cleanup must not touch uncommitted user changes"
        );
        let _ = std::fs::remove_dir_all(&main);
    }

    /// A plain non-repo fallback dir (the historical "no .git yet" case that
    /// produced `fatal: not a git repository` at the worktree-remove step)
    /// must be a silent no-op.
    #[test]
    fn cleanup_worktree_is_noop_on_non_repo_dir() {
        let dir = scratch_dir("non-repo");
        std::fs::write(dir.join("plain.txt"), "data").unwrap();

        cleanup_worktree(&dir, "AI工程师", "some task");

        assert!(dir.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("plain.txt")).unwrap(),
            "data"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The happy path: a real linked worktree gets committed + removed while
    /// the owning repository and the koi branch stay intact.
    #[test]
    fn cleanup_worktree_removes_linked_worktree_only() {
        let base = scratch_dir("linked");
        let main = base.join("main-repo");
        std::fs::create_dir_all(&main).unwrap();
        git_init_commit(&main);
        let wt = base.join("wt");
        assert!(
            run(
                &main,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "koi/test-branch",
                    wt.to_str().unwrap()
                ]
            )
            .status
            .success(),
            "git worktree add"
        );
        std::fs::write(wt.join("wt.txt"), "work").unwrap();

        cleanup_worktree(&wt, "AI工程师", "some task");

        assert!(!wt.exists(), "linked worktree must be removed");
        assert!(main.exists(), "main repo must survive");
        assert_eq!(head_count(&main), "1", "main history untouched");
        assert!(
            run(&main, &["rev-parse", "--verify", "koi/test-branch"])
                .status
                .success(),
            "the koi branch survives worktree removal"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
