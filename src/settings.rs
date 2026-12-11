use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::diff_engine::{DiffAlgorithmChoice, DiffOptions};
use crate::dir_diff::{DirCompareOptions, DirFilter};
use crate::text_buf::write_file_atomic;

pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1360.0, 860.0];
pub const MIN_WINDOW_SIZE: [f32; 2] = [640.0, 400.0];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub dark_mode: bool,
    pub window_size: [f32; 2],
    pub file_diff: FileDiffSettings,
    pub dir_diff: DirDiffSettings,
    pub git_vcs: GitVcsSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark_mode: true,
            window_size: DEFAULT_WINDOW_SIZE,
            file_diff: FileDiffSettings::default(),
            dir_diff: DirDiffSettings::default(),
            git_vcs: GitVcsSettings::default(),
        }
    }
}

pub struct LoadedSettings {
    pub settings: Settings,
    pub load_failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileDiffSettings {
    pub algorithm: DiffAlgorithmChoice,
    pub ignore_whitespace: bool,
    pub show_inline: bool,
    pub lock_scroll: bool,
    pub find_case_sensitive: bool,
}

impl Default for FileDiffSettings {
    fn default() -> Self {
        let diff = DiffOptions::default();
        Self {
            algorithm: diff.algorithm,
            ignore_whitespace: diff.ignore_whitespace,
            show_inline: true,
            lock_scroll: true,
            find_case_sensitive: false,
        }
    }
}

impl FileDiffSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.algorithm != before.algorithm {
            self.algorithm = after.algorithm;
        }
        if after.ignore_whitespace != before.ignore_whitespace {
            self.ignore_whitespace = after.ignore_whitespace;
        }
        if after.show_inline != before.show_inline {
            self.show_inline = after.show_inline;
        }
        if after.lock_scroll != before.lock_scroll {
            self.lock_scroll = after.lock_scroll;
        }
        if after.find_case_sensitive != before.find_case_sensitive {
            self.find_case_sensitive = after.find_case_sensitive;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirDiffSettings {
    pub quick_stat: bool,
    pub skip_git_dir: bool,
    pub show_same: bool,
    pub show_modified: bool,
    pub show_left_only: bool,
    pub show_right_only: bool,
}

impl Default for DirDiffSettings {
    fn default() -> Self {
        let opts = DirCompareOptions::default();
        let filter = DirFilter::default();
        Self {
            quick_stat: opts.quick_stat,
            skip_git_dir: opts.skip_git_dir,
            show_same: filter.show_same,
            show_modified: filter.show_modified,
            show_left_only: filter.show_left_only,
            show_right_only: filter.show_right_only,
        }
    }
}

impl DirDiffSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.quick_stat != before.quick_stat {
            self.quick_stat = after.quick_stat;
        }
        if after.skip_git_dir != before.skip_git_dir {
            self.skip_git_dir = after.skip_git_dir;
        }
        if after.show_same != before.show_same {
            self.show_same = after.show_same;
        }
        if after.show_modified != before.show_modified {
            self.show_modified = after.show_modified;
        }
        if after.show_left_only != before.show_left_only {
            self.show_left_only = after.show_left_only;
        }
        if after.show_right_only != before.show_right_only {
            self.show_right_only = after.show_right_only;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitVcsSettings {
    pub show_modified: bool,
    pub show_added: bool,
    pub show_deleted: bool,
    pub show_conflicted: bool,
}

impl Default for GitVcsSettings {
    fn default() -> Self {
        Self {
            show_modified: true,
            show_added: true,
            show_deleted: true,
            show_conflicted: true,
        }
    }
}

impl GitVcsSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.show_modified != before.show_modified {
            self.show_modified = after.show_modified;
        }
        if after.show_added != before.show_added {
            self.show_added = after.show_added;
        }
        if after.show_deleted != before.show_deleted {
            self.show_deleted = after.show_deleted;
        }
        if after.show_conflicted != before.show_conflicted {
            self.show_conflicted = after.show_conflicted;
        }
    }
}

impl Settings {
    pub fn load() -> LoadedSettings {
        let Some(path) = settings_path() else {
            return LoadedSettings {
                settings: Self::default(),
                load_failed: false,
            };
        };
        match Self::load_from_path(&path) {
            Ok(settings) => LoadedSettings {
                settings,
                load_failed: false,
            },
            Err(err) => {
                eprintln!(
                    "meldrs: warning: {err}; using defaults and leaving existing settings file untouched"
                );
                LoadedSettings {
                    settings: Self::default(),
                    load_failed: true,
                }
            }
        }
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let content = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
        };
        let mut settings: Self = serde_json::from_str(&content)
            .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;
        settings.window_size = [
            sanitize_dim(settings.window_size[0], MIN_WINDOW_SIZE[0], DEFAULT_WINDOW_SIZE[0]),
            sanitize_dim(settings.window_size[1], MIN_WINDOW_SIZE[1], DEFAULT_WINDOW_SIZE[1]),
        ];
        Ok(settings)
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = settings_path() else {
            return Err(
                "could not determine config directory (no absolute XDG_CONFIG_HOME or HOME set)"
                    .into(),
            );
        };
        self.save_to_path(&path)
            .map_err(|err| format!("failed to save {}: {err}", path.display()))
    }

    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        write_file_atomic(path, true, |writer| {
            serde_json::to_writer_pretty(&mut *writer, self)?;
            writer.write_all(b"\n")
        })
    }
}

