//! Eiyashou scene checks and manifest application after ordered source merge.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use keine_core::{Action, ChoiceTarget, EiyashouPlace};

use crate::{
    ContentProject, Diagnostic, DiagnosticLevel, LoadedScene,
    adapter::{collect_action_reads, eiyashou_semantic_diagnostics},
};

pub(in super::super) fn validate_eiyashou_project_semantics(scenes: &mut [LoadedScene]) {
    let native_indices = scenes
        .iter()
        .enumerate()
        .filter_map(|(index, scene)| is_native_scene_path(&scene.path).then_some(index))
        .collect::<Vec<_>>();
    let diagnostics = {
        let inputs = native_indices
            .iter()
            .map(|index| {
                let scene = &scenes[*index];
                (scene.actions.as_slice(), scene.action_spans.as_slice())
            })
            .collect::<Vec<_>>();
        eiyashou_semantic_diagnostics(&inputs)
    };
    for (index, diagnostics) in native_indices.into_iter().zip(diagnostics) {
        scenes[index].diagnostics.extend(diagnostics);
    }
}

pub(in super::super) fn apply_eiyashou_project(
    project: &ContentProject,
    scenes: &mut [LoadedScene],
) {
    let Some(project_data) = &project.eiyashou else {
        return;
    };
    let mut used = HashSet::<(crate::ResourceKind, String)>::new();
    let mut pending = Vec::<(usize, Diagnostic)>::new();
    let automatic_focus = scenes
        .iter()
        .flat_map(|scene| &scene.actions)
        .any(|action| matches!(action, Action::ConfigurePortraits { .. }));
    for (scene_index, scene) in scenes.iter_mut().enumerate() {
        if !is_native_scene_path(&scene.path) {
            continue;
        }
        let actions = std::mem::take(&mut scene.actions);
        let spans = std::mem::take(&mut scene.action_spans);
        for (action_index, mut action) in actions.into_iter().enumerate() {
            let span = spans
                .get(action_index)
                .copied()
                .unwrap_or(crate::SourceSpan { line: 1, column: 1 });
            if automatic_focus
                && let Action::EiyashouSay(dialogue) = &action
                && !matches!(scene.actions.last(), Some(Action::FocusPortrait { .. }))
                && !dialogue.options.inherit_speaker
            {
                scene.actions.push(Action::FocusPortrait {
                    speaker_id: (!dialogue.speaker.is_empty()).then(|| dialogue.speaker.clone()),
                });
                scene.action_spans.push(span);
            }
            if let Action::EiyashouSay(dialogue) = &mut action
                && !dialogue.speaker.is_empty()
            {
                match project_data.characters.get(&dialogue.speaker) {
                    Some(character) => {
                        dialogue.speaker.clone_from(&character.name);
                        dialogue.speaker_color = character.color;
                    }
                    None => pending.push((
                        scene_index,
                        Diagnostic {
                            level: DiagnosticLevel::Error,
                            span,
                            message: format!(
                                "undefined character id `{}` in dialogue",
                                dialogue.speaker
                            ),
                        },
                    )),
                }
            }
            if let Action::ConfigureDynamicSpriteSequence {
                playback: keine_core::SequencePlayback::Talk { speaker },
                ..
            } = &mut action
                && let Some(character) = project_data.characters.get(speaker)
            {
                speaker.clone_from(&character.name);
            }
            scene.actions.push(action);
            scene.action_spans.push(span);
        }
        for resource in &scene.resources {
            let mut kind = if resource.kind == crate::ResourceKind::MiniAvatar {
                crate::ResourceKind::Figure
            } else {
                resource.kind
            };
            // A scene layer's drawing command is a sprite, while the manifest
            // still owns the image as a background. Match figure_path priority.
            if kind == crate::ResourceKind::Figure
                && !project_data
                    .assets
                    .get(&kind)
                    .is_some_and(|ids| ids.contains(&resource.path))
                && project_data
                    .assets
                    .get(&crate::ResourceKind::Background)
                    .is_some_and(|ids| ids.contains(&resource.path))
            {
                kind = crate::ResourceKind::Background;
            }
            used.insert((kind, resource.path.clone()));
            if !project_data
                .assets
                .get(&kind)
                .is_some_and(|ids| ids.contains(&resource.path))
            {
                pending.push((
                    scene_index,
                    Diagnostic {
                        level: DiagnosticLevel::Error,
                        span: resource.span,
                        message: format!(
                            "undefined {:?} resource id `{}`",
                            resource.kind, resource.path
                        ),
                    },
                ));
            }
        }
    }
    // Particle textures are lowered to confined logical paths once, below the
    // native adapter. The typed runtime has no manifest or author-ID knowledge.
    for scene in scenes
        .iter_mut()
        .filter(|scene| is_native_scene_path(&scene.path))
    {
        for action in &mut scene.actions {
            project_data.objects.resolve(action);
            resolve_particle_textures(action, &project_data.particle_paths);
        }
        for resource in &mut scene.resources {
            if resource.kind == crate::ResourceKind::Particle
                && let Some(path) = project_data.particle_paths.get(&resource.path)
            {
                resource.path.clone_from(path);
            }
        }
    }
    for (scene_index, diagnostic) in pending {
        scenes[scene_index].diagnostics.push(diagnostic);
    }
    let Some(first_native) = scenes
        .iter_mut()
        .find(|scene| is_native_scene_path(&scene.path))
    else {
        return;
    };
    for warning in &project_data.warnings {
        first_native.diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Warning,
            span: crate::SourceSpan { line: 1, column: 1 },
            message: warning.clone(),
        });
    }
    for (kind, ids) in &project_data.assets {
        for id in ids {
            if !used.contains(&(*kind, id.clone())) {
                first_native.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Warning,
                    span: crate::SourceSpan { line: 1, column: 1 },
                    message: format!("unused {:?} resource `{id}`", kind),
                });
            }
        }
    }
}

