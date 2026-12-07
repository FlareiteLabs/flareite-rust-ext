//! Rust for Flareite. Highlighting needs no code, and Flareite runs
//! rust-analyzer; this gives rust-analyzer the Cargo workspaces in the open
//! folders that it wouldn't find on its own. Each open folder (a
//! workspace's too, API 2.6) has a rust-analyzer of its own, so each is
//! looked at on its own.
//!
//! rust-analyzer loads the Cargo workspace of the open folder (or, with no
//! `Cargo.toml` there, the packages in its subfolders). A package that
//! workspace excludes is a workspace of its own, which rust-analyzer never
//! loads: an operating system's kernel built for another target, say, or
//! an example kept out of the build. Its files would get no definitions,
//! hover, or completion. So for each Rust file opened in the folder, this
//! asks Cargo which workspace the file is in (`cargo locate-project
//! --workspace`, which follows `members` and `exclude` as Cargo does), and
//! gives rust-analyzer each workspace it wouldn't load as one more
//! workspace folder (`language_servers::set_folders`).
//!
//! rust-analyzer waits for this extension to activate, so the files open
//! then are looked at right away, and rust-analyzer starts with their
//! workspaces. Files opened later are looked at in the background, and
//! rust-analyzer loads their workspaces as it runs.

mod paths;

use std::collections::{HashMap, HashSet};

use flareite_extension_api::events::Event;
use flareite_extension_api::processes::{self, ProcessError, ProcessOptions, ProcessOutput};
use flareite_extension_api::types::{Activation, DocumentInfo, LogLevel};
use flareite_extension_api::{Extension, host, language_servers, register, workspace};

const SERVER: &str = "rust-analyzer";
const CARGO: &str = "cargo";
/// Most folders looked at while activating, when rust-analyzer waits.
const MAX_AT_ACTIVATION: usize = 8;
/// How long Cargo gets to answer while rust-analyzer waits, and later.
const ACTIVATION_TIMEOUT_MS: u32 = 3_000;
const TIMEOUT_MS: u32 = 60_000;

/// The workspace rust-analyzer loads from the open folder.
#[derive(Debug, Clone, PartialEq)]
enum Base {
  /// Cargo hasn't said yet.
  Unknown,
  /// The workspace with its root in this folder (the open folder, or one
  /// it's in).
  Workspace(String),
  /// There's none: rust-analyzer loads the packages in the open folder's
  /// subfolders, each with its workspace.
  Subfolders,
}

/// What Cargo was asked.
#[derive(Debug, Clone, PartialEq)]
enum Asked {
  /// The workspace of an open folder (its path).
  Base(String),
  /// The workspace of a folder with Rust files open.
  Files,
}

/// An open folder rust-analyzer runs in (it's trusted), and the workspace
/// it loads there.
#[derive(Debug, Clone, PartialEq)]
struct Open {
  path: String,
  base: Base,
}

/// The workspace root folder in Cargo's answer: `locate-project` prints the
/// root's `Cargo.toml`.
fn workspace_root(output: &ProcessOutput) -> Option<String> {
  if output.exit_code != Some(0) {
    return None;
  }
  let stdout = String::from_utf8_lossy(&output.stdout);
  let manifest = stdout.lines().next()?.trim();
  paths::parent(manifest).map(str::to_owned)
}

#[derive(Default)]
struct Rust {
  /// The open folders that are trusted (rust-analyzer runs only in those).
  open: Vec<Open>,
  /// Folders Cargo was asked about, so each is asked once.
  asked: HashSet<String>,
  /// Cargo, running in the background, by process id.
  running: HashMap<u64, Asked>,
  /// The workspaces of opened files, to look at once their open folder's
  /// workspace is known.
  found: Vec<String>,
  /// The folders rust-analyzer gets.
  folders: Vec<String>,
  /// Set once Cargo can't run (it isn't installed, or isn't allowed to
  /// run), to stop asking.
  stopped: bool,
}

