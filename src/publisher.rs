//! Publisher asset-pack and distributable-bundle pipelines.
//!
//! Asset packing writes only compiled Hakutaku content. Bundling remains a
//! separate operation that builds a content-trimmed engine and assembles it
//! with those resources.

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use hakutaku_core::SEGMENT_FILE_EXTENSION;
use hakutaku_pack::{Identity, PackOptions, pack_directory};
use tempfile::{Builder, TempDir, tempdir};

use crate::compiler::build_program;
use crate::runtime::bootstrap::{OpenedProject, open_project};

mod android;
#[path = "../dev/packaging/notices.rs"]
mod notices;

#[cfg(target_os = "macos")]
const VIDEO_FEATURE: &str = "video-native";
#[cfg(not(target_os = "macos"))]
const VIDEO_FEATURE: &str = "video-ffmpeg";

fn project_manifest_error(project: &Path) -> String {
    format!(
        "release packaging requires a project manifest (config.yaml or project.json) at {}",
        project.display()
    )
}

struct PreparedProject {
    _staging: TempDir,
    staged: PathBuf,
    identity: Identity,
    benchmark_map: Option<Vec<u8>>,
    icons: PathBuf,
}

pub fn pack_project(
    project: &Path,
    loader: &keine_loader::LoaderRegistry,
    output: &Path,
) -> Result<()> {
    let output = publisher_output_path(output)?;
    let prepared = prepare_project(project, loader, false)?;
    publish_prepared(&prepared.staged, &prepared.identity, &output, |_| Ok(()))?;
    println!("{}", output.display());
    Ok(())
}

pub fn bundle_project(
    project: &Path,
    loader: &keine_loader::LoaderRegistry,
    output: &Path,
    benchmark: bool,
) -> Result<()> {
    let output = publisher_output_path(output)?;
    let android = env::var("KEINE_BUILD_TARGET").as_deref() == Ok("aarch64-linux-android");
    let prepared = prepare_project(project, loader, benchmark)?;
    let mut features = detect_features(&prepared.staged)?;
    if benchmark {
        crate::runtime::package_benchmark::stage_payload(&prepared.staged)?;
        fs::write(
            prepared
                .staged
                .join("assets")
                .join(crate::ui::performance::source_map::MAP_PATH),
            prepared
                .benchmark_map
                .as_ref()
                .context("benchmark source map missing")?,
        )?;
        if !features.is_empty() {
            features.push(',');
        }
        features.push_str("startup-metrics");
    }
    println!("content features: {features}");
    let runtime_keys = prepared.identity.runtime_key_material()?;
    let key_share_a = prepared._staging.path().join("hakutaku-key-share-a.bin");
    let key_share_b = prepared._staging.path().join("hakutaku-key-share-b.bin");
    let public_key = prepared._staging.path().join("hakutaku-public-key.bin");
    fs::write(&key_share_a, runtime_keys.key_share_a)?;
    fs::write(&key_share_b, runtime_keys.key_share_b)?;
    fs::write(&public_key, runtime_keys.public_key)?;
    if android {
        android::validate_features(&features)?;
        let config = keine_core::config::GameConfig::from_yaml(&fs::read_to_string(
            prepared.staged.join("config.yaml"),
        )?)?;
        publish_prepared(&prepared.staged, &prepared.identity, &output, |assembled| {
            android::assemble(
                assembled,
                project,
                &config,
                &key_share_a,
                &key_share_b,
                &public_key,
                &prepared.icons,
                benchmark,
            )
        })?;
        println!("{}", output.display());
        return Ok(());
    }
    let engine = build_engine(
        &features,
        &key_share_a,
        &key_share_b,
        &public_key,
        benchmark,
        &prepared.icons,
    )?;
    let config = keine_core::config::GameConfig::from_yaml(&fs::read_to_string(
        prepared.staged.join("config.yaml"),
    )?)?;
    publish_prepared(&prepared.staged, &prepared.identity, &output, |assembled| {
        assemble(
            assembled,
            &features,
            &engine,
            benchmark,
            &config,
            &prepared.icons,
            project,
        )?;
        let mut command = Command::new("python3");
        command
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env_remove("KEINE_HAKUTAKU_IDENTITY")
            .env_remove("HAKUTAKU_IDENTITY_BASE64")
            .env_remove("KEINE_HAKUTAKU_KEY_SHARE_A")
            .env_remove("KEINE_HAKUTAKU_KEY_SHARE_B")
            .env_remove("KEINE_HAKUTAKU_PUBLIC_KEY")
            .arg("dev/scripts/package_notices.py")
            .arg(assembled.join("NOTICE"))
            .arg("--append-native");
        if !command
            .status()
            .context("failed to assemble release notices")?
            .success()
        {
            bail!("release notice assembly failed");
        }
        Ok(())
    })?;
    println!("{}", output.display());
    Ok(())
}

fn prepare_project(
    project: &Path,
    loader: &keine_loader::LoaderRegistry,
    benchmark: bool,
) -> Result<PreparedProject> {
    if !project.join("config.yaml").is_file() && !project.join("project.json").is_file() {
        bail!("{}", project_manifest_error(project));
    }
    if !project.is_dir() {
        bail!("project directory does not exist: {}", project.display());
    }
    let staging = tempdir().context("failed to create staging directory")?;
    let source = staging.path().join("source");
    copy_tree(project, &source)?;

    let OpenedProject {
        mut config,
        content,
        ..
    } = open_project(&source, loader)?;
    validate_shipping_identity(&config.project)?;
    let icons = staging.path().join("icons");
    let icon = if config.project.icon.is_empty() {
        keine_media::icons::IconSet::decode(include_bytes!("assets/icons/keine.png"))?
    } else {
        let mount = keine_loader::ContentMount::new(
            keine_loader::ContentBackend::FileSystem(source.canonicalize()?),
            "",
        )?;
        keine_media::icons::IconSet::read(mount.open_file(Path::new(&config.project.icon))?)
            .context("invalid project application icon")?
    };
    icon.write(&icons)?;
    // Source art is publisher metadata, not a runtime media reference.
    config.project.icon.clear();
    println!("release project identity: {}", config.project.id);
    exclude_native_source_media(&config, &content)?;
    validate_shipping_media(&content)?;
    let config_path = source.join("config.yaml");
    if !config_path.is_file() || config.adapter.script.eq_ignore_ascii_case("keine") {
        // Author manifests are excluded from shipping. Materialize resolved
        // aliases for native projects too; otherwise the compiled Program
        // silently falls back to background/<id> and figure/<id> paths.
        let yaml = serialize_config_deterministically(&config)?;
        fs::write(&config_path, yaml)?;
    }

    let languages = loader
        .languages_for_project(&content, &config.adapter.script)
        .context("failed to select script adapter")?;
    let scenes = build_program(&config, &content, &languages)?;
    let benchmark_map = benchmark
        .then(|| crate::ui::performance::source_map::encode(&content.root, &scenes))
        .transpose()?;
    drop(scenes);
    let staged = staging.path().join("project");
    materialize_release_payload(&source, &staged, &config, &content)?;
    if env::var("KEINE_BUILD_TARGET").as_deref() == Ok("aarch64-linux-android") {
        android::validate_features(&detect_features(&staged)?)?;
        android::application_id(&config.project)?;
    }
    // Do not create or load publisher secrets until every project-owned
    // validation and compilation step has succeeded.
    let identity = load_or_create_identity(project)?;
    Ok(PreparedProject {
        _staging: staging,
        staged,
        identity,
        benchmark_map,
        icons,
    })
}

