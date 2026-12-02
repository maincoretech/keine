//! Opens complete projects and exposes their scene sources.

mod hakutaku;
mod letsgal;

pub(super) use hakutaku::HakutakuProjectAdapter;
pub use hakutaku::open_hakutaku_archive;
pub use letsgal::LetsGalProjectAdapter;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use keine_core::Value;
use keine_core::config::GameConfig;

use crate::content::input::SourceReader;
use crate::{
    ContentBackend, ContentMount, ContentProject, LoadedScene, LoaderRegistry,
    MAX_PROJECT_CONFIG_BYTES, load_project_with,
};

/// A complete project opened from a directory, package, or external editor project.
#[derive(Clone)]
pub struct AdaptedProject {
    pub format: &'static str,
    pub root: PathBuf,
    pub config: GameConfig,
    pub content: ContentProject,
}

/// Detects and opens a complete source project.
///
/// Implementations are read-only format translators. They may inspect source
/// files and return normalized mounts/configuration, but must not start
/// watchers, launch processes, or interact with a renderer.
pub trait ProjectAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn detect(&self, project_root: &Path) -> Result<bool>;
    fn open(&self, project_root: &Path) -> Result<AdaptedProject>;
}

/// Editor-selected debug position expressed as a stable scene id and one-based
/// source step used by a structured compiler's [`crate::SourceSpan`].
///
/// Some editor file formats call this a cursor; it is not a mouse pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDebugCursor {
    pub scene: String,
    pub source_step: usize,
}

/// Adapter-neutral defaults used when a native editor preview deterministically
/// rebuilds its VM state at the selected source block.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProjectInitialState {
    pub variables: HashMap<String, Value>,
    pub session_variables: HashMap<String, Value>,
    pub shared_variables: HashMap<String, Value>,
}

impl ProjectInitialState {
    /// Optional package entry for adapter-provided defaults; older and native packages omit it.
    pub const PACKAGE_PATH: &'static str = ".keine/compiled/initial-state-v1.json";

    pub fn encode_for_package(&self) -> Result<Option<Vec<u8>>> {
        if self.variables.is_empty()
            && self.session_variables.is_empty()
            && self.shared_variables.is_empty()
        {
            return Ok(None);
        }
        let mut value = serde_json::to_value(self)?;
        value.sort_all_objects();
        let bytes = serde_json::to_vec(&value)?;
        if bytes.len() > crate::MAX_SOURCE_FILE_BYTES {
            bail!("packaged variable defaults exceed the source file limit");
        }
        Ok(Some(bytes))
    }

    fn read_packaged(mount: &ContentMount) -> Result<Self> {
        let path = Path::new(Self::PACKAGE_PATH);
        if !mount.contains_file(path) {
            return Ok(Self::default());
        }
        let bytes = SourceReader::for_mounts().read_mount(mount, path)?;
        serde_json::from_slice(&bytes).context("invalid packaged variable defaults")
    }
}

/// Multi-file scene compiler retained by [`ContentProject`] for startup and
/// hot reload. Keeping this interface narrow makes editor formats replaceable
/// without leaking their data model into the runtime.
pub trait StructuredSceneLoader: Send + Sync {
    fn name(&self) -> &'static str;
    fn load(&self, project_root: &Path) -> Result<Vec<LoadedScene>>;

    /// Loads the initial runtime program. Reloadable source adapters reuse
    /// [`Self::load`]; packaged adapters may transfer a decoded payload once
    /// instead of cloning it into a second action tree.
    fn load_startup(&self, project_root: &Path) -> Result<Vec<LoadedScene>> {
        self.load(project_root)
    }

    fn watch_roots(&self, project_root: &Path) -> Vec<PathBuf>;
    fn accepts_change(&self, path: &Path) -> bool;

    /// Rebuilds adapter-derived configuration such as asset aliases after an
    /// editor manifest changes. Script-only adapters keep the startup config.
    fn load_config(&self, _project_root: &Path) -> Result<Option<GameConfig>> {
        Ok(None)
    }

    /// Authoring paths relative to each asset mount. Returning a list enables
    /// publishing from this format with those paths left out of the package.
    fn release_asset_exclusions(&self) -> Option<&'static [&'static str]> {
        None
    }

    fn is_debug_cursor_change(&self, _path: &Path) -> bool {
        false
    }

    fn debug_cursor(&self, _project_root: &Path) -> Result<Option<ProjectDebugCursor>> {
        Ok(None)
    }

    fn initial_state(&self, _project_root: &Path) -> Result<ProjectInitialState> {
        Ok(ProjectInitialState::default())
    }
}

pub(super) fn open_directory(root: &Path, registry: &LoaderRegistry) -> Result<AdaptedProject> {
    if !root.is_dir() {
        bail!("project directory does not exist: {}", root.display());
    }
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve project root {}", root.display()))?;
    let config_path = root.join("config.yaml");
    if !config_path.is_file() {
        bail!("project config does not exist: {}", config_path.display());
    }
    let mount = ContentMount::new(ContentBackend::FileSystem(root.clone()), "")?;
    let config = read_config(&mount, &root)?;
    let content = load_project_with(&root, &config.adapter.asset, registry)?;
    Ok(AdaptedProject {
        format: "directory",
        root: content.root.clone(),
        config,
        content,
    })
}

fn read_config(mount: &ContentMount, root: &Path) -> Result<GameConfig> {
    let path = Path::new("config.yaml");
    let bytes = SourceReader::with_limit(MAX_PROJECT_CONFIG_BYTES).read_mount(mount, path)?;
    let source = std::str::from_utf8(&bytes)
        .with_context(|| format!("project config is not UTF-8: {}", root.join(path).display()))?;
    GameConfig::from_yaml(source)
        .with_context(|| format!("invalid project config {}", root.join(path).display()))
}
