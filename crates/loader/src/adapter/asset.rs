use std::path::{Path, PathBuf};

use crate::SourceMount;
use anyhow::{Context, Result, bail};

/// Physical layout/container rules owned by one asset adapter.
pub trait FormatAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn mount(&self, project_root: &Path, location: &str) -> Result<SourceMount>;
}

fn resolve_local(project_root: &Path, location: &str) -> Result<PathBuf> {
    let project_root = project_root
        .canonicalize()
        .with_context(|| format!("failed to resolve project root {}", project_root.display()))?;
    let unresolved = project_root.join(location);
    let resolved = unresolved
        .canonicalize()
        .with_context(|| format!("failed to resolve adapter source {}", unresolved.display()))?;
    if !resolved.starts_with(&project_root) {
        bail!(
            "adapter source must stay inside project root {}: {}",
            project_root.display(),
            resolved.display()
        );
    }
    Ok(resolved)
}

/// Development filesystem source with direct logical-path access and no unpack step.
pub(crate) struct FsFormat;

impl FormatAdapter for FsFormat {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn mount(&self, project_root: &Path, location: &str) -> Result<SourceMount> {
        let root = resolve_local(project_root, location)?;
        if !root.is_dir() {
            bail!(
                "filesystem asset source is not a directory: {}",
                root.display()
            );
        }
        if root.join("assets").is_dir() || root.join("scripts").is_dir() {
            Ok(SourceMount::project(self.name(), root))
        } else {
            Ok(SourceMount::assets(
                self.name(),
                root.display().to_string(),
                root,
            ))
        }
    }
}

/// Convenience selector for development inputs; concrete formats keep their
/// own adapter modules below this category.
pub(crate) struct AutoFormat;

impl FormatAdapter for AutoFormat {
    fn name(&self) -> &'static str {
        "auto"
    }

    fn mount(&self, project_root: &Path, location: &str) -> Result<SourceMount> {
        FsFormat.mount(project_root, location)
    }
}