fn resolve_particle_textures(action: &mut Action, paths: &HashMap<String, String>) {
    let resolve = |texture: &mut Option<String>| {
        if let Some(id) = texture
            && let Some(path) = paths.get(id)
        {
            id.clone_from(path);
        }
    };
    match action {
        Action::ShowParticles { effect, .. } | Action::ShowParticlesWithOptions { effect, .. } => {
            resolve(&mut effect.texture)
        }
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => {
            resolve_particle_textures(action, paths)
        }
        Action::StageAnimation { animation } => {
            for event in &mut animation.events {
                if let keine_core::StageEventKind::Particle { effect, .. } = &mut event.kind {
                    resolve(&mut effect.texture);
                }
            }
        }
        _ => {}
    }
}

pub(in super::super) fn validate_native_scene_graph(scenes: &mut [LoadedScene]) {
    let native_names = scenes
        .iter()
        .filter(|scene| is_native_scene_path(&scene.path))
        .map(|scene| scene.name.clone())
        .collect::<HashSet<_>>();
    if native_names.is_empty() {
        return;
    }

    let mut call_edges = Vec::<(String, String, crate::SourceSpan)>::new();
    let mut non_yielding_goto_edges = Vec::<(String, String, crate::SourceSpan)>::new();
    let mut local_cycles = Vec::<(String, crate::SourceSpan)>::new();
    for scene in scenes
        .iter()
        .filter(|scene| native_names.contains(&scene.name))
    {
        if let Some(index) = non_yielding_cycle_index(&scene.actions) {
            local_cycles.push((
                scene.name.clone(),
                scene
                    .action_spans
                    .get(index)
                    .copied()
                    .unwrap_or(crate::SourceSpan { line: 1, column: 1 }),
            ));
        }
        let mut yielded = false;
        for (index, action) in scene.actions.iter().enumerate() {
            let span = scene
                .action_spans
                .get(index)
                .copied()
                .unwrap_or(crate::SourceSpan { line: 1, column: 1 });
            collect_native_call_edges(action, &scene.name, span, &mut call_edges);
            if action_yields(action) {
                yielded = true;
            }
            if let Action::ChangeScene(target) = action {
                if !yielded && native_names.contains(target) {
                    non_yielding_goto_edges.push((scene.name.clone(), target.clone(), span));
                }
                break;
            }
        }
    }

    let recursive_calls = cyclic_edge_indices(&call_edges);
    let spinning_gotos = cyclic_edge_indices(&non_yielding_goto_edges);
    for index in recursive_calls {
        let (source, target, span) = &call_edges[index];
        push_native_graph_error(
            scenes,
            source,
            *span,
            format!("recursive native scene call `{source}` -> `{target}` is not allowed"),
        );
    }
    for index in spinning_gotos {
        let (source, target, span) = &non_yielding_goto_edges[index];
        push_native_graph_error(
            scenes,
            source,
            *span,
            format!(
                "native control-flow cycle `{source}` -> `{target}` can repeat without yielding"
            ),
        );
    }
    for (scene, span) in local_cycles {
        push_native_graph_error(
            scenes,
            &scene,
            span,
            "native control-flow cycle can repeat without yielding".into(),
        );
    }
}