fn materialize_release_payload(
    source: &Path,
    output: &Path,
    config: &keine_core::config::GameConfig,
    content: &keine_loader::ContentProject,
) -> Result<()> {
    let exclusions = release_asset_exclusions(config, content)?;
    let source = source
        .canonicalize()
        .with_context(|| format!("failed to resolve release source {}", source.display()))?;
    fs::create_dir_all(output)?;
    copy_required_release_file(&source, output, Path::new("config.yaml"))?;
    copy_required_release_file(&source, output, Path::new(".keine/compiled/program.bin"))?;

    if let Some(defaults) = content.initial_state()?.encode_for_package()? {
        fs::write(
            output.join(keine_loader::ProjectInitialState::PACKAGE_PATH),
            defaults,
        )
        .context("failed to stage project variable defaults")?;
    }

    for mount in content.asset_mounts() {
        let asset_root = mount
            .filesystem_root()
            .context("release asset mounts must be filesystem-backed")?;
        if !asset_root.exists() {
            continue;
        }
        let asset_root = asset_root.canonicalize().with_context(|| {
            format!(
                "failed to resolve release asset mount {}",
                asset_root.display()
            )
        })?;
        let relative = asset_root.strip_prefix(&source).with_context(|| {
            format!(
                "release asset mount {} escaped staged project {}",
                asset_root.display(),
                source.display()
            )
        })?;
        if relative.as_os_str().is_empty() {
            bail!(
                "release asset mount cannot cover the complete project root; runtime assets and author sources must have separate paths"
            );
        }
        copy_runtime_assets(
            &asset_root,
            &output.join(relative),
            exclusions,
            Path::new(""),
        )?;
    }
    Ok(())
}

fn release_asset_exclusions(
    config: &keine_core::config::GameConfig,
    content: &keine_loader::ContentProject,
) -> Result<&'static [&'static str]> {
    if let Some(adapter) = content.project_adapter() {
        return content.release_asset_exclusions().with_context(|| {
            format!("release source exclusion is not defined for project adapter {adapter:?}")
        });
    }
    if ["keine", "webgal"]
        .iter()
        .any(|name| config.adapter.script.eq_ignore_ascii_case(name))
    {
        return Ok(&[]);
    }
    bail!(
        "release source exclusion is not defined for script adapter {:?}",
        config.adapter.script
    )
}

fn copy_required_release_file(source: &Path, output: &Path, relative: &Path) -> Result<()> {
    let from = source.join(relative);
    if !from.is_file() {
        bail!("release payload is missing required {}", relative.display());
    }
    let to = output.join(relative);
    let parent = to.parent().context("required release file has no parent")?;
    fs::create_dir_all(parent)?;
    fs::copy(&from, &to).with_context(|| {
        format!(
            "failed to copy required release file {} to {}",
            from.display(),
            to.display()
        )
    })?;
    Ok(())
}

fn copy_runtime_assets(from: &Path, to: &Path, exclusions: &[&str], relative: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let relative = relative.join(&name);
        if file_type.is_symlink() {
            bail!(
                "release projects cannot contain symbolic links: {}",
                entry.path().display()
            );
        }
        if (file_type.is_dir() && is_ignored_directory(&name_text))
            || (!file_type.is_dir() && is_ignored_file(&name_text))
            || exclusions.iter().any(|path| relative == Path::new(path))
        {
            continue;
        }
        let target = to.join(&name);
        if file_type.is_dir() {
            copy_runtime_assets(&entry.path(), &target, exclusions, &relative)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            bail!(
                "release projects cannot contain special files: {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn serialize_config_deterministically(config: &keine_core::config::GameConfig) -> Result<String> {
    let mut value = noyalib::to_value(config)
        .context("failed to serialize the project config to YAML values")?;
    sort_yaml_mappings(&mut value);
    noyalib::to_string_value(&value).context("failed to serialize the project config to YAML")
}

fn sort_yaml_mappings(value: &mut noyalib::Value) {
    match value {
        noyalib::Value::Sequence(sequence) => {
            for value in sequence {
                sort_yaml_mappings(value);
            }
        }
        noyalib::Value::Mapping(mapping) => {
            for (_, value) in mapping.iter_mut() {
                sort_yaml_mappings(value);
            }
            mapping.sort_keys();
        }
        noyalib::Value::Tagged(tagged) => sort_yaml_mappings(tagged.value_mut()),
        _ => {}
    }
}

fn validate_shipping_identity(project: &keine_core::config::ProjectMetadata) -> Result<()> {
    if project.valid_id().is_none() {
        bail!(
            "release packaging requires project.id to be a lowercase ASCII slug (letters, digits and hyphens; maximum 64 bytes); got {:?}",
            project.id
        );
    }
    if project.application_identifier().is_none() {
        bail!(
            "project.bundle_identifier must be a valid reverse-DNS identifier, or be omitted to derive one from project.id"
        );
    }
    Ok(())
}

/// This operates only on the publisher's temporary source copy. Native IDs
/// resolve through the manifest; retained unregistered originals are author data.
fn exclude_native_source_media(
    config: &keine_core::config::GameConfig,
    content: &keine_loader::ContentProject,
) -> Result<()> {
    if !config.adapter.script.eq_ignore_ascii_case("keine") {
        return Ok(());
    }
    let manifest = keine_core::config::EiyashouAssetManifest::from_yaml(&fs::read_to_string(
        content.root.join(&config.script.assets),
    )?)
    .context("invalid native asset manifest")?;
    let mut registered = [
        manifest.backgrounds,
        manifest.figures,
        manifest.voices,
        manifest.bgm,
        manifest.effects,
        manifest.videos,
        manifest.particles,
        manifest.luts,
    ]
    .into_iter()
    .flat_map(|entries| entries.into_values())
    .map(|entry| content.root.join(entry.path()).canonicalize())
    .collect::<std::io::Result<std::collections::HashSet<_>>>()?;
    // LUTs are configured separately; their files still require shipping validation.
    for root in content
        .asset_mounts()
        .into_iter()
        .filter_map(|mount| mount.filesystem_root())
    {
        for path in config.assets.luts.values() {
            if let Ok(path) = root.join(path).canonicalize() {
                registered.insert(path);
            }
        }
    }
    for root in content
        .asset_mounts()
        .into_iter()
        .filter_map(|mount| mount.filesystem_root())
    {
        for file in walk_files(&root)? {
            let extension = file
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let author_media = matches!(
                extension.as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "bmp"
                    | "tif"
                    | "tiff"
                    | "gif"
                    | "wav"
                    | "wave"
                    | "mp3"
                    | "ogg"
                    | "oga"
                    | "spx"
                    | "flac"
                    | "aac"
                    | "m4a"
                    | "mov"
                    | "webm"
                    | "mkv"
                    | "m4v"
                    | "unmapped"
            );
            if author_media && !registered.contains(&file.canonicalize()?) {
                fs::remove_file(file)?;
            }
        }
    }
    Ok(())
}

fn validate_shipping_media(content: &keine_loader::ContentProject) -> Result<()> {
    let mut violations = Vec::new();
    for root in content
        .asset_mounts()
        .into_iter()
        .filter_map(|mount| mount.filesystem_root())
    {
        for file in walk_files(&root)? {
            let Some(kind) = noncanonical_shipping_media(&file) else {
                continue;
            };
            let path = file.strip_prefix(&content.root).unwrap_or(&file);
            violations.push((path.to_owned(), kind));
        }
    }
    violations.sort_unstable();
    violations.dedup();
    if violations.is_empty() {
        return Ok(());
    }

    for (path, kind) in violations.iter().take(16) {
        eprintln!(
            "error: non-canonical {kind} shipping resource: {}",
            path.display()
        );
    }
    if violations.len() > 16 {
        eprintln!(
            "error: and {} more non-canonical resource(s)",
            violations.len() - 16
        );
    }
    bail!(
        "release resources must use WebP images and Ogg Opus (.opus) standalone audio; convert the files first, then migrate their references with `cargo remap <project> png=webp jpg=webp jpeg=webp wav=opus mp3=opus ogg=opus flac=opus -y` before packing"
    )
}

fn noncanonical_shipping_media(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" => Some("image"),
        "wav" | "wave" | "mp3" | "ogg" | "oga" | "spx" | "flac" => Some("standalone audio"),
        _ => None,
    }
}

fn publish_prepared(
    staged: &Path,
    identity: &Identity,
    output: &Path,
    finish: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let output_parent = output.parent().context("publisher output has no parent")?;
    fs::create_dir_all(output_parent)?;
    let assembled = Builder::new()
        .prefix(".keine-publisher-")
        .tempdir_in(output_parent)
        .context("failed to create publisher assembly directory")?;
    seed_previous_release(output, assembled.path())?;
    pack_staging(staged, assembled.path(), identity)?;
    finish(assembled.path())?;
    publish_directory(assembled, output)?;
    Ok(())
}

fn load_or_create_identity(project: &Path) -> Result<Identity> {
    if let Some(path) = env::var_os("KEINE_HAKUTAKU_IDENTITY") {
        return load_or_create_identity_at(Path::new(&path));
    }
    default_identity(project)
}

fn default_identity(project: &Path) -> Result<Identity> {
    let path = project.join(".keine/publisher.key");
    let legacy = project.join(".keine/publisher.hakutaku-key");
    if !path.exists() && legacy.is_file() {
        let identity =
            Identity::load(&legacy).context("failed to load the previous publisher identity")?;
        // Identity::save publishes exclusively: never overwrite an identity
        // created concurrently, and retain the old copy if publishing fails.
        identity
            .save(&path)
            .context("failed to migrate the publisher identity file name")?;
        if let Err(error) = fs::remove_file(&legacy) {
            eprintln!("warning: publisher.key installed; old identity cleanup failed: {error}");
        }
        return Identity::load(&path).context("failed to load the migrated publisher identity");
    }
    load_or_create_identity_at(&path)
}

fn load_or_create_identity_at(path: &Path) -> Result<Identity> {
    if path.is_file() {
        return Identity::load(path)
            .with_context(|| format!("failed to load publisher identity {}", path.display()));
    }
    let parent = path.parent().context("publisher identity has no parent")?;
    fs::create_dir_all(parent)?;
    let identity = Identity::generate()?;
    identity
        .save(path)
        .with_context(|| format!("failed to save publisher identity {}", path.display()))?;
    println!("created publisher identity: {}", path.display());
    Ok(identity)
}

fn publisher_output_path(output: &Path) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in output.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => relative.push(part),
            _ => bail!(
                "publisher output must be a relative child of target/: {}",
                output.display()
            ),
        }
    }
    let mut components = relative.components();
    let below_target = components.next() == Some(Component::Normal("target".as_ref()));
    let first_directory = components.next();
    if !below_target || first_directory.is_none() {
        bail!(
            "publisher output must be a named directory below target/, not {}",
            output.display()
        );
    }
    if matches!(
        first_directory,
        Some(Component::Normal(name))
            if matches!(
                name.to_str(),
                Some("debug" | "release" | "package-runner" | "publisher-runner" | "runner")
            )
    ) {
        bail!(
            "publisher output overlaps a Cargo build directory: {}",
            output.display()
        );
    }
    Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join(relative))
}

