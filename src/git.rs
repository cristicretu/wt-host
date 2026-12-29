use crate::state::normalize_worktree_name;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktreeContext {
    pub repo: String,
    pub worktree: String,
    pub toplevel: PathBuf,
}

/// Auto-detect `(repo, worktree, toplevel)` from any directory inside a git repo or linked worktree.
/// Fast path reads `.git` / `commondir` / `HEAD` directly in pure Rust (~20 µs, zero subprocesses),
/// falling back to the `git` CLI only for exotic layouts (e.g. GIT_DIR overrides or reftables).
pub fn detect_git_context(cwd: &Path) -> Option<GitWorktreeContext> {
    if std::env::var_os("GIT_DIR").is_none() {
        if let Some(ctx) = detect_git_context_fast(cwd) {
            return Some(ctx);
        }
    }
    detect_git_context_cli(cwd)
}

/// Pure-Rust zero-subprocess git worktree detector.
pub fn detect_git_context_fast(cwd: &Path) -> Option<GitWorktreeContext> {
    let mut cur = cwd.canonicalize().ok()?;
    let (toplevel, dot_git) = loop {
        let candidate = cur.join(".git");
        if let Ok(meta) = fs::metadata(&candidate) {
            break (cur, (candidate, meta.is_dir()));
        }
        if !cur.pop() {
            return None;
        }
    };

    let (git_path, is_dir) = dot_git;
    let (git_dir, common_dir) = if is_dir {
        (git_path.clone(), git_path)
    } else {
        // Linked worktree: `.git` is a text file containing `gitdir: <path>`
        let raw = fs::read_to_string(&git_path).ok()?;
        let line = raw.lines().next()?.trim();
        let target = line.strip_prefix("gitdir:")?.trim();
        let gd = {
            let p = PathBuf::from(target);
            if p.is_absolute() {
                clean_lexical_path(&p)
            } else {
                clean_lexical_path(&toplevel.join(p))
            }
        };

        let commondir_file = gd.join("commondir");
        let cd = if let Ok(cd_raw) = fs::read_to_string(&commondir_file) {
            let rel = cd_raw.trim();
            if rel.is_empty() {
                gd.clone()
            } else {
                let p = PathBuf::from(rel);
                if p.is_absolute() {
                    clean_lexical_path(&p)
                } else {
                    clean_lexical_path(&gd.join(p))
                }
            }
        } else {
            gd.clone()
        };
        (gd, cd)
    };

    let repo_dir = if common_dir.file_name().and_then(|s| s.to_str()) == Some(".git") {
        common_dir.parent().unwrap_or(&toplevel)
    } else {
        common_dir.as_path()
    };
    let repo_raw = repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("app")
        .trim_end_matches(".git");
    let repo = normalize_worktree_name(repo_raw);

    let head_raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head_raw.trim();
    let branch_or_dir = if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        branch.trim().to_string()
    } else if let Some(other_ref) = head.strip_prefix("ref: ") {
        // Non-heads symbolic ref (rare) — fall back to short ref or CLI
        other_ref
            .rsplit('/')
            .next()
            .unwrap_or("main")
            .trim()
            .to_string()
    } else {
        // Detached HEAD (raw commit SHA) -> worktree folder basename
        toplevel
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string()
    };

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

/// Reference `git` CLI implementation (fallback + differential test oracle).
pub fn detect_git_context_cli(cwd: &Path) -> Option<GitWorktreeContext> {
    let toplevel_str = git_output(cwd, &["rev-parse", "--show-toplevel"])?;
    let toplevel_raw = PathBuf::from(toplevel_str.trim());
    let toplevel = toplevel_raw.canonicalize().unwrap_or(toplevel_raw);

    let common_raw = git_output(cwd, &["rev-parse", "--git-common-dir"])?;
    let common_path = {
        let p = PathBuf::from(common_raw.trim());
        let abs = if p.is_absolute() { p } else { cwd.join(p) };
        abs.canonicalize().unwrap_or(abs)
    };

    let repo_dir = if common_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
        common_path.parent().unwrap_or(&toplevel)
    } else {
        common_path.as_path()
    };
    let repo_raw = repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("app")
        .trim_end_matches(".git");
    let repo = normalize_worktree_name(repo_raw);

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

fn clean_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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
    fn fast_git_matches_cli_on_this_repo_and_subdirs() {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for dir in [manifest.clone(), manifest.join("src"), manifest.join("tests/scripts")] {
            let fast = detect_git_context_fast(&dir).expect("fast git detect");
            let cli = detect_git_context_cli(&dir).expect("cli git detect");
            assert_eq!(fast, cli, "parity mismatch in {}", dir.display());
            assert_eq!(fast.repo, "wt-host");
            assert!(fast.worktree.len() <= 63);
        }
    }

    #[test]
    fn fast_git_matches_cli_on_linked_and_detached_worktrees() {
        let base = std::env::temp_dir().join(format!("wt-host-git-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let main_dir = base.join("sample-app");
        fs::create_dir_all(main_dir.join("apps/web")).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git cmd");
            assert!(
                status.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        };

        run_git(&main_dir, &["init", "-b", "main"]);
        fs::write(main_dir.join("apps/web/index.ts"), "export {};\n").unwrap();
        run_git(&main_dir, &["add", "."]);
        run_git(&main_dir, &["commit", "-m", "init"]);

        let linked_branch = base.join("wt-feat-auth");
        run_git(
            &main_dir,
            &["worktree", "add", "-b", "feat/auth-flow", &linked_branch.to_string_lossy()],
        );

        let detached_wt = base.join("wt-detached-qa");
        run_git(
            &main_dir,
            &["worktree", "add", "--detach", &detached_wt.to_string_lossy()],
        );

        for dir in [
            main_dir.clone(),
            main_dir.join("apps/web"),
            linked_branch.clone(),
            linked_branch.join("apps/web"),
            detached_wt.clone(),
        ] {
            let fast = detect_git_context_fast(&dir).expect("fast detect");
            let cli = detect_git_context_cli(&dir).expect("cli detect");
            assert_eq!(fast, cli, "parity mismatch on {}", dir.display());
            assert_eq!(fast.repo, "sample-app");
        }

        assert_eq!(
            detect_git_context_fast(&linked_branch).unwrap().worktree,
            "feat-auth-flow"
        );
        assert_eq!(
            detect_git_context_fast(&detached_wt).unwrap().worktree,
            "wt-detached-qa"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
