use std::collections::{HashMap, HashSet};

use bevy::asset::LoadState;
use bevy::prelude::*;
use keine_loader::ResourceKind;

use crate::runtime::resources::{
    AssetLoadingGate, GameConfigResource, GameState, LocalAssetCache, LocalAssetManifest,
};
use crate::scene::effects::material::active_lut_preset;
use crate::scene::images::{ImageDimensions, ImageRole, ImageRoleRegistry};
use crate::ui::foundation::UiFonts;

const MAX_PREDICTED_ASSETS: usize = 8;
const MAX_SPECULATIVE_LOADS: usize = 1;
const MAX_SPECULATIVE_BYTES: usize = 128 * 1024 * 1024;

fn configured_action_window(cursor: usize, lookahead: usize) -> std::ops::RangeInclusive<usize> {
    cursor.saturating_sub(1)..=cursor.saturating_add(lookahead.clamp(1, 500))
}

#[derive(Default)]
struct AssetPlan {
    critical: HashMap<String, ResourceKind>,
    urgent: Vec<(String, ResourceKind)>,
    predicted: Vec<(String, ResourceKind)>,
    speculative: HashSet<String>,
    budget_deferred: HashSet<String>,
}

impl AssetPlan {
    fn warm_urgent(&mut self, path: String, kind: ResourceKind) {
        if kind == ResourceKind::Video || self.critical.contains_key(&path) {
            return;
        }
        if let Some(index) = self
            .predicted
            .iter()
            .position(|(candidate, _)| candidate == &path)
        {
            self.predicted.remove(index);
            self.urgent.push((path, kind));
        } else if self.speculative.insert(path.clone()) {
            self.urgent.push((path, kind));
        }
    }

    fn warm_predicted(&mut self, path: String, kind: ResourceKind) {
        if kind != ResourceKind::Video
            && !self.critical.contains_key(&path)
            && self.speculative.insert(path.clone())
        {
            self.predicted.push((path, kind));
        }
    }

    fn require(&mut self, path: String, kind: ResourceKind) {
        if kind == ResourceKind::Video {
            return;
        }
        self.urgent.retain(|(candidate, _)| candidate != &path);
        self.predicted.retain(|(candidate, _)| candidate != &path);
        self.speculative.remove(&path);
        self.budget_deferred.remove(&path);
        self.critical.insert(path, kind);
    }

    fn speculative_assets(&self) -> impl Iterator<Item = &(String, ResourceKind)> {
        self.urgent
            .iter()
            .chain(self.predicted.iter().take(MAX_PREDICTED_ASSETS))
    }

    fn retains(&self, path: &str) -> bool {
        self.critical.contains_key(path)
            || self
                .speculative_assets()
                .any(|(candidate, _)| candidate == path)
    }

    fn fully_admitted(&self, cache: &LocalAssetCache) -> bool {
        self.critical
            .keys()
            .chain(self.speculative_assets().map(|(path, _)| path))
            .all(|path| cache.handles.contains_key(path) || self.budget_deferred.contains(path))
    }

    fn enforce_budget(
        &mut self,
        cache: &mut LocalAssetCache,
        maximum: usize,
        mut bytes: impl FnMut(&UntypedHandle) -> Option<usize>,
    ) -> bool {
        let mut remaining = maximum;
        let mut unaccounted = false;
        let mut deferred = Vec::new();
        for (path, _) in self.speculative_assets() {
            let Some(handle) = cache.handles.get(path) else {
                continue;
            };
            match bytes(handle) {
                Some(size) if size <= remaining => remaining -= size,
                Some(_) => deferred.push(path.clone()),
                None => unaccounted = true,
            }
        }
        for path in deferred {
            cache.handles.remove(&path);
            self.budget_deferred.insert(path);
        }
        unaccounted
    }
}

#[derive(Default)]
pub(crate) struct PrefetchState {
    initialized: bool,
    scene: String,
    cursor: usize,
    ended: bool,
    background: Option<String>,
    previous_background: Option<String>,
    mini_avatar: Option<String>,
    sequence_frames: HashMap<String, Vec<String>>,
    mask_images: HashMap<String, (Option<String>, Option<String>)>,
    sprites: HashMap<String, String>,
    vocal: Option<String>,
    bgm: Option<String>,
    effects: HashMap<String, String>,
    particles: HashMap<String, Option<String>>,
    lut: Option<String>,
    loading_strategy: keine_core::LoadingStrategy,
    plan: AssetPlan,
}