fn publish_directory(assembled: TempDir, output: &Path) -> Result<()> {
    let parent = output.parent().context("release output has no parent")?;
    let name = output
        .file_name()
        .context("release output has no directory name")?
        .to_string_lossy();
    let backup = parent.join(format!(".{name}.backup-{}", std::process::id()));
    if backup.exists() {
        bail!(
            "stale release backup blocks publication: {}",
            backup.display()
        );
    }

    let had_previous = output.exists();
    if had_previous {
        if !output.is_dir() {
            bail!("release output is not a directory: {}", output.display());
        }
        fs::rename(output, &backup)
            .with_context(|| format!("failed to preserve {}", output.display()))?;
    }
    let assembled = assembled.keep();
    if let Err(error) = fs::rename(&assembled, output) {
        let _ = fs::remove_dir_all(&assembled);
        if had_previous && let Err(restore_error) = fs::rename(&backup, output) {
            return Err(anyhow::anyhow!(error)).context(format!(
                "failed to publish {}; restoring the previous release also failed: {restore_error}; it remains at {}",
                output.display(),
                backup.display()
            ));
        }
        return Err(error).with_context(|| format!("failed to publish {}", output.display()));
    }
    if had_previous {
        cleanup_old_release_after_commit(&backup);
    }
    Ok(())
}

fn cleanup_old_release_after_commit(backup: &Path) {
    if let Err(error) = fs::remove_dir_all(backup) {
        eprintln!(
            "warning: release committed, but the previous release could not be removed from {}: {error}",
            backup.display()
        );
    }
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_symlink() {
            bail!(
                "release projects cannot contain symbolic links: {}",
                entry.path().display()
            );
        }
        if (file_type.is_dir() && is_ignored_directory(&name))
            || (!file_type.is_dir() && is_ignored_file(&name))
        {
            continue;
        }
        let target = to.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            bail!(
                "release projects cannot contain special files: {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn is_ignored_directory(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "saves" | "imported_assets" | ".keine"
    )
}

fn is_ignored_file(name: &str) -> bool {
    name == ".DS_Store" || name.ends_with(".meta")
}

/// Canonical shipping feature set: embedded/project Opus plus the selected
/// platform video backend when the project contains a video container.
fn detect_features(project: &Path) -> Result<String> {
    let mut video = false;
    for file in walk_files(project)? {
        let lower = file.to_string_lossy().to_ascii_lowercase();
        let extension = lower.rsplit('.').next().unwrap_or("");
        match extension {
            "mp4" | "m4v" | "mov" | "webm" | "mkv" => video = true,
            _ => {}
        }
    }
    let mut features = vec!["ui-sounds".to_owned()];
    if video {
        features.push(VIDEO_FEATURE.to_owned());
    }
    Ok(features.join(","))
}

fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    // Resource-free projects may omit the asset directory. Registered missing
    // files are still rejected by compilation and manifest validation.
    if !root.try_exists()? {
        return Ok(files);
    }
    collect_files(root, &mut files)?;
    Ok(files)
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// Content-trimmed release engine build, reusing the repo's default target
/// directory so the same binary the user develops with is rebuilt.
fn build_engine(
    features: &str,
    key_share_a: &Path,
    key_share_b: &Path,
    public_key: &Path,
    benchmark: bool,
    icons: &Path,
) -> Result<PathBuf> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    // Native samplers must be able to attach to benchmark engines.
    let mut all_features = if benchmark {
        String::new()
    } else {
        String::from("hardened")
    };
    if !features.is_empty() {
        if !all_features.is_empty() {
            all_features.push(',');
        }
        all_features.push_str(features);
    }
    command
        .current_dir(repo_root)
        .args([
            "build",
            "--profile",
            engine_profile(benchmark),
            "--locked",
            "--no-default-features",
        ])
        .args(["--features", &all_features])
        .arg("--target-dir")
        .arg(repo_root.join("target"));
    configure_engine_environment(&mut command, key_share_a, key_share_b, public_key);
    command.env("KEINE_APP_ICON_DIR", icons);
    #[cfg(windows)]
    command.env("KEINE_WINDOWS_BUNDLE", "1");
    let build_target = env::var("KEINE_BUILD_TARGET")
        .ok()
        .filter(|target| !target.is_empty());
    if let Some(target) = build_target.as_deref() {
        command.args(["--target", target]);
    }
    #[cfg(target_os = "linux")]
    if has_feature(features, "video-ffmpeg") {
        configure_linux_bundle_rpath(&mut command);
    }
    let status = command.status().context("failed to run cargo build")?;
    if !status.success() {
        bail!("engine build failed with status {status}");
    }
    let release = build_target.map_or_else(
        || repo_root.join("target").join(engine_profile(benchmark)),
        |target| {
            repo_root
                .join("target")
                .join(target)
                .join(engine_profile(benchmark))
        },
    );
    Ok(release.join(format!("keine{}", env::consts::EXE_SUFFIX)))
}

