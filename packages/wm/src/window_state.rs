use std::{
  collections::BTreeMap,
  fs::{self, File},
  io::Write,
  path::{Path, PathBuf},
  sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tracing::warn;
use wm_platform::WindowId;

/// Current schema version of the persisted window state file.
pub const WINDOW_STATE_VERSION: u32 = 1;

/// Filename for the persisted window-to-workspace state file stored
/// alongside the active user config file.
pub const WINDOW_STATE_FILE_NAME: &str = "window-state.json";

/// Monotonic counter used to guarantee unique temporary filenames for
/// atomic writes.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Mapping of native window IDs to their assigned workspace names.
pub type WindowWorkspaceMap = BTreeMap<WindowId, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WindowStateFile {
  version: u32,
  windows: BTreeMap<String, PersistedWindow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedWindow {
  workspace: String,
}

/// Resolves the window state file path alongside the active config file.
pub fn window_state_path(config_path: &Path) -> Option<PathBuf> {
  config_path
    .parent()
    .map(|parent| parent.join(WINDOW_STATE_FILE_NAME))
}

/// Loads persisted window-to-workspace assignments alongside the given
/// config file.
///
/// Missing, unreadable, corrupt, or unknown-version files log a warning
/// and fall back cleanly to an empty map.
pub fn load_window_state(config_path: &Path) -> WindowWorkspaceMap {
  let Some(state_path) = window_state_path(config_path) else {
    warn!(
      "Failed to resolve window state path from config path '{}'.",
      config_path.display()
    );
    return WindowWorkspaceMap::new();
  };

  load_window_state_from_path(&state_path)
}

/// Loads persisted window-to-workspace assignments from an explicit path.
pub fn load_window_state_from_path(path: &Path) -> WindowWorkspaceMap {
  let content = match fs::read_to_string(path) {
    Ok(content) => content,
    Err(err) => {
      warn!(
        "Unable to read window state file '{}': {}",
        path.display(),
        err
      );
      return WindowWorkspaceMap::new();
    }
  };

  let state_file: WindowStateFile = match serde_json::from_str(&content) {
    Ok(state_file) => state_file,
    Err(err) => {
      warn!(
        "Failed to parse window state file '{}': {}",
        path.display(),
        err
      );
      return WindowWorkspaceMap::new();
    }
  };

  if state_file.version != WINDOW_STATE_VERSION {
    warn!(
      "Unsupported window state file version {} in '{}' (expected {}); ignoring saved state.",
      state_file.version,
      path.display(),
      WINDOW_STATE_VERSION
    );
    return WindowWorkspaceMap::new();
  }

  let mut map = WindowWorkspaceMap::new();
  for (window_id_str, persisted) in state_file.windows {
    match parse_window_id(&window_id_str) {
      Some(window_id) => {
        map.insert(window_id, persisted.workspace);
      }
      None => {
        warn!(
          "Ignoring invalid window ID '{}' in window state file '{}'.",
          window_id_str,
          path.display()
        );
      }
    }
  }

  map
}

/// Atomically persists window-to-workspace assignments alongside the given
/// config file.
pub fn save_window_state(
  config_path: &Path,
  windows: &WindowWorkspaceMap,
) -> anyhow::Result<()> {
  let state_path = window_state_path(config_path).with_context(|| {
    format!(
      "Failed to resolve window state path from config path '{}'.",
      config_path.display()
    )
  })?;

  save_window_state_to_path(&state_path, windows)
}

/// Atomically persists window-to-workspace assignments to an explicit
/// path by writing to a temporary file in the same directory and renaming.
pub fn save_window_state_to_path(
  path: &Path,
  windows: &WindowWorkspaceMap,
) -> anyhow::Result<()> {
  let parent_dir = path.parent().with_context(|| {
    format!("Invalid window state path '{}'.", path.display())
  })?;

  if !parent_dir.as_os_str().is_empty() {
    fs::create_dir_all(parent_dir).with_context(|| {
      format!(
        "Unable to create window state directory '{}'.",
        parent_dir.display()
      )
    })?;
  }

  let state_file = WindowStateFile {
    version: WINDOW_STATE_VERSION,
    windows: windows
      .iter()
      .map(|(&window_id, workspace)| {
        (
          window_id_to_key(window_id),
          PersistedWindow {
            workspace: workspace.clone(),
          },
        )
      })
      .collect(),
  };

  let serialized = serde_json::to_string_pretty(&state_file)
    .context("Failed to serialize window state.")?;

  let file_name = path
    .file_name()
    .and_then(|name| name.to_str())
    .unwrap_or(WINDOW_STATE_FILE_NAME);
  let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
  let temp_path = parent_dir
    .join(format!("{file_name}.tmp.{}.{counter}", std::process::id()));

  let write_result = (|| -> anyhow::Result<()> {
    let mut temp_file = File::create(&temp_path).with_context(|| {
      format!(
        "Failed to create temporary window state file '{}'.",
        temp_path.display()
      )
    })?;

    temp_file
      .write_all(serialized.as_bytes())
      .with_context(|| {
        format!(
          "Failed to write temporary window state file '{}'.",
          temp_path.display()
        )
      })?;

    temp_file.sync_all().with_context(|| {
      format!(
        "Failed to sync temporary window state file '{}'.",
        temp_path.display()
      )
    })?;

    Ok(())
  })();

  if let Err(err) = write_result {
    let _ = fs::remove_file(&temp_path);
    return Err(err);
  }

  if let Err(err) = fs::rename(&temp_path, path) {
    let _ = fs::remove_file(&temp_path);
    return Err(err).with_context(|| {
      format!(
        "Failed to atomically replace window state file '{}'.",
        path.display()
      )
    });
  }

  Ok(())
}

fn window_id_to_key(id: WindowId) -> String {
  id.0.to_string()
}

fn parse_window_id(key: &str) -> Option<WindowId> {
  key.parse().ok().map(WindowId)
}

#[cfg(test)]
mod tests {
  use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
  };

  use wm_platform::WindowId;

  use super::{
    load_window_state, load_window_state_from_path, save_window_state,
    save_window_state_to_path, window_state_path, WindowStateFile,
    WindowWorkspaceMap, WINDOW_STATE_FILE_NAME, WINDOW_STATE_VERSION,
  };

  static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

  struct TempDir(PathBuf);

  impl TempDir {
    fn new(prefix: &str) -> Self {
      let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir().join(format!(
        "glazewm_window_state_{prefix}_{}_{id}",
        std::process::id()
      ));
      fs::create_dir_all(&path).unwrap();
      Self(path)
    }

    fn path(&self) -> &PathBuf {
      &self.0
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn resolves_state_path_alongside_config() {
    let config_path = PathBuf::from("/tmp/custom-glazewm/my-config.yaml");
    let expected =
      PathBuf::from("/tmp/custom-glazewm").join(WINDOW_STATE_FILE_NAME);

    assert_eq!(window_state_path(&config_path), Some(expected));
  }

  #[test]
  fn serializes_and_round_trips_window_ids() {
    let dir = TempDir::new("round_trip");
    let config_path = dir.path().join("config.yaml");

    let mut map = WindowWorkspaceMap::new();
    map.insert(WindowId(123_456), "2".to_string());
    map.insert(WindowId(987_654), "work".to_string());

    save_window_state(&config_path, &map).unwrap();

    // Verify expected versioned JSON structure on disk.
    let state_path = window_state_path(&config_path).unwrap();
    let raw = fs::read_to_string(&state_path).unwrap();
    let parsed: WindowStateFile = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed.version, WINDOW_STATE_VERSION);
    assert_eq!(parsed.windows["123456"].workspace, "2");
    assert_eq!(parsed.windows["987654"].workspace, "work");

    // Verify round-trip load.
    let loaded = load_window_state(&config_path);
    assert_eq!(loaded, map);
  }

  #[test]
  fn atomic_write_overwrites_cleanly_without_leaving_temp_files() {
    let dir = TempDir::new("atomic");
    let state_path = dir.path().join(WINDOW_STATE_FILE_NAME);

    let mut first = WindowWorkspaceMap::new();
    first.insert(WindowId(10), "1".to_string());
    save_window_state_to_path(&state_path, &first).unwrap();

    let mut second = WindowWorkspaceMap::new();
    second.insert(WindowId(10), "3".to_string());
    second.insert(WindowId(20), "4".to_string());
    save_window_state_to_path(&state_path, &second).unwrap();

    assert_eq!(load_window_state_from_path(&state_path), second);

    // Ensure no stray `.tmp.*` files remain in the directory.
    let entries: Vec<String> = fs::read_dir(dir.path())
      .unwrap()
      .map(|entry| {
        entry.unwrap().file_name().to_string_lossy().into_owned()
      })
      .collect();
    assert_eq!(entries, vec![WINDOW_STATE_FILE_NAME.to_string()]);
  }

  #[test]
  fn missing_file_falls_back_to_empty_map() {
    let dir = TempDir::new("missing");
    let state_path = dir.path().join(WINDOW_STATE_FILE_NAME);

    assert!(load_window_state_from_path(&state_path).is_empty());
  }

  #[test]
  fn corrupt_json_falls_back_to_empty_map() {
    let dir = TempDir::new("corrupt");
    let state_path = dir.path().join(WINDOW_STATE_FILE_NAME);
    fs::write(&state_path, "{ not valid json").unwrap();

    assert!(load_window_state_from_path(&state_path).is_empty());
  }

  #[test]
  fn unknown_version_falls_back_to_empty_map() {
    let dir = TempDir::new("version_mismatch");
    let state_path = dir.path().join(WINDOW_STATE_FILE_NAME);
    fs::write(
      &state_path,
      r#"{ "version": 999, "windows": { "123": { "workspace": "2" } } }"#,
    )
    .unwrap();

    assert!(load_window_state_from_path(&state_path).is_empty());
  }

  #[test]
  fn skips_invalid_window_id_keys_and_keeps_valid_entries() {
    let dir = TempDir::new("partial_invalid");
    let state_path = dir.path().join(WINDOW_STATE_FILE_NAME);
    fs::write(
      &state_path,
      r#"{
        "version": 1,
        "windows": {
          "not-a-number": { "workspace": "2" },
          "42": { "workspace": "5" }
        }
      }"#,
    )
    .unwrap();

    let loaded = load_window_state_from_path(&state_path);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded.get(&WindowId(42)).map(String::as_str), Some("5"));
  }
}
