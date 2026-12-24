use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct BuildGitInfo {
    commit: String,
    commit_timestamp: Option<i64>,
    dirty: bool,
}

fn main() {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    emit_rerun_if_exists(&manifest_dir.join("build.rs"));
    emit_rerun_if_exists(&manifest_dir.join("Cargo.toml"));

    // Check Cargo's `git/checkouts/<repo>/<rev>` layout first so `cargo install --git`
    // builds skip `rerun-if-changed` watches and always mark the checkout clean.
    let info = detect_cargo_git_checkout_info(&manifest_dir)
        .or_else(|| detect_git_repo_info(&manifest_dir));

    println!(
        "cargo:rustc-env=CONTRA_BUILD_COMMIT={}",
        info.as_ref().map(|i| i.commit.as_str()).unwrap_or("")
    );
    println!(
        "cargo:rustc-env=CONTRA_BUILD_COMMIT_TIMESTAMP={}",
        info.as_ref()
            .and_then(|i| i.commit_timestamp)
            .map(|ts| ts.to_string())
            .unwrap_or_default()
    );
    println!(
        "cargo:rustc-env=CONTRA_BUILD_DIRTY={}",
        if info.as_ref().is_some_and(|i| i.dirty) {
            "1"
        } else {
            "0"
        }
    );
}

fn emit_rerun_if_exists(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("LANGUAGE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_PREFIX");
    cmd
}