fn engine_profile(benchmark: bool) -> &'static str {
    if benchmark { "profiling" } else { "release" }
}

#[cfg(any(target_os = "linux", test))]
fn configure_linux_bundle_rpath(command: &mut Command) {
    const LINKER_FLAG: &str = "link-arg=-Wl,--disable-new-dtags,-rpath,$ORIGIN/lib";
    if let Some(mut flags) = env::var_os("CARGO_ENCODED_RUSTFLAGS") {
        if !flags.is_empty() {
            flags.push("\u{1f}");
        }
        flags.push("-C\u{1f}");
        flags.push(LINKER_FLAG);
        command.env("CARGO_ENCODED_RUSTFLAGS", flags);
        return;
    }
    let mut flags = env::var_os("RUSTFLAGS").unwrap_or_default();
    if !flags.is_empty() {
        flags.push(" ");
    }
    flags.push("-C ");
    flags.push(LINKER_FLAG);
    command.env("RUSTFLAGS", flags);
}

fn configure_engine_environment(
    command: &mut Command,
    key_share_a: &Path,
    key_share_b: &Path,
    public_key: &Path,
) {
    // The publisher identity signs the archive in this process. The nested
    // Cargo build only needs the derived runtime shares embedded by loader's
    // build script, so do not expose the signing key to dependencies/build.rs.
    command
        .env_remove("HAKUTAKU_IDENTITY_BASE64")
        .env_remove("KEINE_HAKUTAKU_IDENTITY")
        .env("KEINE_HAKUTAKU_KEY_SHARE_A", key_share_a)
        .env("KEINE_HAKUTAKU_KEY_SHARE_B", key_share_b)
        .env("KEINE_HAKUTAKU_PUBLIC_KEY", public_key);
}

fn pack_staging(staged: &Path, output: &Path, identity: &Identity) -> Result<()> {
    let mut options = PackOptions::new(staged, output);
    if let Some(floor) = env::var_os("KEINE_HAKUTAKU_RELEASE_FLOOR") {
        options.release_sequence_floor = floor
            .to_str()
            .context("KEINE_HAKUTAKU_RELEASE_FLOOR must be a positive integer")?
            .parse()
            .context("KEINE_HAKUTAKU_RELEASE_FLOOR must be a positive integer")?;
    }
    pack_directory(&options, identity)
        .context("Hakutaku v2 pack failed; v1 releases require a fresh output directory")?;
    Ok(())
}

fn seed_previous_release(previous: &Path, assembled: &Path) -> Result<()> {
    let snapshot = previous.join("game.haku");
    if !snapshot.is_file() {
        return Ok(());
    }
    fs::create_dir_all(assembled.join("data"))?;
    link_or_copy(&snapshot, &assembled.join("game.haku"))?;
    let data = previous.join("data");
    if data.is_dir() {
        for entry in fs::read_dir(data)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file()
                && Path::new(&name)
                    .extension()
                    .and_then(|value| value.to_str())
                    == Some(SEGMENT_FILE_EXTENSION)
            {
                link_or_copy(&entry.path(), &assembled.join("data").join(name))?;
            }
        }
    }
    Ok(())
}

fn link_or_copy(source: &Path, target: &Path) -> Result<()> {
    if fs::hard_link(source, target).is_err() {
        fs::copy(source, target)?;
    }
    Ok(())
}