/// Check returns and variable initialization along reachable routes from the configured entry.
pub fn validate_native_entry_flow(scenes: &mut [LoadedScene], entry: &str) {
    let scene_indices = scenes
        .iter()
        .enumerate()
        .filter(|(_, scene)| is_native_scene_path(&scene.path))
        .map(|(index, scene)| (scene.name.clone(), index))
        .collect::<HashMap<_, _>>();
    if !scene_indices.contains_key(entry) {
        return;
    }
    let labels = scenes
        .iter()
        .filter(|scene| scene_indices.contains_key(&scene.name))
        .map(|scene| {
            let labels = scene
                .actions
                .iter()
                .enumerate()
                .filter_map(|(index, action)| match unwrap_flow(action) {
                    Action::Label(label) => Some((label.clone(), index)),
                    _ => None,
                })
                .collect::<HashMap<_, _>>();
            (scene.name.clone(), labels)
        })
        .collect::<HashMap<_, _>>();

    let start = FlowContext {
        scene: entry.to_owned(),
        action: 0,
        stack: Vec::new(),
    };
    let mut incoming = HashMap::from([(start.clone(), HashSet::<String>::new())]);
    let mut pending = VecDeque::from([start]);
    while let Some(context) = pending.pop_front() {
        let initialized = incoming.get(&context).cloned().unwrap_or_default();
        let Some(&scene_index) = scene_indices.get(&context.scene) else {
            continue;
        };
        let action = scenes[scene_index]
            .actions
            .get(context.action)
            .map(unwrap_flow);
        let mut after = initialized;
        if let Some(Action::EiyashouSet {
            target: EiyashouPlace::Variable(name),
            initialize_once: true,
            ..
        }) = action
        {
            after.insert(name.clone());
        }
        for next in project_successors(&context, action, &labels, scene_indices.len()) {
            let changed = match incoming.get_mut(&next) {
                Some(existing) => {
                    let intersection = existing.intersection(&after).cloned().collect();
                    if *existing == intersection {
                        false
                    } else {
                        *existing = intersection;
                        true
                    }
                }
                None => {
                    incoming.insert(next.clone(), after.clone());
                    true
                }
            };
            if changed {
                pending.push_back(next);
            }
        }
    }

    let mut errors = BTreeSet::new();
    for (context, initialized) in incoming {
        let Some(&scene_index) = scene_indices.get(&context.scene) else {
            continue;
        };
        let Some(action) = scenes[scene_index].actions.get(context.action) else {
            continue;
        };
        let action = unwrap_flow(action);
        if matches!(action, Action::ReturnScene) && context.stack.is_empty() {
            errors.insert((
                scene_index,
                context.action,
                "native `return` is reachable with an empty call stack".to_owned(),
            ));
        }
        let mut reads = HashSet::new();
        collect_action_reads(action, &mut reads);
        for variable in reads.difference(&initialized) {
            errors.insert((scene_index, context.action, format!("variable `{variable}` may be uninitialized on a route from configured entry `{entry}`")));
        }
    }
    for (scene_index, action_index, message) in errors {
        let span = scenes[scene_index]
            .action_spans
            .get(action_index)
            .copied()
            .unwrap_or(crate::SourceSpan { line: 1, column: 1 });
        scenes[scene_index].diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            span,
            message,
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FlowContext {
    scene: String,
    action: usize,
    stack: Vec<(String, usize)>,
}

fn project_successors(
    context: &FlowContext,
    action: Option<&Action>,
    labels: &HashMap<String, HashMap<String, usize>>,
    max_stack: usize,
) -> Vec<FlowContext> {
    let next = || FlowContext {
        scene: context.scene.clone(),
        action: context.action + 1,
        stack: context.stack.clone(),
    };
    let target = |scene: &str, action: usize, stack: Vec<(String, usize)>| FlowContext {
        scene: scene.to_owned(),
        action,
        stack,
    };
    // Reaching the end of a called scene returns to the caller, just like `return`.
    match action.unwrap_or(&Action::ReturnScene) {
        Action::Jump(label) => labels
            .get(&context.scene)
            .and_then(|labels| labels.get(label))
            .map(|index| vec![target(&context.scene, *index, context.stack.clone())])
            .unwrap_or_default(),
        Action::EiyashouJumpIf { label, .. } => {
            let mut values = vec![next()];
            if let Some(index) = labels
                .get(&context.scene)
                .and_then(|labels| labels.get(label))
            {
                values.push(target(&context.scene, *index, context.stack.clone()));
            }
            values
        }
        Action::ChangeScene(scene) => vec![target(scene, 0, context.stack.clone())],
        Action::CallScene(scene) if context.stack.len() < max_stack => {
            let mut stack = context.stack.clone();
            stack.push((context.scene.clone(), context.action + 1));
            vec![target(scene, 0, stack)]
        }
        Action::CallScene(_) => Vec::new(),
        Action::ReturnScene => context
            .stack
            .split_last()
            .map(|((scene, action), stack)| vec![target(scene, *action, stack.to_vec())])
            .unwrap_or_default(),
        Action::EiyashouMenu { choices, .. } => choices
            .iter()
            .filter_map(|choice| match &choice.target {
                ChoiceTarget::Label(label) => labels
                    .get(&context.scene)
                    .and_then(|labels| labels.get(label))
                    .map(|index| target(&context.scene, *index, context.stack.clone())),
                ChoiceTarget::ChangeScene(scene) => Some(target(scene, 0, context.stack.clone())),
                ChoiceTarget::CallScene(scene) if context.stack.len() < max_stack => {
                    let mut stack = context.stack.clone();
                    stack.push((context.scene.clone(), context.action + 1));
                    Some(target(scene, 0, stack))
                }
                ChoiceTarget::CallScene(_) => None,
                ChoiceTarget::Continue | ChoiceTarget::Assign(_) => Some(next()),
            })
            .collect(),
        Action::End => Vec::new(),
        _ => vec![next()],
    }
}

fn unwrap_flow(mut action: &Action) -> &Action {
    while let Action::Flow { action: inner, .. } | Action::SpriteVisual { action: inner, .. } =
        action
    {
        action = inner;
    }
    action
}

pub(in super::super) fn is_native_scene_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("shou"))
}