impl PrefetchState {
    fn matches(&self, state: &GameState) -> bool {
        self.initialized
            && self.scene == state.current_scene
            && self.cursor == state.cursor
            && self.ended == state.ended
            && self.background == state.bg
            && self.previous_background.as_ref()
                == state
                    .bg_transition
                    .as_ref()
                    .and_then(|transition| transition.from.as_ref())
            && self.mini_avatar == state.mini_avatar
            && self.sequence_frames.len() == state.sprite_sequences.len()
            && state
                .sprite_sequences
                .iter()
                .all(|(id, sequence)| self.sequence_frames.get(id) == Some(&sequence.frames))
            && self.mask_images.len() == state.stage_masks.len()
            && state.stage_masks.iter().all(|(id, active)| {
                self.mask_images.get(id).is_some_and(|(image, texture)| {
                    image == &active.mask.image && texture == &active.mask.texture
                })
            })
            && self.vocal.as_ref()
                == state
                    .dialogue
                    .as_ref()
                    .and_then(|dialogue| dialogue.vocal.as_ref())
            && self.bgm == state.bgm.file
            && self.sprites.len() == state.sprites.len()
            && state
                .sprites
                .iter()
                .all(|(id, sprite)| self.sprites.get(id) == Some(&sprite.image))
            && self.effects.len() == state.looping_effects.len()
            && state
                .looping_effects
                .iter()
                .all(|(id, effect)| self.effects.get(id) == Some(&effect.file))
            && self.particles.len() == state.particle_effects.len()
            && state
                .particle_effects
                .iter()
                .all(|(id, effect)| self.particles.get(id) == Some(&effect.effect.texture))
            && self.lut.as_deref() == active_lut_preset(&state.camera_effect)
            && self.loading_strategy == state.loading_strategy
    }

    fn capture(&mut self, state: &GameState) {
        self.initialized = true;
        self.scene.clone_from(&state.current_scene);
        self.cursor = state.cursor;
        self.ended = state.ended;
        self.background.clone_from(&state.bg);
        self.previous_background = state
            .bg_transition
            .as_ref()
            .and_then(|transition| transition.from.clone());
        self.mini_avatar.clone_from(&state.mini_avatar);
        self.sequence_frames.clear();
        self.sequence_frames.extend(
            state
                .sprite_sequences
                .iter()
                .map(|(id, sequence)| (id.clone(), sequence.frames.clone())),
        );
        self.mask_images.clear();
        self.mask_images
            .extend(state.stage_masks.iter().map(|(id, active)| {
                (
                    id.clone(),
                    (active.mask.image.clone(), active.mask.texture.clone()),
                )
            }));
        self.vocal = state
            .dialogue
            .as_ref()
            .and_then(|dialogue| dialogue.vocal.clone());
        self.bgm.clone_from(&state.bgm.file);
        self.sprites.clear();
        self.sprites.extend(
            state
                .sprites
                .iter()
                .map(|(id, sprite)| (id.clone(), sprite.image.clone())),
        );
        self.effects.clear();
        self.effects.extend(
            state
                .looping_effects
                .iter()
                .map(|(id, effect)| (id.clone(), effect.file.clone())),
        );
        self.particles.clear();
        self.particles.extend(
            state
                .particle_effects
                .iter()
                .map(|(id, effect)| (id.clone(), effect.effect.texture.clone())),
        );
        self.lut = active_lut_preset(&state.camera_effect).map(str::to_owned);
        self.loading_strategy.clone_from(&state.loading_strategy);
    }
}

