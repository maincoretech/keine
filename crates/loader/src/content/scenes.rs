use std::collections::{BTreeMap, HashSet, btree_map::Entry};
use std::path::PathBuf;

use anyhow::{Context, Result};
use keine_core::{Action, ChoiceTarget};

use super::input::SourceReader;
use super::native::scenes::{
    apply_eiyashou_project, is_native_scene_path, validate_eiyashou_project_semantics,
    validate_native_scene_graph,
};
use crate::{
    ContentMount, ContentProject, Diagnostic, DiagnosticLevel, ResourceRef, SceneRef,
    ScriptLanguageRegistry,
};

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedScene {
    pub name: String,
    pub path: PathBuf,
    pub actions: Vec<Action>,
    /// Source position for every action, kept parallel to `actions` for
    /// editor-driven seek and diagnostics.
    pub action_spans: Vec<crate::SourceSpan>,
    pub diagnostics: Vec<Diagnostic>,
    pub resources: Vec<ResourceRef>,
    pub sub_scenes: Vec<SceneRef>,
}

/// Loads every script layer in stable order. A scene in a later content source
/// replaces one with the same name from an earlier source.
pub fn load_scenes(project: &ContentProject) -> Result<Vec<LoadedScene>> {
    load_scenes_with(project, &ScriptLanguageRegistry::default())
}

pub fn load_scenes_with(
    project: &ContentProject,
    languages: &ScriptLanguageRegistry,
) -> Result<Vec<LoadedScene>> {
    load_project_scenes(project, languages, false)
}

/// Loads startup scenes while allowing a packaged loader to transfer its
/// decoded action tree exactly once. Directory/editor loaders remain reusable
/// for validation and hot reload.
pub fn load_startup_scenes_with(
    project: &ContentProject,
    languages: &ScriptLanguageRegistry,
) -> Result<Vec<LoadedScene>> {
    load_project_scenes(project, languages, true)
}

fn load_project_scenes(
    project: &ContentProject,
    languages: &ScriptLanguageRegistry,
    startup: bool,
) -> Result<Vec<LoadedScene>> {
    let source = project.scene_loader();
    let mut scenes = match source {
        Some(loader) if startup => loader.load_startup(&project.root)?,
        Some(loader) => loader.load(&project.root)?,
        None => load_mounted_scenes(project, languages)?,
    };
    validate_scene_references(&mut scenes);
    validate_control_flow_references(&mut scenes);
    if source.is_none() {
        validate_native_scene_graph(&mut scenes);
    }
    Ok(scenes)
}

fn load_mounted_scenes(
    project: &ContentProject,
    languages: &ScriptLanguageRegistry,
) -> Result<Vec<LoadedScene>> {
    let mut merged = BTreeMap::new();
    let source_reader = SourceReader::for_mounts();
    for script_mount in project
        .sources
        .iter()
        .filter_map(|source| source.scripts.as_ref())
    {
        let snapshots = project.script_snapshots.as_ref().filter(|_| {
            matches!(script_mount.backend(), crate::ContentBackend::FileSystem(root) if *root == project.root)
                && script_mount.prefix() == std::path::Path::new("scripts")
        });
        for mut scene in load_directory(script_mount, snapshots, languages, &source_reader)? {
            match merged.entry(scene.name.clone()) {
                Entry::Occupied(mut entry) => {
                    let previous: &LoadedScene = entry.get();
                    scene.diagnostics.push(Diagnostic {
                        level: DiagnosticLevel::Warning,
                        span: crate::SourceSpan { line: 1, column: 1 },
                        message: format!(
                            "scene {:?} overrides {}",
                            scene.name,
                            previous.path.display()
                        ),
                    });
                    entry.insert(scene);
                }
                Entry::Vacant(entry) => {
                    entry.insert(scene);
                }
            }
        }
    }
    let mut scenes = merged.into_values().collect::<Vec<_>>();
    validate_eiyashou_project_semantics(&mut scenes);
    apply_eiyashou_project(project, &mut scenes);
    Ok(scenes)
}

