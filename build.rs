use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    emit_rerun_if_exists(&manifest_dir.join("build.rs"));
    emit_rerun_if_exists(&manifest_dir.join("Cargo.toml"));

    // Prefer Cargo's `git/checkouts/<repo>/<rev>` layout before probing `git`
    // so an unrelated enclosing repository above `CARGO_HOME` cannot hijack
    // commit detection during `cargo install --git`.
    let (commit, dirty) = detect_cargo_git_checkout_info(&manifest_dir)
        .map(|sha| (sha, false))
        .or_else(|| detect_git_repo_info(&manifest_dir))
        .map(|(sha, dirty)| (Some(sha), dirty))
        .unwrap_or((None, false));

    println!(
        "cargo:rustc-env=CONTRA_BUILD_COMMIT={}",
        commit.as_deref().unwrap_or("")
    );
    println!(
        "cargo:rustc-env=CONTRA_BUILD_DIRTY={}",
        if dirty { "1" } else { "0" }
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

fn resolve_git_path(manifest_dir: &Path, rel_or_abs: &str) -> PathBuf {
    let p = PathBuf::from(rel_or_abs);
    if p.is_absolute() {
        p
    } else {
        manifest_dir.join(p)
    }
}

fn detect_git_repo_info(manifest_dir: &Path) -> Option<(String, bool)> {
    // Require the package root itself to own a `.git` directory or worktree
    // gitfile so builds unpacked inside an unrelated enclosing repo do not
    // inherit that parent repo's commit hash.
    if !manifest_dir.join(".git").exists() {
        return None;
    }

    let head_sha = run_git_stdout(manifest_dir, &["rev-parse", "--verify", "HEAD"])
        .and_then(|s| normalize_hex_commit(&s, 40, 64))?;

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
                        } else if let Some(parent) = ref_path.parent() {
                            // When a branch currently lives only in `packed-refs`,
                            // watching its loose-ref parent directory catches the
                            // first commit/amend/reset that materializes the file.
                            emit_rerun_if_exists(parent);
                        }
                    }
                }
            }
        }
    }

    for meta in ["packed-refs", "index", "logs/HEAD"] {
        if let Some(rel) = run_git_stdout(manifest_dir, &["rev-parse", "--git-path", meta]) {
            emit_rerun_if_exists(&resolve_git_path(manifest_dir, &rel));
        }
    }
    // Watch `src` so dirty status updates when tracked source files are edited
    // without staging.
    emit_rerun_if_exists(&manifest_dir.join("src"));

    let dirty = git_cmd()
        .arg("-C")
        .arg(manifest_dir)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .is_some_and(|out| out.status.success() && !out.stdout.is_empty());

    Some((head_sha, dirty))
}

/// Detects the commit hash when built via `cargo install --git <url>`, where
/// Cargo extracts source into `<CARGO_HOME>/git/checkouts/<repo>-<hash>/<rev>/`
/// without a `.git` directory and keeps the bare repository under
/// `<CARGO_HOME>/git/db/<repo>-<hash>/`.
fn detect_cargo_git_checkout_info(manifest_dir: &Path) -> Option<String> {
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

    let db_dir = git_dir.join("db").join(repo_name);
    if db_dir.is_dir() {
        let rev_spec = format!("{short_rev}^{{commit}}");
        if let Ok(output) = git_cmd()
            .arg("--git-dir")
            .arg(&db_dir)
            .args(["rev-parse", "--verify", &rev_spec])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    if let Some(full) = normalize_hex_commit(&text, 40, 64) {
                        return Some(full);
                    }
                }
            }
        }
    }

    Some(short_rev)
}