pub fn prefetch_local_assets(
    state: Res<GameState>,
    config: Res<GameConfigResource>,
    manifest: Res<LocalAssetManifest>,
    loaded_assets: (
        Res<ImageRoleRegistry>,
        Res<ImageDimensions>,
        crate::runtime::audio::CachedAudioSizes,
    ),
    asset_server: Res<AssetServer>,
    mut cache: ResMut<LocalAssetCache>,
    mut previous: Local<PrefetchState>,
) {
    let (image_roles, image_sizes, audio_sizes) = loaded_assets;
    let rebuild = cache.is_added()
        || !previous.matches(&state)
        || manifest.is_changed()
        || config.is_changed();
    if rebuild {
        previous.capture(&state);
        previous.plan = build_asset_plan(&state, &config, &manifest);
        cache.handles.retain(|path, _| previous.plan.retains(path));
        for (path, kind) in &previous.plan.critical {
            cache
                .handles
                .entry(path.clone())
                .or_insert_with(|| load_handle(&asset_server, &image_roles, path.clone(), *kind));
        }
        cache.critical = previous.plan.critical.keys().cloned().collect();
    } else if previous.plan.fully_admitted(&cache)
        && !image_sizes.is_changed()
        && !audio_sizes.is_changed()
    {
        return;
    }

    let unaccounted = previous
        .plan
        .enforce_budget(&mut cache, MAX_SPECULATIVE_BYTES, |handle| {
            if matches!(asset_server.load_state(handle.id()), LoadState::Failed(_)) {
                return Some(usize::MAX);
            }
            if handle.type_id() == std::any::TypeId::of::<Image>() {
                image_sizes.cached_bytes(handle)
            } else {
                audio_sizes.bytes(handle)
            }
        });

    let pending = |handle: &UntypedHandle| {
        matches!(
            asset_server.load_state(handle.id()),
            LoadState::NotLoaded | LoadState::Loading
        )
    };
    if cache.blocking_handles().any(pending) || unaccounted {
        return;
    }
    let speculative_in_flight = cache
        .handles
        .iter()
        .filter(|(path, handle)| !cache.critical.contains(*path) && pending(handle))
        .count();
    let available = MAX_SPECULATIVE_LOADS.saturating_sub(speculative_in_flight);
    let next = (available != 0)
        .then(|| {
            previous
                .plan
                .speculative_assets()
                .find(|(path, _)| {
                    !cache.handles.contains_key(path)
                        && !previous.plan.budget_deferred.contains(path)
                })
                .cloned()
        })
        .flatten();
    if let Some((path, kind)) = next {
        cache.handles.insert(
            path.clone(),
            load_handle(&asset_server, &image_roles, path, kind),
        );
    }
}