fn load_directory(
    scripts: &ContentMount,
    snapshots: Option<&ContentMount>,
    languages: &ScriptLanguageRegistry,
    source_reader: &SourceReader,
) -> Result<Vec<LoadedScene>> {
    let mut paths = script_paths(scripts, languages)?;
    let replacements = snapshots
        .map(|mount| script_paths(mount, languages).map(|paths| (mount, paths)))
        .transpose()?;
    if let Some((_, overrides)) = &replacements {
        paths.extend(overrides.iter().cloned());
        paths.sort_unstable();
        paths.dedup();
    }
    let mut scenes = Vec::with_capacity(paths.len());
    for path in paths {
        let mount = replacements
            .as_ref()
            .and_then(|(mount, overrides)| overrides.binary_search(&path).is_ok().then_some(*mount))
            .unwrap_or(scripts);
        scenes.extend(load_scene(mount, path, languages, source_reader)?);
    }
    let mut names = BTreeMap::<String, PathBuf>::new();
    for scene in &mut scenes {
        if let Some(previous) = names.insert(scene.name.clone(), scene.path.clone()) {
            if is_native_scene_path(&scene.path) {
                scene.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    span: scene
                        .action_spans
                        .first()
                        .copied()
                        .unwrap_or(crate::SourceSpan { line: 1, column: 1 }),
                    message: format!(
                        "duplicate native scene {:?}; first declared in {}",
                        scene.name,
                        previous.display()
                    ),
                });
            } else {
                anyhow::bail!(
                    "duplicate scene name {:?} in {}",
                    scene.name,
                    scripts.prefix().display()
                );
            }
        }
    }
    Ok(scenes)
}

fn script_paths(
    scripts: &ContentMount,
    languages: &ScriptLanguageRegistry,
) -> Result<Vec<PathBuf>> {
    let mut paths = scripts.recursive_files()?;
    paths.retain(|path| languages.supports(path));
    paths.sort();
    Ok(paths)
}

fn validate_scene_references(scenes: &mut [LoadedScene]) {
    let names = scenes
        .iter()
        .map(|scene| scene.name.clone())
        .collect::<HashSet<_>>();
    for scene in scenes {
        for reference in &scene.sub_scenes {
            if !reference.scene.contains('{') && !names.contains(&reference.scene) {
                scene.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    span: reference.span,
                    message: format!("referenced scene {:?} does not exist", reference.scene),
                });
            }
        }
    }
}

fn validate_control_flow_references(scenes: &mut [LoadedScene]) {
    for scene in scenes {
        let mut labels = HashSet::new();
        let mut diagnostics = Vec::new();
        for (index, action) in scene.actions.iter().enumerate() {
            let span = scene
                .action_spans
                .get(index)
                .copied()
                .unwrap_or(crate::SourceSpan { line: 1, column: 1 });
            register_labels(action, span, &mut labels, &mut diagnostics);
        }
        for (index, action) in scene.actions.iter().enumerate() {
            let span = scene
                .action_spans
                .get(index)
                .copied()
                .unwrap_or(crate::SourceSpan { line: 1, column: 1 });
            validate_label_references(action, span, &labels, &mut diagnostics);
        }
        scene.diagnostics.extend(diagnostics);
    }
}

fn register_labels(
    action: &Action,
    span: crate::SourceSpan,
    labels: &mut HashSet<String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match action {
        Action::Label(label) => {
            if !labels.insert(label.clone()) {
                diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    span,
                    message: format!("duplicate label {label:?}"),
                });
            }
        }
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => {
            register_labels(action, span, labels, diagnostics)
        }
        _ => {}
    }
}

fn validate_label_references(
    action: &Action,
    span: crate::SourceSpan,
    labels: &HashSet<String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut validate = |label: &str| {
        if !label.contains('{') && !labels.contains(label) {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                span,
                message: format!("referenced label {label:?} does not exist"),
            });
        }
    };
    match action {
        Action::Jump(label) => validate(label),
        Action::Menu { choices, .. } => {
            for choice in choices {
                if let ChoiceTarget::Label(label) = &choice.target {
                    validate(label);
                }
            }
        }
        Action::EiyashouMenu { choices, .. } => {
            for choice in choices {
                if let ChoiceTarget::Label(label) = &choice.target {
                    validate(label);
                }
            }
        }
        Action::EiyashouJumpIf { label, .. } => validate(label),
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => {
            validate_label_references(action, span, labels, diagnostics);
        }
        _ => {}
    }
}