fn collect_native_call_edges(
    action: &Action,
    source: &str,
    span: crate::SourceSpan,
    edges: &mut Vec<(String, String, crate::SourceSpan)>,
) {
    match action {
        Action::CallScene(target) => edges.push((source.to_owned(), target.clone(), span)),
        Action::Menu { choices, .. } => {
            for choice in choices {
                if let ChoiceTarget::CallScene(target) = &choice.target {
                    edges.push((source.to_owned(), target.clone(), span));
                }
            }
        }
        Action::EiyashouMenu { choices, .. } => {
            for choice in choices {
                if let ChoiceTarget::CallScene(target) = &choice.target {
                    edges.push((source.to_owned(), target.clone(), span));
                }
            }
        }
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => {
            collect_native_call_edges(action, source, span, edges)
        }
        _ => {}
    }
}

fn action_yields(action: &Action) -> bool {
    match action {
        Action::Say { .. }
        | Action::Menu { .. }
        | Action::EiyashouSay(_)
        | Action::EiyashouMenu { .. } => true,
        Action::Wait { seconds } => *seconds > 0.0,
        Action::PlayVideo { video } => video.wait_for_finished,
        Action::MoveSprite {
            duration, blocking, ..
        } => *blocking && *duration > 0.0,
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => action_yields(action),
        _ => false,
    }
}