fn build_asset_plan(
    state: &GameState,
    config: &GameConfigResource,
    manifest: &LocalAssetManifest,
) -> AssetPlan {
    let mut plan = AssetPlan::default();
    if state.ended {
        plan.require(
            config.bg_path(&config.title_background),
            ResourceKind::Background,
        );
    }

    if let Some(background) = &state.bg {
        plan.require(config.bg_path(background), ResourceKind::Background);
    }
    if let Some(transition) = &state.bg_transition {
        if let Some(background) = &transition.from {
            plan.require(config.bg_path(background), ResourceKind::Background);
        }
        if !transition.to.is_empty() {
            plan.require(config.bg_path(&transition.to), ResourceKind::Background);
        }
    }
    for sprite in state.sprites.values() {
        plan.require(config.figure_path(&sprite.image), ResourceKind::Figure);
    }
    for sequence in state.sprite_sequences.values() {
        for frame in &sequence.frames {
            plan.warm_urgent(config.figure_path(frame), ResourceKind::Figure);
        }
    }
    if let Some(avatar) = &state.mini_avatar {
        plan.require(config.figure_path(avatar), ResourceKind::MiniAvatar);
    }
    if let Some(vocal) = state
        .dialogue
        .as_ref()
        .and_then(|dialogue| dialogue.vocal.as_ref())
    {
        plan.require(config.voice_path(vocal), ResourceKind::Voice);
    }
    if let Some(bgm) = &state.bgm.file {
        plan.require(config.bgm_path(bgm), ResourceKind::Bgm);
    }
    for effect in state.looping_effects.values() {
        plan.require(config.effect_path(&effect.file), ResourceKind::Effect);
    }
    for effect in state.particle_effects.values() {
        if let Some(texture) = effect
            .effect
            .texture
            .as_ref()
            .filter(|path| !path.is_empty())
        {
            plan.require(texture.clone(), ResourceKind::Particle);
        }
    }
    for active in state.stage_masks.values() {
        if let Some(image) = &active.mask.image {
            plan.require(image.clone(), ResourceKind::Particle);
        }
        if let Some(texture) = &active.mask.texture {
            plan.require(texture.clone(), ResourceKind::Particle);
        }
    }
    if let Some(lut) = active_lut_preset(&state.camera_effect) {
        plan.require(config.lut_path(lut), ResourceKind::Lut);
    }

    if state.loading_strategy.mode == keine_core::LoadingStrategyMode::Manual {
        for hint in &state.loading_strategy.resources {
            let (path, kind) = match hint.kind {
                keine_core::AssetHintKind::Background => {
                    (config.bg_path(&hint.path), ResourceKind::Background)
                }
                keine_core::AssetHintKind::Figure => {
                    (config.figure_path(&hint.path), ResourceKind::Figure)
                }
            };
            if state.loading_strategy.blocking {
                plan.require(path, kind);
            } else {
                plan.warm_urgent(path, kind);
            }
        }
        return plan;
    }

    // Predictions are admitted only after the currently visible state is
    // ready. This prevents title/gameplay latency from competing with a burst
    // of speculative decode work on slower CPUs and storage.
    let (scene_name, cursor) = if state.ended {
        (crate::scene::entry_scene(state), 0)
    } else {
        (state.current_scene.clone(), state.cursor)
    };
    if let Some(scene) = manifest.get(&scene_name) {
        let lookahead = usize::from(state.loading_strategy.lookahead.clamp(1, 500));
        let window = configured_action_window(cursor, lookahead);
        let nearby = scene
            .resources
            .iter()
            .filter(|resource| window.contains(&resource.action_index));
        let call_end = cursor.saturating_add(lookahead);
        let called = scene
            .sub_scenes
            .iter()
            .filter(|reference| (cursor..=call_end).contains(&reference.action_index))
            .filter_map(|reference| manifest.get(&reference.scene))
            .flat_map(|called| &called.resources)
            .filter(|resource| resource.action_index <= lookahead);

        // Current-scene resources have priority over calls. Count only distinct
        // predictions after excluding active resources, aliases and video.
        for resource in nearby.chain(called) {
            if resource.kind == ResourceKind::Video || resource.is_dynamic() {
                continue;
            }
            let path = resource.resolved_path(config);
            if state.loading_strategy.blocking {
                plan.require(path, resource.kind);
            } else {
                plan.warm_predicted(path, resource.kind);
                if plan.predicted.len() == MAX_PREDICTED_ASSETS {
                    break;
                }
            }
        }
    }
    plan
}

fn load_handle(
    asset_server: &AssetServer,
    image_roles: &ImageRoleRegistry,
    path: String,
    kind: ResourceKind,
) -> UntypedHandle {
    match kind {
        ResourceKind::Background => {
            crate::scene::images::load(asset_server, image_roles, path, ImageRole::BACKGROUND)
                .untyped()
        }
        ResourceKind::Figure | ResourceKind::MiniAvatar => {
            crate::scene::images::load(asset_server, image_roles, path, ImageRole::FIGURE).untyped()
        }
        ResourceKind::Particle | ResourceKind::Lut => {
            crate::scene::images::load(asset_server, image_roles, path, ImageRole::RAW).untyped()
        }
        ResourceKind::Voice | ResourceKind::Bgm | ResourceKind::Effect => {
            crate::runtime::audio::load_untyped(asset_server, path)
        }
        ResourceKind::Video => unreachable!("video prefetch is handled separately"),
    }
}

pub fn update_loading_gate(
    asset_server: Res<AssetServer>,
    cache: Res<LocalAssetCache>,
    fonts: Res<UiFonts>,
    mut gate: ResMut<AssetLoadingGate>,
) {
    if !gate.blocked && !cache.is_changed() && !fonts.is_changed() {
        return;
    }
    let pending = |id| {
        matches!(
            asset_server.load_state(id),
            LoadState::NotLoaded | LoadState::Loading
        )
    };
    gate.blocked = cache.blocking_handles().any(|handle| pending(handle.id()))
        || pending(fonts.text.id().untyped())
        || pending(fonts.icons.id().untyped());
}

#[cfg(test)]
mod tests {
    use super::*;
    use keine_loader::{ResourceRef, SourceSpan};

