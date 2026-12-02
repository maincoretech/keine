//! Adapts Eiyashou project manifests to the shared content model.

mod objects;
pub(super) mod scenes;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use keine_core::Rgba;
use keine_core::config::{
    EiyashouAssetEntry, EiyashouAssetManifest, EiyashouCharacterManifest, GameConfig,
};

use super::input::SourceReader;
use crate::{ContentProject, ResourceKind};

#[derive(Clone, Debug, Default)]
pub(crate) struct EiyashouProjectData {
    pub(crate) characters: HashMap<String, EiyashouCharacterData>,
    pub(crate) assets: HashMap<ResourceKind, HashSet<String>>,
    pub(crate) particle_paths: HashMap<String, String>,
    objects: objects::ObjectAliases,
    pub(crate) warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct EiyashouCharacterData {
    pub(crate) name: String,
    pub(crate) color: Option<Rgba>,
}

impl ContentProject {
    /// Load Eiyashou's author-facing manifests and normalize their project-root
    /// paths into the engine's existing asset-root aliases.
    pub fn prepare_eiyashou(&mut self, config: &mut GameConfig) -> Result<()> {
        if !config.adapter.script.eq_ignore_ascii_case("keine") {
            self.eiyashou = None;
            return Ok(());
        }
        let assets_path = confined_manifest_path(&self.root, &config.script.assets)?;
        let characters_path = confined_manifest_path(&self.root, &config.script.characters)?;
        let reader = SourceReader::for_filesystem(&self.root)?;
        let assets_yaml = String::from_utf8(reader.read_file(&assets_path)?)
            .with_context(|| format!("manifest is not UTF-8: {}", assets_path.display()))?;
        let characters_yaml = String::from_utf8(reader.read_file(&characters_path)?)
            .with_context(|| format!("manifest is not UTF-8: {}", characters_path.display()))?;
        let assets = EiyashouAssetManifest::from_yaml(&assets_yaml)
            .with_context(|| format!("invalid Eiyashou manifest {}", assets_path.display()))?;
        let characters = EiyashouCharacterManifest::from_yaml(&characters_yaml)
            .with_context(|| format!("invalid Eiyashou manifest {}", characters_path.display()))?;
        let mut data = EiyashouProjectData {
            objects: objects::load(&self.root, &config.script.objects)?,
            ..Default::default()
        };
        let asset_roots = self
            .asset_mounts()
            .into_iter()
            .filter_map(|mount| mount.filesystem_root())
            .collect::<Vec<_>>();
        data.warnings.extend(
            assets
                .unknown_namespaces()
                .map(|name| format!("unknown assets.yaml namespace `{name}` is ignored")),
        );
        data.warnings.extend(
            characters
                .unknown_fields()
                .map(|name| format!("unknown characters.yaml field `{name}` is ignored")),
        );
        for (id, character) in characters.characters {
            if character.name.is_empty() {
                bail!("character `{id}` must have a non-empty name");
            }
            if let Some(color) = &character.color
                && !valid_character_color(color)
            {
                bail!("character `{id}` color must use #RRGGBB");
            }
            if let Some(display) = &character.display {
                display
                    .validate()
                    .map_err(|error| anyhow::anyhow!("character `{id}` display: {error}"))?;
            }
            data.warnings.extend(
                character
                    .unknown_fields()
                    .map(|field| format!("unknown field `{field}` on character `{id}` is ignored")),
            );
            data.characters.insert(
                id,
                EiyashouCharacterData {
                    name: character.name,
                    color: character.color.as_deref().map(parse_character_color),
                },
            );
        }
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Background,
            assets.backgrounds,
            &mut config.assets.backgrounds,
            None,
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Figure,
            assets.figures,
            &mut config.assets.figures,
            None,
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Voice,
            assets.voices,
            &mut config.assets.voices,
            Some(&mut config.audio.voice_gain_db),
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Bgm,
            assets.bgm,
            &mut config.assets.bgm,
            Some(&mut config.audio.bgm_gain_db),
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Effect,
            assets.effects,
            &mut config.assets.effects,
            Some(&mut config.audio.effect_gain_db),
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Video,
            assets.videos,
            &mut config.assets.videos,
            None,
            &mut data,
        )?;
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Lut,
            assets.luts,
            &mut config.assets.luts,
            None,
            &mut data,
        )?;
        let mut particle_paths = HashMap::new();
        install_asset_namespace(
            &self.root,
            &asset_roots,
            ResourceKind::Particle,
            assets.particles,
            &mut particle_paths,
            None,
            &mut data,
        )?;
        data.particle_paths = particle_paths;
        self.eiyashou = Some(data);
        Ok(())
    }
}

fn confined_manifest_path(root: &Path, configured: &str) -> Result<PathBuf> {
    let relative = Path::new(configured);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("manifest path must stay inside the project: {configured}");
    }
    let path = root.join(relative);
    let resolved = path
        .canonicalize()
        .with_context(|| format!("failed to resolve manifest {}", path.display()))?;
    if !resolved.starts_with(root) {
        bail!("manifest path escapes the project root: {configured}");
    }
    Ok(resolved)
}

fn install_asset_namespace(
    root: &Path,
    asset_roots: &[PathBuf],
    kind: ResourceKind,
    values: HashMap<String, EiyashouAssetEntry>,
    target: &mut HashMap<String, String>,
    mut gains: Option<&mut HashMap<String, f32>>,
    data: &mut EiyashouProjectData,
) -> Result<()> {
    let ids = data.assets.entry(kind).or_default();
    let mut values = values.into_iter().collect::<Vec<_>>();
    values.sort_by(|left, right| left.0.cmp(&right.0));
    let mut physical_files = HashMap::<PathBuf, String>::new();
    for (id, entry) in values {
        if id.is_empty() {
            bail!("asset identifiers must not be empty");
        }
        let gain_db = entry.gain_db();
        if gain_db != 0.0 && gains.is_none() {
            bail!("gain_db is only supported for audio assets: {id}");
        }
        let configured = entry.into_path();
        let relative = Path::new(&configured);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || !relative
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            bail!("asset `{id}` must stay inside the project: {configured}");
        }
        let resolved = root
            .join(relative)
            .canonicalize()
            .with_context(|| format!("failed to resolve asset `{id}` at {configured}"))?;
        if !resolved.starts_with(root) || !resolved.is_file() {
            bail!("asset `{id}` must resolve to a project file: {configured}");
        }
        if let Some(previous) = physical_files.insert(resolved.clone(), id.clone()) {
            bail!(
                "{kind:?} assets `{previous}` and `{id}` must not map to the same project file: {configured}"
            );
        }
        let logical = asset_roots
            .iter()
            .rev()
            .find_map(|asset_root| resolved.strip_prefix(asset_root).ok())
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "asset `{id}` at {configured} is not reachable through adapter.asset sources"
                )
            })?;
        if gain_db != 0.0
            && let Some(gains) = &mut gains
        {
            gains.insert(logical.clone(), gain_db);
        }
        ids.insert(id.clone());
        target.insert(id, logical);
    }
    Ok(())
}

fn valid_character_color(color: &str) -> bool {
    color.len() == 7
        && color.starts_with('#')
        && color.as_bytes()[1..]
            .iter()
            .all(|byte| byte.is_ascii_hexdigit())
}

fn parse_character_color(color: &str) -> Rgba {
    let channel = |range| u8::from_str_radix(&color[range], 16).unwrap() as f32 / 255.0;
    Rgba::new(channel(1..3), channel(3..5), channel(5..7), 1.0)
}