fn non_yielding_cycle_index(actions: &[Action]) -> Option<usize> {
    let labels = actions
        .iter()
        .enumerate()
        .filter_map(|(index, action)| match action {
            Action::Label(label) => Some((label.as_str(), index)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    let mut colors = vec![0u8; actions.len()];
    fn visit(
        index: usize,
        actions: &[Action],
        labels: &BTreeMap<&str, usize>,
        colors: &mut [u8],
    ) -> Option<usize> {
        if action_yields(&actions[index]) {
            return None;
        }
        match colors[index] {
            1 => return Some(index),
            2 => return None,
            _ => {}
        }
        colors[index] = 1;
        for successor in native_action_successors(index, actions, labels) {
            if let Some(cycle) = visit(successor, actions, labels, colors) {
                return Some(cycle);
            }
        }
        colors[index] = 2;
        None
    }
    for index in 0..actions.len() {
        if let Some(cycle) = visit(index, actions, &labels, &mut colors) {
            return Some(cycle);
        }
    }
    None
}

fn native_action_successors(
    index: usize,
    actions: &[Action],
    labels: &BTreeMap<&str, usize>,
) -> Vec<usize> {
    let next = (index + 1 < actions.len()).then_some(index + 1);
    match &actions[index] {
        Action::Jump(label) => labels.get(label.as_str()).copied().into_iter().collect(),
        Action::EiyashouJumpIf { label, .. } => labels
            .get(label.as_str())
            .copied()
            .into_iter()
            .chain(next)
            .collect(),
        Action::Menu { choices, .. } => choices
            .iter()
            .filter_map(|choice| match &choice.target {
                ChoiceTarget::Label(label) => labels.get(label.as_str()).copied(),
                _ => None,
            })
            .collect(),
        Action::EiyashouMenu { choices, .. } => choices
            .iter()
            .filter_map(|choice| match &choice.target {
                ChoiceTarget::Label(label) => labels.get(label.as_str()).copied(),
                _ => None,
            })
            .collect(),
        Action::ChangeScene(_) | Action::ReturnScene | Action::End => Vec::new(),
        _ => next.into_iter().collect(),
    }
}

fn cyclic_edge_indices(edges: &[(String, String, crate::SourceSpan)]) -> Vec<usize> {
    edges
        .iter()
        .enumerate()
        .filter_map(|(index, (source, target, _))| {
            let mut pending = vec![target.as_str()];
            let mut visited = HashSet::new();
            while let Some(node) = pending.pop() {
                if node == source {
                    return Some(index);
                }
                if visited.insert(node) {
                    pending.extend(
                        edges
                            .iter()
                            .filter(|(candidate, _, _)| candidate == node)
                            .map(|(_, next, _)| next.as_str()),
                    );
                }
            }
            None
        })
        .collect()
}

fn push_native_graph_error(
    scenes: &mut [LoadedScene],
    source: &str,
    span: crate::SourceSpan,
    message: String,
) {
    if let Some(scene) = scenes.iter_mut().find(|scene| scene.name == source) {
        scene.diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            span,
            message,
        });
    }
}