    #[test]
    fn inactive_lut_does_not_enter_the_prefetch_identity() {
        let mut state = keine_core::State::new();
        state.camera_effect.lut_preset = Some("warm".into());
        let mut previous = PrefetchState::default();
        previous.capture(&GameState(state.clone()));

        assert_eq!(previous.lut, None);
        state.camera_effect.lut_intensity = 0.5;
        assert!(!previous.matches(&GameState(state.clone())));
        previous.capture(&GameState(state));
        assert_eq!(previous.lut.as_deref(), Some("warm"));
    }

    #[test]
    fn typewriter_progress_does_not_rebuild_the_prefetch_set() {
        let mut state = keine_core::State::new();
        state.current_scene = "main".into();
        state.dialogue = Some(keine_core::state::Dialogue {
            speaker: "A".into(),
            speaker_color: None,
            text: "hello".into(),
            markup: "hello".into(),
            visible_chars: 1,
            pauses: Vec::new(),
            vocal: Some("line.ogg".into()),
            volume: 1.0,
            auto_advance: false,
        });
        let mut previous = PrefetchState::default();
        previous.capture(&GameState(state.clone()));

        state.dialogue.as_mut().unwrap().visible_chars = 2;
        assert!(previous.matches(&GameState(state.clone())));
        state.cursor += 1;
        assert!(!previous.matches(&GameState(state)));
    }

    #[test]
    fn playback_asset_plan_tracks_presentation_dependencies_at_the_same_cursor() {
        for case in [
            "background-exit",
            "avatar",
            "sequence",
            "mask-image",
            "mask-texture",
        ] {
            let mut state = GameState(keine_core::State::new());
            state.bg = Some("current.webp".into());
            state.bg_transition = Some(keine_core::state::BgTransition {
                from: Some("previous.webp".into()),
                to: "current.webp".into(),
                kind: keine_core::Transition::Fade(1.0),
                progress: 0.0,
                blocking: false,
            });
            state.mini_avatar = Some("avatar.webp".into());
            state.sprite_sequences.insert(
                "hero".into(),
                keine_core::SpriteSequenceState {
                    frames: vec!["hero-a.webp".into(), "hero-b.webp".into()],
                    fps: 10.0,
                    looped: false,
                    elapsed: 0.0,
                    frame: 0,
                    frame_durations: Vec::new(),
                    playback: None,
                },
            );
            state.stage_masks.insert(
                "mask".into(),
                keine_core::StageMaskState {
                    mask: keine_core::StageMask {
                        image: Some("mask.webp".into()),
                        texture: Some("fill.webp".into()),
                        ..Default::default()
                    },
                    current: 0.0,
                    from: 0.0,
                    target: 1.0,
                    elapsed: 0.0,
                    duration: 1.0,
                    blocking: false,
                    order: 0,
                },
            );
            let mut previous = PrefetchState::default();
            previous.capture(&state);
            let config = GameConfigResource(keine_core::config::GameConfig::default());
            let manifest = LocalAssetManifest::default();
            let before = build_asset_plan(&state, &config, &manifest);
            state.stage_masks.get_mut("mask").unwrap().elapsed = 0.25;
            state.stage_masks.get_mut("mask").unwrap().current = 0.25;
            state.sprite_sequences.get_mut("hero").unwrap().elapsed = 0.25;
            state.bg_transition.as_mut().unwrap().progress = 0.25;
            assert!(
                previous.matches(&state),
                "animation timing must not rebuild the asset plan"
            );
            match case {
                "background-exit" => state.bg_transition = None,
                "avatar" => state.mini_avatar = Some("new-avatar.webp".into()),
                "sequence" => {
                    state.sprite_sequences.get_mut("hero").unwrap().frames[1] =
                        "new-frame.webp".into()
                }
                "mask-image" => {
                    state.stage_masks.get_mut("mask").unwrap().mask.image =
                        Some("new-mask.webp".into())
                }
                "mask-texture" => {
                    state.stage_masks.get_mut("mask").unwrap().mask.texture =
                        Some("new-fill.webp".into())
                }
                _ => unreachable!(),
            }
            let after = build_asset_plan(&state, &config, &manifest);
            assert!(
                before.critical != after.critical || before.urgent != after.urgent,
                "case={case}"
            );
            assert!(
                !previous.matches(&state),
                "changed asset dependencies must refresh the loading gate: {case}"
            );
        }
    }