impl Rust {
  /// Starts over for the open folders: forgets their folders, and looks at
  /// the Rust files open in them, right away while `activating` (as far as
  /// it goes), else in the background.
  fn start(&mut self, activating: bool) {
    *self = Self::default();
    if let Err(error) = language_servers::set_folders(SERVER, &[]) {
      log_warning(&format!("couldn't set rust-analyzer's folders: {error:?}"));
    }
    self.open = workspace::folders()
      .into_iter()
      .filter(|folder| folder.trusted)
      .map(|folder| Open {
        path: folder.path,
        base: Base::Unknown,
      })
      .collect();
    for path in self
      .open
      .iter()
      .map(|open| open.path.clone())
      .collect::<Vec<_>>()
    {
      let now = activating && self.asked.len() < MAX_AT_ACTIVATION;
      self.asked.insert(paths::key(&path));
      self.ask(Asked::Base(path.clone()), &path, now);
    }
    let documents = host::documents().unwrap_or_default();
    for document in documents {
      let now = activating && self.asked.len() < MAX_AT_ACTIVATION;
      self.opened(&document, now);
    }
  }

  /// The open folder holding `path` (the innermost), if one does.
  fn open_of(&self, path: &str) -> Option<&Open> {
    self
      .open
      .iter()
      .filter(|open| paths::inside(path, &open.path))
      .max_by_key(|open| open.path.len())
  }

  /// A document is open: if it's a Rust file in an open folder, asks
  /// Cargo for its workspace, once per folder.
  fn opened(&mut self, document: &DocumentInfo, now: bool) {
    let Some(path) = &document.path else {
      return;
    };
    if self.stopped || document.language.as_deref() != Some("rust") || self.open_of(path).is_none()
    {
      return;
    }
    let Some(directory) = paths::parent(path).map(str::to_owned) else {
      return;
    };
    if self.asked.insert(paths::key(&directory)) {
      self.ask(Asked::Files, &directory, now);
    }
  }

  /// Asks Cargo for the workspace of `directory`: waiting for it, `now`,
  /// else in the background.
  fn ask(&mut self, asked: Asked, directory: &str, now: bool) {
    if self.stopped {
      return;
    }
    let args = ["locate-project", "--workspace", "--message-format", "plain"].map(String::from);
    let options = ProcessOptions {
      cwd: Some(directory.to_owned()),
      env: Vec::new(),
      stdin: None,
      timeout_ms: Some(if now {
        ACTIVATION_TIMEOUT_MS
      } else {
        TIMEOUT_MS
      }),
    };
    if now {
      let outcome = processes::run(CARGO, &args, &options);
      self.answered(asked, outcome);
    } else {
      match processes::spawn(CARGO, &args, &options) {
        Ok(process) => {
          self.running.insert(process, asked);
        }
        Err(error) => self.failed(&error),
      }
    }
  }

  /// Cargo answered.
  fn answered(&mut self, asked: Asked, outcome: Result<ProcessOutput, ProcessError>) {
    let root = match outcome {
      Ok(output) => workspace_root(&output),
      Err(error) => {
        self.failed(&error);
        if matches!(asked, Asked::Base(_)) {
          // Without the open folder's workspace, nothing can be compared.
          return;
        }
        None
      }
    };
    match asked {
      Asked::Base(path) => {
        if let Some(open) = self.open.iter_mut().find(|open| open.path == path) {
          open.base = root.map_or(Base::Subfolders, Base::Workspace);
        }
      }
      Asked::Files => self.found.extend(root),
    }
    self.update();
  }

  fn failed(&mut self, error: &ProcessError) {
    match error {
      // Asked again when the folder is trusted.
      ProcessError::Untrusted => {}
      ProcessError::PermissionDenied
      | ProcessError::NotFound(_)
      | ProcessError::UnknownProgram(_) => {
        self.stopped = true;
        log_warning(&format!(
          "can't run Cargo ({error:?}), so rust-analyzer gets only the folder's own workspace"
        ));
      }
      _ => log_warning(&format!("Cargo didn't say where a workspace is: {error:?}")),
    }
  }

  /// Whether rust-analyzer loads the workspace with its root in `root`
  /// without being told: it's the open folder's, or the folder has none
  /// and it's in one of its subfolders. A workspace outside the open
  /// folders can't be given to it either.
  fn loaded(&self, root: &str) -> bool {
    let Some(open) = self.open_of(root) else {
      return true;
    };
    match &open.base {
      Base::Workspace(base) => paths::same(root, base),
      Base::Subfolders => paths::parent(root).is_some_and(|parent| paths::same(parent, &open.path)),
      Base::Unknown => true,
    }
  }

  /// Gives rust-analyzer the workspaces found that it doesn't load, once
  /// the workspace of the open folder they're in is known.
  fn update(&mut self) {
    if self.collect() {
      host::log(
        LogLevel::Info,
        &format!("rust-analyzer also gets {}", self.folders.join(", ")),
      );
      if let Err(error) = language_servers::set_folders(SERVER, &self.folders) {
        log_warning(&format!("couldn't set rust-analyzer's folders: {error:?}"));
      }
    }
  }