fn sanitize_dim(value: f32, min: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.max(min)
    } else {
        fallback
    }
}

fn settings_path() -> Option<PathBuf> {
    settings_path_from(env::var_os("XDG_CONFIG_HOME").as_deref(), env::var_os("HOME").as_deref())
}

fn settings_path_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let base = xdg
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })?;
    Some(base.join("meldrs").join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn round_trips_settings_via_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("settings.json");
        let original = Settings {
            dark_mode: false,
            window_size: [1600.0, 950.0],
            file_diff: FileDiffSettings {
                algorithm: DiffAlgorithmChoice::Myers,
                ignore_whitespace: true,
                show_inline: false,
                lock_scroll: false,
                find_case_sensitive: true,
            },
            dir_diff: DirDiffSettings {
                quick_stat: true,
                skip_git_dir: false,
                show_same: true,
                show_modified: false,
                show_left_only: false,
                show_right_only: true,
            },
            git_vcs: GitVcsSettings {
                show_modified: false,
                show_added: false,
                show_deleted: true,
                show_conflicted: true,
            },
        };
        original.save_to_path(&path).unwrap();
        let loaded = Settings::load_from_path(&path).unwrap();
        assert_eq!(loaded, original);
    }

    #[test]
    fn missing_and_partial_files_use_defaults() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("absent.json");
        assert_eq!(Settings::load_from_path(&missing).unwrap(), Settings::default());

        let partial = dir.path().join("partial.json");
        fs::write(
            &partial,
            r#"{"dark_mode": false, "window_size": [-50.0, 100.0], "file_diff": {"ignore_whitespace": true}}"#,
        )
        .unwrap();
        let loaded = Settings::load_from_path(&partial).unwrap();
        assert!(!loaded.dark_mode);
        assert_eq!(loaded.window_size, [DEFAULT_WINDOW_SIZE[0], MIN_WINDOW_SIZE[1]]);
        assert!(loaded.file_diff.ignore_whitespace);
        assert!(loaded.file_diff.show_inline);
        assert!(loaded.dir_diff.skip_git_dir);
        assert!(loaded.git_vcs.show_conflicted);
    }

    #[test]
    fn invalid_json_returns_error() {
        let dir = tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        fs::write(&bad, "{not json").unwrap();
        assert!(Settings::load_from_path(&bad).is_err());
    }

    #[test]
    fn merge_diff_preserves_unrelated_fields() {
        let mut shared = FileDiffSettings {
            ignore_whitespace: true,
            ..FileDiffSettings::default()
        };
        let tab_before = FileDiffSettings::default();
        let tab_after = FileDiffSettings {
            lock_scroll: false,
            ..tab_before
        };
        shared.merge_diff(tab_before, tab_after);
        assert!(shared.ignore_whitespace);
        assert!(!shared.lock_scroll);
    }

    #[test]
    fn settings_path_respects_absolute_xdg_and_home() {
        let xdg = OsStr::new("/xdg");
        let home = OsStr::new("/home/alice");
        let rel = OsStr::new("relative/dir");
        assert_eq!(
            settings_path_from(Some(xdg), Some(home)),
            Some(PathBuf::from("/xdg/meldrs/settings.json"))
        );
        assert_eq!(
            settings_path_from(Some(rel), Some(home)),
            Some(PathBuf::from("/home/alice/.config/meldrs/settings.json"))
        );
        assert_eq!(settings_path_from(None, Some(rel)), None);
        assert_eq!(settings_path_from(None, None), None);
    }
}