fn run_git_stdout(manifest_dir: &Path, args: &[&str]) -> Option<String> {
    let output = git_cmd()
        .arg("-C")
        .arg(manifest_dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn normalize_hex_commit(raw: &str, min_len: usize, max_len: usize) -> Option<String> {
    let trimmed = raw.trim();
    if (min_len..=max_len).contains(&trimmed.len())
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn parse_commit_and_timestamp(raw: &str) -> Option<(String, Option<i64>)> {
    let mut lines = raw.lines();
    let sha = normalize_hex_commit(lines.next()?, 40, 64)?;
    let timestamp = lines.next().and_then(|s| s.trim().parse::<i64>().ok());
    Some((sha, timestamp))
}

fn resolve_git_path(manifest_dir: &Path, rel_or_abs: &str) -> PathBuf {
    let p = PathBuf::from(rel_or_abs);
    if p.is_absolute() {
        p
    } else {
        manifest_dir.join(p)
    }
}

fn emit_rerun_for_git_metadata(manifest_dir: &Path) {
    if let Some(head_rel) = run_git_stdout(manifest_dir, &["rev-parse", "--git-path", "HEAD"]) {
        let head_path = resolve_git_path(manifest_dir, &head_rel);
        emit_rerun_if_exists(&head_path);
        if let Ok(head_contents) = fs::read_to_string(&head_path) {
            if let Some(ref_name) = head_contents.trim().strip_prefix("ref:") {
                let ref_name = ref_name.trim();
                if !ref_name.is_empty() {
                    if let Some(ref_rel) =
                        run_git_stdout(manifest_dir, &["rev-parse", "--git-path", ref_name])
                    {
                        let ref_path = resolve_git_path(manifest_dir, &ref_rel);
                        if ref_path.exists() {
                            emit_rerun_if_exists(&ref_path);
                        } else {
                            // When a branch currently lives only in `packed-refs`
                            // (including hierarchical names whose pruned parent
                            // dir does not exist yet), watch the nearest existing
                            // ancestor directory so the first materialized loose
                            // ref triggers a rebuild.
                            for ancestor in ref_path.ancestors().skip(1) {
                                if ancestor.exists() {
                                    emit_rerun_if_exists(ancestor);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for meta in ["packed-refs", "index", "logs/HEAD", "reftable"] {
        if let Some(rel) = run_git_stdout(manifest_dir, &["rev-parse", "--git-path", meta]) {
            emit_rerun_if_exists(&resolve_git_path(manifest_dir, &rel));
        }
    }

    // Watch tracked source, embedded assets, and top-level files so dirty status
    // updates when tracked files are edited without staging.
    for watched in [
        "src",
        "assets",
        "docs",
        "screenshots",
        "Cargo.lock",
        "README.md",
        "01-install.sh",
        "02-start.sh",
        "LICENSE",
        ".gitignore",
    ] {
        emit_rerun_if_exists(&manifest_dir.join(watched));
    }
}

fn detect_git_repo_info(manifest_dir: &Path) -> Option<BuildGitInfo> {
    // Require the package root itself to own a `.git` directory or worktree
    // gitfile so builds unpacked inside an unrelated enclosing repo do not
    // inherit that parent repo's commit hash.
    if !manifest_dir.join(".git").exists() {
        return None;
    }

    // Register Git and workspace watches before querying HEAD so repositories
    // with an unborn HEAD still rebuild after their first commit.
    emit_rerun_for_git_metadata(manifest_dir);

    let (head_sha, commit_timestamp) = run_git_stdout(
        manifest_dir,
        &[
            "log",
            "-1",
            "--no-patch",
            "--no-show-signature",
            "--format=%H%n%ct",
            "HEAD",
        ],
    )
    .and_then(|s| parse_commit_and_timestamp(&s))?;

    let dirty = git_cmd()
        .arg("-C")
        .arg(manifest_dir)
        .args([
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ])
        .output()
        .ok()
        .is_some_and(|out| out.status.success() && !out.stdout.is_empty());

    Some(BuildGitInfo {
        commit: head_sha,
        commit_timestamp,
        dirty,
    })
}

/// Detects the commit hash and committer timestamp when built via
/// `cargo install --git <url>`, where Cargo checks out the source into
/// `<CARGO_HOME>/git/checkouts/<repo>-<hash>/<rev>/` and keeps the bare
/// repository under `<CARGO_HOME>/git/db/<repo>-<hash>/`.
fn detect_cargo_git_checkout_info(manifest_dir: &Path) -> Option<BuildGitInfo> {
    let rev_name = manifest_dir.file_name()?.to_str()?;
    let short_rev = normalize_hex_commit(rev_name, 7, 64)?;
    let repo_dir = manifest_dir.parent()?;
    let repo_name = repo_dir.file_name()?;
    let checkouts_dir = repo_dir.parent()?;
    if checkouts_dir.file_name()?.to_str()? != "checkouts" {
        return None;
    }
    let git_dir = checkouts_dir.parent()?;
    if git_dir.file_name()?.to_str()? != "git" {
        return None;
    }

    // Prefer the checkout's own `.git` metadata when present so HEAD resolves
    // unambiguously without risking a 7-char prefix collision in `git/db`.
    if manifest_dir.join(".git").exists() {
        if let Some((full, commit_timestamp)) = run_git_stdout(
            manifest_dir,
            &[
                "log",
                "-1",
                "--no-patch",
                "--no-show-signature",
                "--format=%H%n%ct",
                "HEAD",
            ],
        )
        .and_then(|s| parse_commit_and_timestamp(&s))
        {
            return Some(BuildGitInfo {
                commit: full,
                commit_timestamp,
                dirty: false,
            });
        }
    }

    let db_dir = git_dir.join("db").join(repo_name);
    if db_dir.is_dir() {
        let rev_spec = format!("{short_rev}^{{commit}}");
        if let Ok(output) = git_cmd()
            .arg("--git-dir")
            .arg(&db_dir)
            .args([
                "log",
                "-1",
                "--no-patch",
                "--no-show-signature",
                "--format=%H%n%ct",
                &rev_spec,
            ])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    if let Some((full, commit_timestamp)) = parse_commit_and_timestamp(&text) {
                        return Some(BuildGitInfo {
                            commit: full,
                            commit_timestamp,
                            dirty: false,
                        });
                    }
                }
            }
        }
    }

    Some(BuildGitInfo {
        commit: short_rev,
        commit_timestamp: None,
        dirty: false,
    })
}