fn load_scene(
    scripts: &ContentMount,
    path: PathBuf,
    languages: &ScriptLanguageRegistry,
    source_reader: &SourceReader,
) -> Result<Vec<LoadedScene>> {
    let language = languages
        .language_for(&path)
        .with_context(|| format!("unsupported script format: {}", path.display()))?;
    let bytes = source_reader
        .read_mount(scripts, &path)
        .with_context(|| format!("failed to read script {}", path.display()))?;
    let source = String::from_utf8(bytes)
        .with_context(|| format!("script is not UTF-8: {}", path.display()))?;
    let mut name_path = path.clone();
    name_path.set_extension("");
    let name = name_path
        .to_str()
        .with_context(|| format!("script has no valid UTF-8 path: {}", path.display()))?
        .replace('\\', "/");

    Ok(language
        .parse_scenes(&source)
        .into_iter()
        .map(|parsed| {
            let report = parsed.report;
            LoadedScene {
                name: parsed.name.unwrap_or_else(|| name.clone()),
                path: path.clone(),
                actions: report.actions,
                action_spans: report.spans,
                diagnostics: report.diagnostics,
                resources: report.resources,
                sub_scenes: report.sub_scenes,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::validate_native_entry_flow;
    use keine_core::{Program, State, StepResult, step};

    fn project(root: &Path) -> ContentProject {
        ContentProject {
            root: root.to_owned(),
            sources: vec![crate::SourceMount::project("project", root.to_owned())],
            scene_loader: None,
            script_snapshots: None,
            eiyashou: None,
        }
    }

    #[test]
    fn talk_sequences_resolve_stable_character_ids_to_the_same_speaker_as_dialogue() {
        let mut content = project(Path::new("."));
        content.eiyashou.get_or_insert_default().characters = HashMap::from([(
            "hero".into(),
            crate::content::native::EiyashouCharacterData {
                name: "少女".into(),
                color: None,
            },
        )]);
        let parsed = crate::adapter::parse_native_scenes("scene start { sprite.sequence(mouth, fps: 10, mode: talk, speaker: \"hero\") { frame(rest), frame(open) }, hero: \"你好\" }").remove(0);
        let mut scenes = [LoadedScene {
            name: "start".into(),
            path: "main.shou".into(),
            actions: parsed.report.actions,
            action_spans: parsed.report.spans,
            diagnostics: parsed.report.diagnostics,
            resources: parsed.report.resources,
            sub_scenes: parsed.report.sub_scenes,
        }];
        apply_eiyashou_project(&content, &mut scenes);
        assert!(
            matches!(&scenes[0].actions[0], Action::ConfigureDynamicSpriteSequence { playback: keine_core::SequencePlayback::Talk { speaker }, .. } if speaker == "少女")
        );
        assert!(
            matches!(&scenes[0].actions[1], Action::EiyashouSay(dialogue) if dialogue.speaker == "少女")
        );
    }

    #[test]
    fn detects_supported_languages() {
        let languages = ScriptLanguageRegistry::default();
        assert!(languages.supports(Path::new("scene.txt")));
        assert!(languages.supports(Path::new("scene.shou")));
        assert!(!languages.supports(Path::new("scene.md")));
    }

    #[test]
    fn loads_scenes_in_filename_order() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-scenes-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("b.txt"), "B:second;").unwrap();
        fs::write(root.join("a.txt"), "A:first;").unwrap();
        fs::write(root.join("ignored.md"), "not a scene").unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();

        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn loads_multiple_native_scenes_from_one_source_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-native-scenes-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("chapter.shou"),
            r#"
scene opening {
  "Start",
  goto(ending)
}

scene ending {
  video(credits, skippable: false),
  "End"
}
"#,
        )
        .unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();

        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["ending", "opening"]
        );
        assert!(scenes.iter().all(|scene| scene.diagnostics.is_empty()));
        assert!(
            scenes
                .iter()
                .find(|scene| scene.name == "opening")
                .unwrap()
                .sub_scenes
                .iter()
                .any(|reference| reference.scene == "ending")
        );
        assert!(
            scenes
                .iter()
                .find(|scene| scene.name == "ending")
                .unwrap()
                .resources
                .iter()
                .any(|resource| resource.path == "credits")
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn native_sprite_accepts_background_images_but_not_audio() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("keine-background-sprite-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let mut content = project(&root);
        content.eiyashou.get_or_insert_default().assets = HashMap::from([
            (
                crate::ResourceKind::Background,
                HashSet::from(["day".into()]),
            ),
            (crate::ResourceKind::Voice, HashSet::from(["voice".into()])),
        ]);
        let parsed = crate::adapter::parse_native_scenes(
            "scene start { sprite(layer, day), avatar.show(day), sprite(hero, voice) }",
        )
        .remove(0);
        let mut scenes = [LoadedScene {
            name: "start".into(),
            path: "main.shou".into(),
            actions: parsed.report.actions,
            action_spans: parsed.report.spans,
            diagnostics: parsed.report.diagnostics,
            resources: parsed.report.resources,
            sub_scenes: parsed.report.sub_scenes,
        }];
        apply_eiyashou_project(&content, &mut scenes);
        assert_eq!(scenes[0].diagnostics.len(), 2); // invalid image and unused voice
        assert!(scenes[0].diagnostics.iter().any(|diagnostic| {
            diagnostic.level == DiagnosticLevel::Error
                && diagnostic.message == "undefined Figure resource id `voice`"
        }));
        assert!(
            !scenes[0]
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("day"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_variables_are_typed_across_source_files() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-native-types-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("opening.shou"),
            r#"scene opening { public let visits = 1, let enabled = false, enabled = not enabled, goto(ending) }"#,
        )
        .unwrap();
        fs::write(
            root.join("ending.shou"),
            r#"scene ending { let enabled = "other scene", visits += 1, "${enabled}: ${visits}" }"#,
        )
        .unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();

        assert!(
            scenes
                .iter()
                .flat_map(|scene| &scene.diagnostics)
                .all(|diagnostic| diagnostic.level != DiagnosticLevel::Error)
        );
        let opening = scenes.iter().find(|scene| scene.name == "opening").unwrap();
        let ending = scenes.iter().find(|scene| scene.name == "ending").unwrap();
        let mut state = State::new();
        state.install_program(Program::from_scenes([
            ("opening".to_owned(), opening.actions.clone()),
            ("ending".to_owned(), ending.actions.clone()),
        ]));
        state.current_scene = "opening".into();
        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        assert_eq!(state.dialogue.as_ref().unwrap().text, "other scene: 2");

        fs::write(root.join("ending.shou"), r#"scene ending { "${enabled}" }"#).unwrap();
        let scenes = load_scenes(&project(&project_root)).unwrap();
        assert!(
            scenes
                .iter()
                .flat_map(|scene| &scene.diagnostics)
                .any(|diagnostic| { diagnostic.message.contains("unknown variable `enabled`") })
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn native_scene_graph_rejects_recursive_calls_and_non_yielding_goto_cycles() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-native-flow-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("flow.shou"),
            r#"
scene call_a { call(call_b) }
scene call_b { call(call_a) }
scene spin_a { goto(spin_b) }
scene spin_b { goto(spin_a) }
scene allowed_a { "yield", goto(allowed_b) }
scene allowed_b { goto(allowed_a) }
"#,
        )
        .unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();
        let messages = scenes
            .iter()
            .flat_map(|scene| scene.diagnostics.iter())
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();

        assert!(
            messages
                .iter()
                .any(|message| message.contains("recursive native scene call"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("can repeat without yielding"))
        );
        assert!(
            !scenes
                .iter()
                .find(|scene| scene.name == "allowed_a")
                .unwrap()
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("without yielding"))
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn native_entry_flow_rejects_only_returns_reachable_without_call_frames() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-native-return-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("flow.shou"),
            r#"
scene start { call(legal), goto(empty_path) }
scene legal { return }
scene empty_path { let done = false, if (done) { story.end() } else { return } }
"#,
        )
        .unwrap();

        let mut scenes = load_scenes(&project(&project_root)).unwrap();
        validate_native_entry_flow(&mut scenes, "start");

        assert!(
            scenes
                .iter()
                .find(|scene| scene.name == "legal")
                .unwrap()
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("empty call stack"))
        );
        assert!(
            scenes
                .iter()
                .find(|scene| scene.name == "empty_path")
                .unwrap()
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("empty call stack"))
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn native_entry_flow_checks_initialization_across_scene_routes() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-native-init-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("flow.shou"),
            r#"
scene start {
  choice("route") {
    "without": goto(read_without_init),
    "with": goto(setup)
  }
}
scene setup { public let name = "Rin", goto(read_after_init) }
scene read_without_init { call(helper), input.request(name), sprite.select.when(hero, default: a) { case(name == "Rin", b) } }
scene read_after_init { call(helper), input.request(name) }
scene helper { "Interlude" }
"#,
        )
        .unwrap();

        let mut scenes = load_scenes(&project(&project_root)).unwrap();
        validate_native_entry_flow(&mut scenes, "start");

        assert_eq!(
            scenes
                .iter()
                .find(|scene| scene.name == "read_without_init")
                .unwrap()
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("route from configured entry"))
                .count(),
            2
        );
        assert!(
            scenes
                .iter()
                .find(|scene| scene.name == "read_after_init")
                .unwrap()
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("route from configured entry"))
        );
        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn loaded_scenes_execute_call_and_return_end_to_end() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-scene-flow-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("main.txt"),
            "callScene:aside.txt;\nMain:returned;",
        )
        .unwrap();
        fs::write(root.join("aside.txt"), "Aside: inside;").unwrap();

        let mut state = State::new();
        state.install_program(Program::from_scenes(
            load_scenes(&project(&project_root))
                .unwrap()
                .into_iter()
                .map(|scene| (scene.name, scene.actions)),
        ));
        state.current_scene = "main".into();

        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        assert_eq!(state.current_scene, "aside");
        assert_eq!(state.dialogue.as_ref().unwrap().text, "inside");
        step::advance(&mut state);
        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        assert_eq!(state.current_scene, "main");
        assert_eq!(state.dialogue.as_ref().unwrap().text, "returned");

        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn recursively_loads_and_executes_deeply_nested_scene_paths() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-nested-scenes-{nonce}"));
        let root = project_root.join("scripts");
        let nested_scene = "chapter_01/act_02/branch_03/part_04";
        fs::create_dir_all(root.join("chapter_01/act_02/branch_03")).unwrap();
        fs::write(
            root.join("main.txt"),
            format!("callScene:{nested_scene}.txt;\nMain:returned;"),
        )
        .unwrap();
        fs::write(
            root.join(format!("{nested_scene}.txt")),
            "Guide:inside nested scene;",
        )
        .unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();
        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            [nested_scene, "main"]
        );
        assert!(scenes.iter().all(|scene| scene.diagnostics.is_empty()));

        let mut state = State::new();
        state.install_program(Program::from_scenes(
            scenes.into_iter().map(|scene| (scene.name, scene.actions)),
        ));
        state.current_scene = "main".into();

        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        assert_eq!(state.current_scene, nested_scene);
        assert_eq!(state.dialogue.as_ref().unwrap().text, "inside nested scene");
        step::advance(&mut state);
        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        assert_eq!(state.current_scene, "main");
        assert_eq!(state.dialogue.as_ref().unwrap().text, "returned");

        let _ = fs::remove_dir_all(project_root);
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_scan_ignores_symlink_cycles_and_mount_escapes() {
        use std::os::unix::fs::symlink;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-scene-links-{nonce}"));
        let outside_root = std::env::temp_dir().join(format!("keine-scene-links-outside-{nonce}"));
        let scripts = project_root.join("scripts");
        let nested = scripts.join("chapter");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside_root).unwrap();
        fs::write(nested.join("inside.txt"), "Guide:inside mount;").unwrap();
        fs::write(outside_root.join("outside.txt"), "Intruder:outside mount;").unwrap();

        symlink(&scripts, nested.join("cycle")).unwrap();
        symlink(&outside_root, scripts.join("escaped-directory")).unwrap();
        symlink(
            outside_root.join("outside.txt"),
            scripts.join("escaped-file.txt"),
        )
        .unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();

        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["chapter/inside"]
        );

        let _ = fs::remove_dir_all(project_root);
        let _ = fs::remove_dir_all(outside_root);
    }

    #[test]
    fn same_stem_in_different_directories_has_distinct_scene_names() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let project_root = std::env::temp_dir().join(format!("keine-scene-stems-{nonce}"));
        let root = project_root.join("scripts");
        fs::create_dir_all(root.join("chapter_a")).unwrap();
        fs::create_dir_all(root.join("chapter_b")).unwrap();
        fs::write(root.join("chapter_a/part.txt"), "A:first;").unwrap();
        fs::write(root.join("chapter_b/part.txt"), "B:second;").unwrap();

        let scenes = load_scenes(&project(&project_root)).unwrap();
        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["chapter_a/part", "chapter_b/part"]
        );

        let _ = fs::remove_dir_all(project_root);
    }

    #[test]
    fn later_script_sources_override_earlier_scenes() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("keine-scene-layers-{nonce}"));
        let base_project = root.join("base-project");
        let patch_project = root.join("patch-project");
        let base = base_project.join("scripts");
        let patch = patch_project.join("scripts");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&patch).unwrap();
        fs::write(base.join("main.txt"), "Base:old;").unwrap();
        fs::write(patch.join("main.txt"), "Patch:new;").unwrap();
        let project = ContentProject {
            root: root.clone(),
            sources: vec![
                crate::SourceMount::project("project", base_project),
                crate::SourceMount::project("project", patch_project),
            ],
            scene_loader: None,
            script_snapshots: None,
            eiyashou: None,
        };

        let scenes = load_scenes(&project).unwrap();
        assert_eq!(scenes.len(), 1);
        assert!(
            scenes[0]
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("overrides"))
        );
        let keine_core::Action::Say { text, .. } = &scenes[0].actions[0] else {
            panic!("expected dialogue");
        };
        assert_eq!(text, "new");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preview_replaces_the_source_file_before_scene_merge() {
        let root =
            std::env::temp_dir().join(format!("keine-preview-sources-{}", std::process::id()));
        let overlay = root.join("overlay");
        let layer = root.join("layer");
        for directory in [&root, &layer, &overlay] {
            fs::create_dir_all(directory.join("scripts")).unwrap();
        }
        let path = Path::new("scripts/main.shou");
        fs::write(root.join(path), "scene old {} scene keep {}").unwrap();
        fs::write(layer.join(path), "scene other_layer {}").unwrap();
        fs::write(overlay.join(path), "scene renamed {} scene keep {}").unwrap();
        let mut content = project(&root.canonicalize().unwrap());
        content
            .sources
            .push(crate::SourceMount::project("fs", layer));
        content.set_script_snapshots(&overlay).unwrap();
        let scenes = load_scenes(&content).unwrap();
        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["keep", "other_layer", "renamed"]
        );
        assert!(scenes.iter().all(|scene| scene.diagnostics.is_empty()));

        // A new editor buffer colliding with another file in the same layer is a duplicate.
        fs::write(overlay.join("scripts/new.shou"), "scene keep {}").unwrap();
        let scenes = load_scenes(&content).unwrap();
        assert!(
            scenes
                .iter()
                .flat_map(|scene| &scene.diagnostics)
                .any(|diagnostic| diagnostic.message.contains("duplicate native scene"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validates_static_labels_recursively_with_source_spans() {
        let actions = vec![
            Action::Label("known".into()),
            Action::Label("known".into()),
            Action::Jump("missing-jump".into()),
            Action::Menu {
                prompt: String::new(),
                choices: vec![keine_core::action::Choice {
                    text: "Missing".into(),
                    target: ChoiceTarget::Label("missing-choice".into()),
                    show_when: None,
                    enable_when: None,
                }],
            },
            Action::Flow {
                action: Box::new(Action::Jump("missing-wrapped".into())),
                when: Some("true".into()),
                next: false,
            },
            Action::Flow {
                action: Box::new(Action::Label("wrapped".into())),
                when: None,
                next: false,
            },
            Action::Jump("wrapped".into()),
            Action::Jump("{dynamic}".into()),
        ];
        let mut scenes = vec![LoadedScene {
            name: "main".into(),
            path: "main.txt".into(),
            action_spans: (1..=actions.len())
                .map(|line| crate::SourceSpan { line, column: 1 })
                .collect(),
            actions,
            diagnostics: Vec::new(),
            resources: Vec::new(),
            sub_scenes: Vec::new(),
        }];

        validate_control_flow_references(&mut scenes);

        let errors = scenes[0]
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.level == DiagnosticLevel::Error)
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 4);
        assert_eq!(errors[0].span.line, 2);
        assert!(errors[0].message.contains("duplicate label"));
        assert_eq!(errors[1].span.line, 3);
        assert!(errors[1].message.contains("missing-jump"));
        assert_eq!(errors[2].span.line, 4);
        assert!(errors[2].message.contains("missing-choice"));
        assert_eq!(errors[3].span.line, 5);
        assert!(errors[3].message.contains("missing-wrapped"));
    }
}