    #[test]
    fn prefetch_window_keeps_the_action_that_advanced_the_cursor() {
        let window = configured_action_window(12, 20);

        assert!(window.contains(&11));
        assert!(window.contains(&12));
        assert!(window.contains(&(12 + 20)));
        assert!(!window.contains(&10));
    }

    #[test]
    fn predicted_assets_are_retained_without_becoming_critical() {
        let mut plan = AssetPlan::default();
        plan.warm_predicted("background/later.webp".into(), ResourceKind::Background);
        plan.require("background/current.webp".into(), ResourceKind::Background);

        assert!(plan.retains("background/later.webp"));
        assert!(plan.retains("background/current.webp"));
        assert_eq!(plan.critical.len(), 1);
        assert!(plan.critical.contains_key("background/current.webp"));
    }

    #[test]
    fn speculative_plan_prioritizes_active_assets_and_bounds_predictions() {
        let mut plan = AssetPlan::default();
        for index in 0..MAX_PREDICTED_ASSETS + 2 {
            plan.warm_predicted(format!("voice/{index}.opus"), ResourceKind::Voice);
        }
        plan.warm_urgent("figure/animation.webp".into(), ResourceKind::Figure);

        let paths = plan
            .speculative_assets()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), MAX_PREDICTED_ASSETS + 1);
        assert_eq!(paths[0], "figure/animation.webp");
        assert!(!paths.contains(&format!("voice/{}.opus", MAX_PREDICTED_ASSETS + 1).as_str()));
    }

    #[test]
    fn speculative_budget_preserves_priority_and_never_evicts_current_assets() {
        for (size, expected) in [(4 * 1024 * 1024, 8), (64 * 1024 * 1024, 2)] {
            let mut images = Assets::<Image>::default();
            let mut cache = LocalAssetCache::default();
            let mut plan = AssetPlan::default();
            plan.require("current".into(), ResourceKind::Background);
            cache
                .handles
                .insert("current".into(), images.add(Image::default()).untyped());
            for index in 0..8 {
                let path = format!("predicted-{index}");
                plan.warm_predicted(path.clone(), ResourceKind::Figure);
                cache
                    .handles
                    .insert(path, images.add(Image::default()).untyped());
            }
            let before = (cache.handles.len() - 1) * size;
            assert!(!plan.enforce_budget(&mut cache, MAX_SPECULATIVE_BYTES, |_| Some(size)));
            assert!(cache.handles.contains_key("current"));
            assert_eq!(cache.handles.len() - 1, expected);
            for index in 0..8 {
                assert_eq!(
                    cache.handles.contains_key(&format!("predicted-{index}")),
                    index < expected
                );
            }
            assert!(plan.fully_admitted(&cache));
            println!(
                "speculative payload {size} bytes/asset: quantity-only {before} bytes -> budgeted {} bytes",
                expected * size
            );
        }
    }

    #[test]
    fn unknown_sizes_hold_admission_and_oversized_assets_stay_deferred() {
        let mut images = Assets::<Image>::default();
        let mut cache = LocalAssetCache::default();
        let mut plan = AssetPlan::default();
        plan.warm_urgent("animation".into(), ResourceKind::Figure);
        cache
            .handles
            .insert("animation".into(), images.add(Image::default()).untyped());
        assert!(plan.enforce_budget(&mut cache, 4, |_| None));
        assert_eq!(cache.handles.len(), 1);
        assert!(!plan.enforce_budget(&mut cache, 4, |_| Some(5)));
        assert!(cache.handles.is_empty());
        assert!(plan.fully_admitted(&cache));
        plan.require("animation".into(), ResourceKind::Figure);
        assert!(!plan.fully_admitted(&cache));
    }

    #[test]
    fn streamed_video_is_never_added_to_the_generic_asset_plan() {
        let mut plan = AssetPlan::default();
        plan.warm_predicted("video/opening.mp4".into(), ResourceKind::Video);
        plan.require("video/current.mp4".into(), ResourceKind::Video);

        assert!(plan.speculative_assets().next().is_none());
        assert!(plan.critical.is_empty());
    }

    #[test]
    fn dynamic_resource_templates_do_not_enter_speculative_prefetch() {
        let mut state = keine_core::State::new();
        state.current_scene = "main".into();
        state.ended = false;
        let mut manifest = LocalAssetManifest::default();
        manifest.insert(
            "main".into(),
            crate::runtime::resources::LocalSceneAssets {
                resources: vec![ResourceRef {
                    path: "characters/{route}.webp".into(),
                    kind: ResourceKind::Figure,
                    action_index: 1,
                    span: SourceSpan { line: 1, column: 1 },
                }],
                ..default()
            },
        );

        let plan = build_asset_plan(
            &GameState(state),
            &GameConfigResource(keine_core::config::GameConfig::default()),
            &manifest,
        );

        assert!(plan.speculative_assets().next().is_none());
        assert!(!plan.retains("characters/{route}.webp"));
    }

    #[test]
    fn lookahead_counts_distinct_assets_across_calls_and_keeps_blocking_requests() {
        use crate::runtime::resources::LocalSceneAssets;
        let mut state = GameState(keine_core::State::new());
        state.current_scene = "main".into();
        state.ended = false;
        let config = GameConfigResource(keine_core::config::GameConfig::default());
        let span = SourceSpan { line: 1, column: 1 };
        let voice = |index: usize| ResourceRef {
            path: format!("{index}.opus"),
            kind: ResourceKind::Voice,
            action_index: index,
            span,
        };
        let mut manifest = LocalAssetManifest::default();
        manifest.insert(
            "main".into(),
            LocalSceneAssets {
                resources: vec![voice(0), voice(0), voice(1)],
                sub_scenes: vec![keine_loader::SceneRef {
                    scene: "called".into(),
                    action_index: 2,
                    span,
                }],
                ..default()
            },
        );
        manifest.insert(
            "called".into(),
            LocalSceneAssets {
                resources: (1..=10).map(voice).collect(),
                ..default()
            },
        );
        let plan = build_asset_plan(&state, &config, &manifest);
        assert_eq!(plan.predicted.len(), MAX_PREDICTED_ASSETS);
        assert!(plan.retains(&config.voice_path("7.opus")));
        assert!(!plan.retains(&config.voice_path("8.opus")));
        state.loading_strategy.blocking = true;
        let plan = build_asset_plan(&state, &config, &manifest);
        assert_eq!(plan.critical.len(), 11);
        assert!(plan.critical.contains_key(&config.voice_path("10.opus")));
    }

    #[test]
    fn authored_wait_strategy_makes_lookahead_assets_critical() {
        let mut state = keine_core::State::new();
        state.current_scene = "main".into();
        state.ended = false;
        state.loading_strategy = keine_core::LoadingStrategy {
            lookahead: 2,
            blocking: true,
            ..default()
        };
        let mut manifest = LocalAssetManifest::default();
        manifest.insert(
            "main".into(),
            crate::runtime::resources::LocalSceneAssets {
                resources: vec![
                    ResourceRef {
                        path: "near.webp".into(),
                        kind: ResourceKind::Figure,
                        action_index: 2,
                        span: SourceSpan { line: 1, column: 1 },
                    },
                    ResourceRef {
                        path: "far.webp".into(),
                        kind: ResourceKind::Figure,
                        action_index: 3,
                        span: SourceSpan { line: 2, column: 1 },
                    },
                ],
                ..default()
            },
        );
        let config = GameConfigResource(keine_core::config::GameConfig::default());

        let plan = build_asset_plan(&GameState(state), &config, &manifest);

        assert!(plan.critical.contains_key(&config.figure_path("near.webp")));
        assert!(!plan.critical.contains_key(&config.figure_path("far.webp")));
    }

    #[test]
    fn authored_manual_strategy_uses_declared_hints() {
        let mut state = keine_core::State::new();
        state.current_scene = "main".into();
        state.ended = false;
        state.loading_strategy = keine_core::LoadingStrategy {
            mode: keine_core::LoadingStrategyMode::Manual,
            resources: vec![keine_core::AssetHint {
                path: "alice.webp".into(),
                kind: keine_core::AssetHintKind::Figure,
            }],
            ..default()
        };
        let config = GameConfigResource(keine_core::config::GameConfig::default());

        let plan = build_asset_plan(&GameState(state), &config, &LocalAssetManifest::default());

        assert!(plan.retains(&config.figure_path("alice.webp")));
        assert!(plan.critical.is_empty());
    }
}
