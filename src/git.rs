use crate::state::normalize_worktree_name;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct GitWorktreeContext {
    pub repo: String,
    pub worktree: String,
    pub toplevel: PathBuf,
}

/// Auto-detect `(repo, worktree)` from any directory inside a git repository or linked git worktree.
/// Handles `.worktrees/*`, `.claude/worktrees/*`, `.diri-odin/worktrees/*`, and sibling worktrees
/// by resolving `--git-common-dir` for the canonical repo name and current branch (or folder name
/// on detached HEAD) for the worktree slug.
pub fn detect_git_context(cwd: &Path) -> Option<GitWorktreeContext> {
    let toplevel_str = git_output(cwd, &["rev-parse", "--show-toplevel"])?;
    let toplevel = PathBuf::from(toplevel_str.trim());

    let common_raw = git_output(cwd, &["rev-parse", "--git-common-dir"])?;
    let common_path = {
        let p = PathBuf::from(common_raw.trim());
        let abs = if p.is_absolute() { p } else { cwd.join(p) };
        abs.canonicalize().unwrap_or(abs)
    };

    // If `--git-common-dir` ends with `.git`, its parent directory is the main repo folder.
    let repo_dir = if common_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
        common_path.parent().unwrap_or(&toplevel)
    } else {
        // Bare repo case (e.g. `anara.git`)
        common_path.as_path()
    };
    let repo_raw = repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("app")
        .trim_end_matches(".git");
    let repo = normalize_worktree_name(repo_raw);

    // Prefer branch name, falling back to worktree directory name on detached HEAD.
    let branch_or_dir = git_output(cwd, &["symbolic-ref", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            toplevel
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("main")
                .to_string()
        });

    let worktree = normalize_worktree_name(&branch_or_dir);
    if repo.is_empty() || worktree.is_empty() {
        return None;
    }

    Some(GitWorktreeContext {
        repo,
        worktree,
        toplevel,
    })
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_this_repo() {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let ctx = detect_git_context(&manifest).expect("should detect wt-host git repo");
        assert_eq!(ctx.repo, "wt-host");
        assert!(!ctx.worktree.is_empty());
        assert!(ctx.worktree.len() <= 63);
    }
}