  /// Moves the workspaces found that rust-analyzer doesn't load into
  /// `folders`, once their open folder's workspace is known. Returns
  /// whether `folders` changed.
  fn collect(&mut self) -> bool {
    let mut changed = false;
    for root in std::mem::take(&mut self.found) {
      if self
        .open_of(&root)
        .is_some_and(|open| open.base == Base::Unknown)
      {
        // Looked at again once that folder's workspace is known.
        self.found.push(root);
        continue;
      }
      let known = self.folders.iter().any(|folder| paths::same(folder, &root));
      if !known && !self.loaded(&root) {
        self.folders.push(root);
        changed = true;
      }
    }
    changed
  }
}

fn log_warning(message: &str) {
  host::log(LogLevel::Warn, message);
}

impl Extension for Rust {
  fn activate(_: Activation) -> Result<Self, String> {
    let mut rust = Rust::default();
    rust.start(true);
    Ok(rust)
  }

  fn handle_event(&mut self, event: Event) -> Result<(), String> {
    match event {
      Event::DocumentOpened(document) => self.opened(&document, false),
      Event::ProcessFinished(finished) => {
        if let Some(asked) = self.running.remove(&finished.process) {
          self.answered(asked, finished.outcome);
        }
      }
      // Other folders, or the user trusted one.
      Event::FolderChanged => self.start(false),
      _ => {}
    }
    Ok(())
  }
}

register!(Rust);

#[cfg(test)]
mod tests {
  use super::*;

  fn rust(base: Base) -> Rust {
    Rust {
      open: vec![Open {
        path: r"D:\Projects\os".into(),
        base,
      }],
      ..Rust::default()
    }
  }

  #[test]
  fn cargo_names_the_workspace_manifest() {
    let output = |code, stdout: &str| ProcessOutput {
      exit_code: Some(code),
      stdout: stdout.as_bytes().to_vec(),
      stderr: Vec::new(),
      truncated: false,
    };
    assert_eq!(
      workspace_root(&output(0, "D:\\Projects\\os\\kernel\\Cargo.toml\r\n")).as_deref(),
      Some(r"D:\Projects\os\kernel")
    );
    assert_eq!(workspace_root(&output(101, "")), None);
  }

  #[test]
  fn workspaces_outside_the_folders_one_are_given() {
    let root = rust(Base::Workspace(r"D:\Projects\os".into()));
    assert!(root.loaded(r"d:\projects\os"));
    assert!(!root.loaded(r"D:\Projects\os\kernel"));
    assert!(root.loaded(r"D:\Projects"), "outside the open folder");

    let parent = rust(Base::Workspace(r"D:\Projects".into()));
    assert!(!parent.loaded(r"D:\Projects\os\kernel"));

    // With no workspace at the folder, rust-analyzer loads its subfolders'.
    let none = rust(Base::Subfolders);
    assert!(none.loaded(r"D:\Projects\os\kernel"));
    assert!(!none.loaded(r"D:\Projects\os\crates\kernel"));
  }

  #[test]
  fn each_open_folder_has_its_own_workspace() {
    let mut both = rust(Base::Workspace(r"D:\Projects\os".into()));
    both.open.push(Open {
      path: r"D:\Projects\tools".into(),
      base: Base::Unknown,
    });
    both.found.push(r"D:\Projects\os\kernel".into());
    both.found.push(r"D:\Projects\tools\xtask".into());
    assert!(both.collect());
    // The first folder's is known; the second's waits for Cargo.
    assert_eq!(both.folders, [r"D:\Projects\os\kernel"]);
    assert_eq!(both.found, [r"D:\Projects\tools\xtask"]);
    both.open[1].base = Base::Workspace(r"D:\Projects\tools".into());
    assert!(both.loaded(r"D:\Projects\tools"));
    assert!(!both.loaded(r"D:\Projects\tools\xtask"));
  }

  #[test]
  fn nothing_is_given_until_the_folders_workspace_is_known() {
    let mut waiting = rust(Base::Unknown);
    waiting.found.push(r"D:\Projects\os\kernel".into());
    assert!(!waiting.collect());
    assert!(waiting.folders.is_empty());
    assert_eq!(waiting.found.len(), 1);
  }
}