fn assemble(
    output: &Path,
    _features: &str,
    engine: &Path,
    benchmark: bool,
    config: &keine_core::config::GameConfig,
    _icons: &Path,
    project: &Path,
) -> Result<()> {
    let mut text = notices::BASE.to_owned();
    if let Some(license) = notices::game(project)? {
        notices::append(&mut text, "GAME-LICENSE", &license);
    }
    fs::write(output.join("NOTICE"), text)?;
    #[cfg(windows)]
    {
        fs::copy(engine, output.join("keine.exe"))?;
        if has_feature(_features, "video-ffmpeg") {
            bundle_ffmpeg_runtime(output)?;
        }
    }
    #[cfg(not(windows))]
    {
        fs::copy(engine, output.join("keine"))?;
        #[cfg(target_os = "linux")]
        if has_feature(_features, "video-ffmpeg") {
            bundle_linux_runtime(output, engine)?;
        }
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(output.join("keine"), fs::Permissions::from_mode(0o755))?;
        }
    }
    #[cfg(target_os = "macos")]
    fs::copy(_icons.join("keine.icns"), output.join("keine.icns"))?;
    #[cfg(target_os = "linux")]
    {
        // The window icon is embedded on every platform. Only the Linux
        // desktop launcher installer needs an external PNG.
        fs::copy(_icons.join("keine-512.png"), output.join("keine.png"))?;
        fs::write(
            output.join("install-desktop.py"),
            include_str!("../dev/scripts/install-desktop.py"),
        )?;
        fs::write(
            output.join("DESKTOP.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "id": config.project.application_identifier().unwrap_or_else(|| "moe.maincore.keine".into()),
                "name": config.title, "executable": "keine", "category": "Game",
            }))?,
        )?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = config;
    if benchmark {
        let auxiliary = output.join("lib");
        fs::create_dir_all(&auxiliary)?;
        fs::write(auxiliary.join(crate::runtime::BENCHMARK_MARKER), b"7\n")?;
        fs::write(output.join("BENCHMARK.txt"), BENCHMARK_README)?;
        fs::write(
            auxiliary.join("profile-runtime.py"),
            include_str!("../tests/bench/runtime/profile-runtime.py"),
        )?;
        // Keep all auxiliary libraries/tools/symbols under the single lib/.
        #[cfg(windows)]
        fs::copy(engine.with_extension("pdb"), auxiliary.join("keine.pdb"))
            .context("benchmark engine debug symbols missing")?;
        #[cfg(target_os = "macos")]
        {
            let symbols = engine.with_extension("dSYM");
            if symbols.is_dir() {
                copy_tree(&symbols, &auxiliary.join("keine.dSYM"))?;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn bundle_ffmpeg_runtime(output: &Path) -> Result<()> {
    let status = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("dev/scripts/package_windows.py"))
        .arg(output)
        .status()
        .context("failed to package the Windows private runtime assembly")?;
    if !status.success() {
        bail!("Windows runtime assembly packaging failed");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn bundle_linux_runtime(output: &Path, engine: &Path) -> Result<()> {
    use std::collections::{HashSet, VecDeque};

    let lib_dir = output.join("lib");
    fs::create_dir_all(&lib_dir)?;
    let mut queue = VecDeque::from([engine.to_owned()]);
    let mut visited = HashSet::new();
    let mut copied = 0;
    while let Some(binary) = queue.pop_front() {
        for library in linked_libraries(&binary)? {
            let name = library
                .file_name()
                .context("linked library path has no file name")?
                .to_owned();
            let canonical = library.canonicalize().unwrap_or(library);
            if is_linux_abi_library(&canonical) {
                continue;
            }
            let bundled = lib_dir.join(name);
            if !bundled.exists() {
                fs::copy(&canonical, bundled)?;
                copied += 1;
            }
            if visited.insert(canonical.clone()) {
                queue.push_back(canonical);
            }
        }
    }
    if copied == 0 {
        bail!("Linux video runtime has no dynamic libraries to bundle");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linked_libraries(binary: &Path) -> Result<Vec<PathBuf>> {
    let output = Command::new("ldd")
        .arg(binary)
        .output()
        .with_context(|| format!("failed to inspect {} with ldd", binary.display()))?;
    if !output.status.success() {
        bail!("ldd failed for {}", binary.display());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.lines().any(|line| line.contains("=> not found")) {
        bail!(
            "{} has an unresolved dynamic dependency:\n{stdout}",
            binary.display()
        );
    }
    Ok(parse_ldd(&stdout))
}

#[cfg(any(target_os = "linux", test))]
fn parse_ldd(output: &str) -> Vec<PathBuf> {
    output
        .lines()
        .filter_map(|line| {
            let dependency = line
                .split_once("=>")
                .map_or(line, |(_, target)| target)
                .split_whitespace()
                .next()?;
            dependency
                .starts_with('/')
                .then(|| PathBuf::from(dependency))
        })
        .collect()
}

#[cfg(any(target_os = "linux", test))]
fn is_linux_abi_library(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    [
        "ld-linux",
        "libc.so",
        "libdl.so",
        "libm.so",
        "libpthread.so",
        "librt.so",
        "libmvec.so",
        "libresolv.so",
        "libnss_",
        "libanl.so",
        "libutil.so",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

#[cfg(any(windows, target_os = "linux", test))]
fn has_feature(features: &str, wanted: &str) -> bool {
    features.split(',').any(|feature| feature == wanted)
}

const BENCHMARK_README: &str = r"Kēne performance benchmark

Windows: double-click keine.exe. macOS/Linux: run ./keine in a terminal.
The self-running suite writes keine-benchmark-report.txt beside the executable.
No Python installation is needed for this suite.

The report includes startup, normal runtime sleep/wake, continuous opening
composition, camera decomposition, native effects, particles, media, UI panels,
daily/stress timelines, 720p/1080p/fullscreen, and warm Hakutaku/cache I/O.
Missing or failed required workloads make the suite INCOMPLETE and return failure.
The partial report is retained. The default fixture is native-benchmark.
UPDATE lines are schedule wall time, not exclusive function CPU time.
HOTSPOT lines rank controlled deltas and include rerun commands. Use separate
platform stack captures to locate functions; unavailable GPU timing is explicit.
RAWFRAME rows retain all frame fields: scene, next cursor, source line, update
to render latency, refresh budget, focus, surface size, and exclusion reason.
Render submission intervals are not display presentation or proof of drops.
Unavailable GPU timing is reported as unavailable, never zero.

For source-attributed JSON and native call stacks, install Python 3 and run:
  python3 lib/profile-runtime.py --output capture --seconds 30 --mode continuous
Add --scene ID --cursor N or --timeline ID to target authored work.
To convert the suite report without rerunning:
  python3 lib/profile-runtime.py --report keine-benchmark-report.txt --output report-json
For undisturbed comparisons add --stacks off; sample stacks in a separate run.
Normal runtime mode is the script default and opens a visible window. Leave it
focused when measuring active frames. Deliberate idle sleep is excluded from FPS.
macOS uses sample; Linux uses perf if installed and permitted. Windows automatic
native stack collection is unavailable; frame, process and render metrics work.
Symbols are retained with release optimization. Native tools may need platform
permissions, and stack sampling perturbs measurements. No bundled sampler exists.
Benchmark packages omit anti-debug hardening; use temporary test identities.

The encrypted deterministic 204.2 MiB stress payload measures package I/O,
not codec decoding or physical disk speed. Operating-system/drive caches are
not forcibly cold. GPU shader analysis may require platform GPU tools.
Persistence is disabled. Keep the executable, game.haku, data/ and lib/ together.
Send the report and, if captured, the capture directory.
";

#[cfg(test)]
mod tests {
    use super::*;
    use hakutaku_core::OpenPolicy;
    use keine_core::config::GameConfig;
    use keine_loader::HakutakuArchive;
    use keine_loader::compiled::{IR_SCHEMA_VERSION, decode};

    fn write_config_project(root: &Path, id: &str, script_adapter: &str) {
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(root.join("assets/runtime.webp"), b"runtime asset").unwrap();
        let mut config = keine_core::config::GameConfig::default();
        config.project.id = id.to_owned();
        config.adapter.script = script_adapter.to_owned();
        if script_adapter == "keine" {
            fs::write(root.join("assets.yaml"), "{}\n").unwrap();
            fs::write(root.join("characters.yaml"), "{}\n").unwrap();
        }
        fs::write(
            root.join("config.yaml"),
            noyalib::to_string(&config).unwrap(),
        )
        .unwrap();
    }

    fn publish_test_archive(project: &Path) -> HakutakuArchive {
        let output = project.parent().unwrap().join(format!(
            "{}-release",
            project.file_name().unwrap().to_string_lossy()
        ));
        let prepared =
            prepare_project(project, &keine_loader::LoaderRegistry::default(), false).unwrap();
        publish_prepared(&prepared.staged, &prepared.identity, &output, |_| Ok(())).unwrap();
        HakutakuArchive::open_with_keys(
            &output.join("game.haku"),
            prepared.identity.root_key(),
            prepared.identity.public_key(),
            OpenPolicy::TrustFirstRelease,
        )
        .unwrap()
    }

    #[test]
    fn project_icon_is_derived_without_mutating_source_and_invalid_path_creates_no_identity() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("source");
        copy_tree(Path::new("tests/fixtures/native-smoke"), &project).unwrap();
        let path = project.join("config.yaml");
        let mut config = GameConfig::from_yaml(&fs::read_to_string(&path).unwrap()).unwrap();
        config.project.icon = "app.png".into();
        let source = include_bytes!("assets/icons/keine-256.png");
        fs::write(project.join("app.png"), source).unwrap();
        fs::write(&path, serialize_config_deterministically(&config).unwrap()).unwrap();
        let original = fs::read(&path).unwrap();
        let prepared =
            prepare_project(&project, &keine_loader::LoaderRegistry::default(), false).unwrap();
        assert!(prepared.icons.join("keine.ico").is_file());
        assert!(
            prepared
                .icons
                .join("android/mipmap-anydpi-v26/ic_launcher.xml")
                .is_file()
        );
        let staged = GameConfig::from_yaml(
            &fs::read_to_string(prepared.staged.join("config.yaml")).unwrap(),
        )
        .unwrap();
        assert!(staged.project.icon.is_empty());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read(project.join("app.png")).unwrap(), source);

        let invalid = temp.path().join("invalid");
        copy_tree(Path::new("tests/fixtures/native-smoke"), &invalid).unwrap();
        config.project.icon = "../source/app.png".into();
        fs::write(
            invalid.join("config.yaml"),
            serialize_config_deterministically(&config).unwrap(),
        )
        .unwrap();
        assert!(
            prepare_project(&invalid, &keine_loader::LoaderRegistry::default(), false).is_err()
        );
        assert!(!invalid.join(".keine").exists());
    }

    #[test]
    fn resource_free_benchmark_preserves_source_map_without_author_scripts() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("source");
        copy_tree(Path::new("tests/fixtures/native-smoke"), &project).unwrap();
        assert!(!project.join("assets").exists());
        let prepared =
            prepare_project(&project, &keine_loader::LoaderRegistry::default(), true).unwrap();
        assert!(
            prepared
                .benchmark_map
                .as_ref()
                .is_some_and(|map| !map.is_empty())
        );
        assert!(!prepared.staged.join("scripts").exists());
        assert!(
            prepared
                .staged
                .join(".keine/compiled/program.bin")
                .is_file()
        );
    }

    fn archive_files(archive: &HakutakuArchive) -> Vec<PathBuf> {
        fn visit(archive: &HakutakuArchive, directory: &Path, files: &mut Vec<PathBuf>) {
            for entry in archive.read_directory(directory) {
                if archive.contains_file(&entry) {
                    files.push(entry);
                } else if archive.is_directory(&entry) {
                    visit(archive, &entry, files);
                }
            }
        }

        let mut files = Vec::new();
        visit(archive, Path::new(""), &mut files);
        files.sort();
        files
    }

    fn assert_compiled_release(archive: &HakutakuArchive) {
        assert_compiled_release_with_defaults(archive, &Default::default());
    }

    fn assert_compiled_release_with_defaults(
        archive: &HakutakuArchive,
        defaults: &keine_loader::ProjectInitialState,
    ) {
        let mut expected = vec![
            PathBuf::from(".keine/compiled/program.bin"),
            PathBuf::from("assets/runtime.webp"),
            PathBuf::from("config.yaml"),
        ];
        if defaults != &Default::default() {
            expected.insert(
                0,
                PathBuf::from(keine_loader::ProjectInitialState::PACKAGE_PATH),
            );
        }
        assert_eq!(archive_files(archive), expected);
        let opened = keine_loader::open_hakutaku_archive(archive.clone()).unwrap();
        assert_eq!(&opened.content.initial_state().unwrap(), defaults);
        let program = archive
            .read(Path::new(".keine/compiled/program.bin"))
            .unwrap();
        let decoded = decode(&program, IR_SCHEMA_VERSION).unwrap();
        assert!(!decoded.scenes.is_empty());
        let config = archive.read(Path::new("config.yaml")).unwrap();
        let config =
            keine_core::config::GameConfig::from_yaml(std::str::from_utf8(&config).unwrap())
                .unwrap();
        let content = keine_loader::load_hakutaku_project_from_archive(
            archive.clone(),
            &config.adapter.asset,
        )
        .unwrap();
        assert!(content.contains_asset(Path::new("runtime.webp")));
    }

    #[test]
    fn webgal_release_contains_only_compiled_program_config_and_runtime_assets() {
        let root = tempdir().unwrap();
        let project = root.path().join("webgal");
        write_config_project(&project, "release-webgal", "webgal");
        fs::write(
            project.join("scripts/start.txt"),
            "comment:author source;\n",
        )
        .unwrap();
        fs::write(project.join("author-notes.txt"), "editor-only notes").unwrap();

        let archive = publish_test_archive(&project);

        assert_compiled_release(&archive);
    }

    #[test]
    fn native_release_contains_only_compiled_program_config_and_runtime_assets() {
        let root = tempdir().unwrap();
        let project = root.path().join("native");
        write_config_project(&project, "release-native", "keine");
        fs::write(
            project.join("scripts/start.shou"),
            "scene start { \"Hello\" }",
        )
        .unwrap();
        fs::write(project.join("author-notes.md"), "editor-only notes").unwrap();

        let archive = publish_test_archive(&project);

        assert_compiled_release(&archive);
    }

    #[test]
    fn native_release_materializes_manifest_aliases_without_touching_author_files() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("native");
        write_config_project(&project, "release-aliases", "keine");
        let config_before = fs::read(project.join("config.yaml")).unwrap();
        let manifest = "backgrounds:\n  room: assets/runtime.webp\nfigures:\n  hero: assets/runtime.webp\nluts:\n  grade: assets/runtime.webp\n";
        fs::write(project.join("assets.yaml"), manifest).unwrap();
        fs::write(project.join("scripts/start.shou"), "scene start { background(room), sprite(hero, hero), camera.effect(all, lut_preset: grade, lut_intensity: 0.2), \"Hello\" }").unwrap();
        let archive = publish_test_archive(&project);
        assert_compiled_release(&archive);
        let config = archive.read(Path::new("config.yaml")).unwrap();
        let config =
            keine_core::config::GameConfig::from_yaml(std::str::from_utf8(&config).unwrap())
                .unwrap();
        for path in [
            config.bg_path("room"),
            config.figure_path("hero"),
            config.lut_path("grade"),
        ] {
            assert_eq!(path, "runtime.webp");
            assert!(archive.contains_file(&Path::new("assets").join(path)));
        }
        assert_eq!(
            fs::read(project.join("config.yaml")).unwrap(),
            config_before
        );
        assert_eq!(
            fs::read_to_string(project.join("assets.yaml")).unwrap(),
            manifest
        );
    }

    #[test]
    fn native_release_excludes_retained_originals_but_rejects_registered_compatibility_media() {
        let root = tempdir().unwrap();
        let project = root.path().join("native");
        write_config_project(&project, "release-converted", "keine");
        fs::write(
            project.join("scripts/start.shou"),
            "scene start { \"Hello\" }",
        )
        .unwrap();
        fs::write(project.join("assets/original.png"), b"read-only source").unwrap();
        fs::write(project.join("assets/original.wav"), b"read-only audio").unwrap();
        fs::write(project.join("assets/retained.webp.unmapped"), b"unmapped").unwrap();
        fs::write(
            project.join("assets.yaml"),
            "backgrounds:\n  room: assets/runtime.webp\n",
        )
        .unwrap();
        let archive = publish_test_archive(&project);
        assert_compiled_release(&archive);
        assert_eq!(
            fs::read(project.join("assets/original.png")).unwrap(),
            b"read-only source"
        );
        assert_eq!(
            fs::read(project.join("assets/original.wav")).unwrap(),
            b"read-only audio"
        );
        fs::write(
            project.join("assets.yaml"),
            "backgrounds:\n  room: assets/original.png\n",
        )
        .unwrap();
        let error = match prepare_project(&project, &keine_loader::LoaderRegistry::default(), false)
        {
            Ok(_) => panic!("registered PNG must not ship"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("release resources must use WebP"),
            "{error:#}"
        );
    }

    #[test]
    fn letsgal_release_excludes_the_complete_editor_project() {
        let root = tempdir().unwrap();
        let project = root.path().join("letsgal");
        fs::create_dir_all(project.join("assets")).unwrap();
        fs::create_dir_all(project.join("chapters")).unwrap();
        fs::create_dir_all(project.join(".studio")).unwrap();
        fs::create_dir_all(project.join("extensions/author.plugin")).unwrap();
        fs::write(project.join("assets/runtime.webp"), b"runtime asset").unwrap();
        fs::write(
            project.join("assets/.manifest.json"),
            r#"{"version":1,"entries":{}}"#,
        )
        .unwrap();
        fs::write(
            project.join("project.json"),
            r#"{"id":"release-letsgal","name":"Release","engineVersion":"1.20.0","chapterOrder":["Start"],"resolution":{"width":1920,"height":1080},"keine":{"projectId":"release-letsgal"}}"#,
        )
        .unwrap();
        fs::write(
            project.join("chapters/Start.json"),
            r#"{"id":"chapter-start","name":"Start","fragments":[{"id":"opening","name":"Opening","blocks":[{"type":"narration","content":[{"type":"text","text":"Hello"}],"props":{}}]}]}"#,
        )
        .unwrap();
        fs::write(project.join("characters.json"), "{}").unwrap();
        fs::write(project.join("scenes.json"), "{}").unwrap();
        fs::write(project.join("project.variables.json"), r#"{"variables":[{"name":"score","type":"number","defaultValue":5,"persistence":"slot"},{"name":"name","type":"string","defaultValue":"Rin","persistence":"session"},{"name":"ending","type":"bool","defaultValue":true,"persistence":"shared"}]}"#).unwrap();
        fs::write(project.join(".studio/state.json"), "{}").unwrap();
        fs::write(project.join("extensions/author.plugin/config.json"), "{}").unwrap();

        let source = open_project(&project, &keine_loader::LoaderRegistry::default()).unwrap();
        let defaults = source.content.initial_state().unwrap();
        assert_eq!(defaults.variables["score"], keine_core::Value::Int(5));
        assert_eq!(
            defaults.session_variables["name"],
            keine_core::Value::Str("Rin".into())
        );
        assert_eq!(
            defaults.shared_variables["ending"],
            keine_core::Value::Bool(true)
        );
        let archive = publish_test_archive(&project);
        assert_compiled_release_with_defaults(&archive, &defaults);
    }

    #[test]
    fn source_exclusion_fails_closed_for_an_unknown_script_adapter() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("assets")).unwrap();
        fs::create_dir_all(root.path().join("scripts")).unwrap();
        let content = keine_loader::load_project(
            root.path(),
            &[keine_core::config::AssetSourceConfig::default()],
        )
        .unwrap();
        let mut config = keine_core::config::GameConfig::default();
        config.adapter.script = "future-authoring-format".into();

        let error = release_asset_exclusions(&config, &content).unwrap_err();

        assert!(error.to_string().contains("not defined"));
    }

    #[test]
    fn video_content_enables_the_platform_backend() {
        let root = tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("intro.mp4"), b"video").unwrap();
        let features = detect_features(root.path()).unwrap();
        assert!(has_feature(&features, VIDEO_FEATURE));
        assert!(has_feature(&features, "ui-sounds"));
    }

    #[test]
    fn parses_direct_and_resolved_ldd_dependencies() {
        let output = "\
            libavcodec.so.60 => /opt/keine/libavcodec.so.60 (0x1)\n\
            /lib64/ld-linux-x86-64.so.2 (0x2)\n\
            libmissing.so => not found\n";
        assert_eq!(
            parse_ldd(output),
            [
                PathBuf::from("/opt/keine/libavcodec.so.60"),
                PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
            ]
        );
    }

    #[test]
    fn audio_only_content_stays_without_video_features() {
        let root = tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("bgm.opus"), b"audio").unwrap();
        let features = detect_features(root.path()).unwrap();
        assert_eq!(features, "ui-sounds");
    }

    #[test]
    fn compatibility_audio_never_expands_the_shipping_feature_set() {
        let root = tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("legacy.wav"), b"audio").unwrap();

        assert_eq!(detect_features(root.path()).unwrap(), "ui-sounds");
    }

    #[test]
    fn shipping_media_validation_is_scoped_to_asset_mounts() {
        let root = tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(root.path().join("thumbnail.png"), b"studio metadata").unwrap();
        fs::write(assets.join("background.webp"), b"image").unwrap();
        fs::write(assets.join("voice.opus"), b"audio").unwrap();
        let content = keine_loader::load_project(
            root.path(),
            &[keine_core::config::AssetSourceConfig {
                path: "assets".into(),
                format: "fs".into(),
            }],
        )
        .unwrap();

        validate_shipping_media(&content).unwrap();
        fs::write(assets.join("legacy.png"), b"image").unwrap();
        assert!(validate_shipping_media(&content).is_err());
        fs::remove_file(assets.join("legacy.png")).unwrap();
        fs::write(assets.join("legacy.mp3"), b"audio").unwrap();
        assert!(validate_shipping_media(&content).is_err());
    }

    #[test]
    fn publisher_output_cannot_select_target_itself_or_escape_it() {
        assert!(publisher_output_path(Path::new("target/bundle")).is_ok());
        assert!(publisher_output_path(Path::new("target/package")).is_ok());
        assert!(publisher_output_path(Path::new("target")).is_err());
        assert!(publisher_output_path(Path::new("target/../outside")).is_err());
        assert!(publisher_output_path(Path::new("/tmp/release")).is_err());
        assert!(publisher_output_path(Path::new("target/release")).is_err());
        assert!(publisher_output_path(Path::new("target/debug/package")).is_err());
        assert!(publisher_output_path(Path::new("target/publisher-runner/output")).is_err());
    }

    #[test]
    fn shipping_requires_a_stable_game_identity() {
        assert!(validate_shipping_identity(&Default::default()).is_err());
        assert!(
            validate_shipping_identity(&keine_core::config::ProjectMetadata {
                id: "example-game".into(),
                ..keine_core::config::ProjectMetadata::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn engine_build_receives_only_derived_runtime_keys() {
        let mut command = Command::new("cargo");
        configure_engine_environment(
            &mut command,
            Path::new("share-a"),
            Path::new("share-b"),
            Path::new("public-key"),
        );
        let value = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };

        assert_eq!(value("HAKUTAKU_IDENTITY_BASE64"), Some(None));
        assert_eq!(value("KEINE_HAKUTAKU_IDENTITY"), Some(None));
        assert_eq!(
            value("KEINE_HAKUTAKU_KEY_SHARE_A"),
            Some(Some("share-a".as_ref()))
        );
        assert_eq!(
            value("KEINE_HAKUTAKU_KEY_SHARE_B"),
            Some(Some("share-b".as_ref()))
        );
        assert_eq!(
            value("KEINE_HAKUTAKU_PUBLIC_KEY"),
            Some(Some("public-key".as_ref()))
        );
    }

    #[test]
    fn linux_bundle_rpath_preserves_direct_executable_launches() {
        let mut command = Command::new("cargo");
        configure_linux_bundle_rpath(&mut command);
        let configured = command
            .get_envs()
            .filter_map(|(key, value)| {
                if matches!(key.to_str(), Some("RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS")) {
                    value.map(|value| value.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(configured.contains("--disable-new-dtags,-rpath,$ORIGIN/lib"));
        for name in [
            "libmvec.so.1",
            "libresolv.so.2",
            "libnss_dns.so.2",
            "libc.so.6",
        ] {
            assert!(is_linux_abi_library(Path::new(name)), "{name}");
        }
        assert!(!is_linux_abi_library(Path::new("libavcodec.so.60")));
    }

    #[test]
    fn assembled_release_has_no_launcher_scripts() {
        let root = tempdir().unwrap();
        let output = root.path().join("release");
        let engine = root.path().join("engine");
        fs::create_dir(&output).unwrap();
        fs::write(&engine, b"engine").unwrap();
        #[cfg(windows)]
        fs::write(engine.with_extension("pdb"), b"symbols").unwrap();

        assemble(
            &output,
            "",
            &engine,
            true,
            &Default::default(),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src/assets/icons"),
            root.path(),
        )
        .unwrap();

        assert!(!output.join("run.sh").exists());
        assert!(!output.join("run.bat").exists());
        assert!(
            output
                .join("lib")
                .join(crate::runtime::BENCHMARK_MARKER)
                .is_file()
        );
        assert!(!output.join(crate::runtime::BENCHMARK_MARKER).exists());
        assert_eq!(
            fs::read_to_string(output.join("lib/profile-runtime.py")).unwrap(),
            include_str!("../tests/bench/runtime/profile-runtime.py"),
        );
        assert_eq!(
            fs::read_to_string(output.join("NOTICE")).unwrap(),
            notices::BASE
        );
        assert!(!output.join("LICENSE").exists());
        assert!(!output.join("FONT-LICENSES.txt").exists());
        assert!(!output.join("profile-runtime.py").exists());
        #[cfg(not(target_os = "linux"))]
        assert!(!output.join("keine.png").exists());
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::read(output.join("keine.png")).unwrap(),
            include_bytes!("assets/icons/keine-512.png")
        );
    }

    #[test]
    fn asset_pack_contains_no_engine_or_bundle_metadata() {
        let root = tempdir().unwrap();
        let staged = root.path().join("staged");
        let output = root.path().join("package");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("asset.txt"), b"asset").unwrap();
        let identity = Identity::generate().unwrap();

        publish_prepared(&staged, &identity, &output, |_| Ok(())).unwrap();

        assert!(output.join("game.haku").is_file());
        assert!(!output.join("keine").exists());
        assert!(!output.join("keine.exe").exists());
        assert!(!output.join("keine.png").exists());
        assert!(!output.join(crate::runtime::BENCHMARK_MARKER).exists());
    }

    #[test]
    fn staging_copy_omits_generated_and_private_directories() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        fs::create_dir_all(source.join("assets")).unwrap();
        for ignored in [".git", "target", "saves", "imported_assets", ".keine"] {
            fs::create_dir_all(source.join(ignored)).unwrap();
            fs::write(source.join(ignored).join("private"), b"private").unwrap();
        }
        fs::write(source.join("assets/kept.txt"), b"kept").unwrap();
        fs::write(source.join("assets/ignored.meta"), b"ignored").unwrap();

        copy_tree(&source, &destination).unwrap();

        assert!(destination.join("assets/kept.txt").is_file());
        assert!(!destination.join("assets/ignored.meta").exists());
        assert!(!destination.join(".git").exists());
        assert!(!destination.join("target").exists());
        assert!(!destination.join("saves").exists());
        assert!(!destination.join("imported_assets").exists());
        assert!(!destination.join(".keine").exists());
    }

    #[test]
    fn publisher_identity_is_created_once_and_reused() {
        let project = tempdir().unwrap();
        let path = project.path().join(".keine/publisher.key");
        let first = load_or_create_identity_at(&path).unwrap();
        let second = load_or_create_identity_at(&path).unwrap();
        assert_eq!(first.project_id(), second.project_id());
        assert!(project.path().join(".keine/publisher.key").is_file());
    }

    #[test]
    fn shortened_identity_name_preserves_existing_keys_and_prefers_the_new_file() {
        let project = tempdir().unwrap();
        let legacy = project.path().join(".keine/publisher.hakutaku-key");
        let old = load_or_create_identity_at(&legacy).unwrap();
        let migrated = default_identity(project.path()).unwrap();
        assert_eq!(old.project_id(), migrated.project_id());
        assert_eq!(old.public_key(), migrated.public_key());
        assert!(old.root_key() == migrated.root_key());
        assert!(!legacy.exists());
        assert!(project.path().join(".keine/publisher.key").is_file());
        let other = load_or_create_identity_at(&legacy).unwrap();
        let reused = default_identity(project.path()).unwrap();
        assert_eq!(old.project_id(), reused.project_id());
        assert_ne!(other.project_id(), reused.project_id());
    }

    #[test]
    fn generated_project_config_is_deterministic() {
        let mut first = keine_core::config::GameConfig::default();
        first
            .assets
            .backgrounds
            .insert("second".into(), "backgrounds/second.webp".into());
        first
            .assets
            .backgrounds
            .insert("first".into(), "backgrounds/first.webp".into());
        let mut second = keine_core::config::GameConfig::default();
        second
            .assets
            .backgrounds
            .insert("first".into(), "backgrounds/first.webp".into());
        second
            .assets
            .backgrounds
            .insert("second".into(), "backgrounds/second.webp".into());

        assert_eq!(
            serialize_config_deterministically(&first).unwrap(),
            serialize_config_deterministically(&second).unwrap()
        );
    }

    #[test]
    fn invalid_project_does_not_create_a_default_publisher_identity() {
        let project = tempdir().unwrap();
        fs::create_dir_all(project.path().join("assets")).unwrap();
        fs::create_dir_all(project.path().join("scripts")).unwrap();
        fs::write(project.path().join("scripts/start.txt"), "comment:test;\n").unwrap();
        let mut config = keine_core::config::GameConfig::default();
        config.project.id = "Invalid.Project".into();
        fs::write(
            project.path().join("config.yaml"),
            noyalib::to_string(&config).unwrap(),
        )
        .unwrap();

        assert!(
            prepare_project(
                project.path(),
                &keine_loader::LoaderRegistry::default(),
                false
            )
            .is_err()
        );
        assert!(!project.path().join(".keine/publisher.key").exists());
    }

    #[test]
    fn previous_hakutaku_segments_seed_incremental_output() {
        let root = tempdir().unwrap();
        let previous = root.path().join("previous");
        let assembled = root.path().join("assembled");
        fs::create_dir_all(previous.join("data")).unwrap();
        fs::create_dir_all(&assembled).unwrap();
        fs::write(previous.join("game.haku"), b"snapshot").unwrap();
        fs::write(previous.join("data/kept.taku"), b"segment").unwrap();
        fs::write(previous.join("data/ignored.txt"), b"not a segment").unwrap();

        seed_previous_release(&previous, &assembled).unwrap();

        assert_eq!(fs::read(assembled.join("game.haku")).unwrap(), b"snapshot");
        assert_eq!(
            fs::read(assembled.join("data/kept.taku")).unwrap(),
            b"segment"
        );
        assert!(!assembled.join("data/ignored.txt").exists());
    }

    #[test]
    fn failed_assembly_preserves_the_previous_runnable_release() {
        let root = tempdir().unwrap();
        let staged = root.path().join("staged");
        let output = root.path().join("release");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("asset.txt"), b"previous").unwrap();
        let identity = Identity::generate().unwrap();
        publish_prepared(&staged, &identity, &output, |_| Ok(())).unwrap();
        let previous_snapshot = fs::read(output.join("game.haku")).unwrap();
        let previous_segments = release_segments(&output);

        fs::write(staged.join("asset.txt"), b"replacement").unwrap();
        let error = publish_prepared(&staged, &identity, &output, |_| {
            bail!("injected assembly failure")
        })
        .unwrap_err();

        assert!(error.to_string().contains("injected assembly failure"));
        assert_eq!(
            fs::read(output.join("game.haku")).unwrap(),
            previous_snapshot
        );
        assert_eq!(release_segments(&output), previous_segments);
        assert!(fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".keine-publisher-")
        }));
    }

    fn release_segments(release: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let mut segments = fs::read_dir(release.join("data"))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect::<Vec<_>>();
        segments.sort_by(|left, right| left.0.cmp(&right.0));
        segments
    }

    #[test]
    fn cleanup_failure_does_not_turn_a_committed_release_into_an_error() {
        let root = tempdir().unwrap();
        let backup = root.path().join("old-release");
        fs::write(&backup, b"not a directory").unwrap();

        cleanup_old_release_after_commit(&backup);

        assert!(backup.is_file());
    }
}
