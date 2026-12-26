//! A single in-memory decision trace belongs to one authoring Preview.
//! No frame sampling, source snapshots, or player input in the IPC payload.
use super::*;
use crate::runtime::tick::{MAX_EDITOR_REPLAY_STEPS, finish_editor_presentation, fresh_preview};
use bevy::ecs::system::SystemParam;
use keine_authoring::{RouteAction, RouteStatus};
use keine_core::{InputValueType, State, StepResult, SystemMessageMode, step};

const MAX_DECISIONS: usize = 1024;
const MAX_FIELD_BYTES: usize = 4096;

enum Decision {
    ChoiceId(String),
    ChoiceText(String),
    Input(String, InputValueType, String),
    Confirm(Option<String>, String, bool),
}

struct Answer {
    scene: String,
    decision: Decision,
}

enum Destination {
    Dialogue(keine_core::state::DialogueKey),
    End(String),
}

#[derive(Resource, Default)]
pub(super) struct Route {
    status: RouteStatus,
    answers: Vec<Answer>,
    destination: Option<Destination>,
}

impl Route {
    fn recording(&self) -> bool {
        matches!(self.status, RouteStatus::Recording(_))
    }

    fn interrupt(&mut self) {
        if self.recording() {
            *self = Self {
                status: RouteStatus::Interrupted,
                ..default()
            };
        }
    }

    fn push(&mut self, answer: Answer) {
        let oversized = match &answer.decision {
            Decision::ChoiceId(key) | Decision::ChoiceText(key) => key.len() > MAX_FIELD_BYTES,
            Decision::Input(_, _, value) | Decision::Confirm(_, value, _) => {
                value.len() > MAX_FIELD_BYTES
            }
        };
        if oversized || self.answers.len() >= MAX_DECISIONS {
            self.interrupt();
            return;
        }
        self.answers.push(answer);
        self.status = RouteStatus::Recording(self.answers.len());
    }
}

// Capture only accepted decisions, before the driver resumes. Ordinary players
// have no Route resource and never allocate a trace.
#[derive(SystemParam)]
pub(crate) struct RouteCapture<'w>(Option<ResMut<'w, Route>>);

impl RouteCapture<'_> {
    pub(crate) fn interrupt(&mut self) {
        if let Some(route) = &mut self.0 {
            route.interrupt();
        }
    }

    pub(crate) fn choose(&mut self, state: &mut State, index: usize) {
        let Some(route) = self.0.as_deref_mut().filter(|r| r.recording()) else {
            return step::select_choice(state, index);
        };
        let Some(choice) = state
            .menu
            .as_ref()
            .and_then(|m| m.choices.get(index))
            .filter(|c| c.enabled)
        else {
            return;
        };
        let answer = Answer {
            scene: state.current_scene.clone(),
            decision: match &choice.source_id {
                Some(id) => Decision::ChoiceId(id.clone()),
                None => Decision::ChoiceText(choice.text.clone()),
            },
        };
        step::select_choice(state, index);
        if state.menu.is_none() {
            route.push(answer);
        }
    }

    pub(crate) fn submit(&mut self, state: &mut State) -> bool {
        let Some(route) = self.0.as_deref_mut().filter(|r| r.recording()) else {
            return step::submit_user_input(state);
        };
        let Some(input) = &state.user_input else {
            return false;
        };
        let answer = Answer {
            scene: state.current_scene.clone(),
            decision: Decision::Input(
                input.variable.clone(),
                input.value_type,
                input.value.clone(),
            ),
        };
        if !step::submit_user_input(state) {
            return false;
        }
        route.push(answer);
        true
    }

    pub(crate) fn resolve(&mut self, state: &mut State, confirmed: bool) -> bool {
        if let Some(route) = self.0.as_deref_mut().filter(|r| r.recording())
            && let Some(msg) = &state.system_message
            && msg.mode == SystemMessageMode::Confirm
        {
            route.push(Answer {
                scene: state.current_scene.clone(),
                decision: Decision::Confirm(
                    msg.result_variable.clone(),
                    msg.message.clone(),
                    confirmed,
                ),
            });
        }
        step::resolve_system_message(state, confirmed)
    }
}

pub(super) fn interrupt(world: &mut World) {
    if let Some(mut route) = world.get_resource_mut::<Route>() {
        route.interrupt();
    }
}

pub(super) fn source_changed(world: &mut World, restarted: bool) {
    if let Some(mut route) = world.get_resource_mut::<Route>() {
        if restarted {
            route.interrupt();
        }
        if route.destination.is_some() {
            route.status = RouteStatus::Ready(route.answers.len());
        }
    }
}

pub(super) fn status(world: &World) -> RouteStatus {
    world
        .get_resource::<Route>()
        .map(|route| route.status.clone())
        .unwrap_or_default()
}

pub(crate) fn control_route(world: &mut World, action: RouteAction) -> Result<(), &'static str> {
    let state = world
        .get_resource::<GameState>()
        .ok_or("Preview is not running")?;
    if action == RouteAction::Clear {
        world.insert_resource(Route::default());
        return Ok(());
    }
    if action == RouteAction::Finish {
        if !matches!(status(world), RouteStatus::Recording(_)) {
            return Err("Recording interrupted");
        }
        let destination = if state.ended && state.script_diagnostic.is_none() {
            Destination::End(state.current_scene.clone())
        } else if let Some(key) = state.current_dialogue_key().filter(|_| {
            !state.ended
                && state.script_diagnostic.is_none()
                && !state.presentation_blocked()
                && state.menu.is_none()
                && state.user_input.is_none()
        }) {
            Destination::Dialogue(key)
        } else {
            return Err("Finish on a dialogue line or at the ending");
        };
        let mut route = world.resource_mut::<Route>();
        route.destination = Some(destination);
        route.status = RouteStatus::Ready(route.answers.len());
        return Ok(());
    }
    if world.contains_resource::<crate::ui::title::ReturnToTitleTransition>()
        || world.contains_resource::<crate::ui::dialog::DialogRequest>()
    {
        return Err("Close the dialog or wait for the transition");
    }
    let initial = world
        .resource::<ContentProjectResource>()
        .0
        .initial_state()
        .map_err(|_| "Cannot read initial variables")?;
    let mut next = fresh_preview(state, &initial);
    next.current_scene = crate::scene::entry_scene(&next);
    // A failed initial script load can leave a title or placeholder scene.
    if !world
        .resource::<LocalAssetManifest>()
        .contains_key(&next.current_scene)
    {
        return Err("Sync the script before replaying");
    }
    next.ended = false;
    if action == RouteAction::Record {
        next.effect_queue.push(keine_core::EffectEvent::Stop);
        crate::runtime::script_driver::resume_for_tooling(&mut next);
    } else {
        let route = world.resource::<Route>();
        let destination = route.destination.as_ref().ok_or("No recorded route")?;
        if let Err((step, reason)) = replay(&mut next, &route.answers, destination) {
            let location = state_location(world, &next);
            world.resource_mut::<Route>().status =
                RouteStatus::Diverged(Box::new(keine_authoring::RouteFailure {
                    step,
                    reason: reason.into(),
                    location,
                }));
            return Ok(());
        }
        // Suppress historical side effects; only the destination is presented.
        next.effect_queue.push(keine_core::EffectEvent::Stop);
        if let Some(line) = &next.dialogue {
            next.vocal_event = Some(keine_core::VocalCue {
                file: line.vocal.clone(),
                volume: line.volume,
                fade_in: 0.,
                fade_out: 0.,
            });
        }
    }
    next.bgm.revision = state.bgm.revision.wrapping_add(1);
    next.stage_revision = state.stage_revision.wrapping_add(1);
    world.resource_mut::<GameState>().0 = next;
    if let Some(mut toggles) = world.get_resource_mut::<crate::ui::control_bar::ToggleStates>() {
        toggles.auto = false;
        toggles.skip = false;
    }
    keep_loading_frames_alive(world);
    if action == RouteAction::Record {
        world.insert_resource(Route {
            status: RouteStatus::Recording(0),
            ..default()
        });
    } else {
        let mut route = world.resource_mut::<Route>();
        route.status = RouteStatus::Replayed(route.answers.len());
    }
    Ok(())
}

// The candidate state is private until the entire route matches. Never use
// Block Replay's first-enabled-choice fallback or jump directly to a scene.
fn replay(
    state: &mut State,
    answers: &[Answer],
    destination: &Destination,
) -> Result<(), (usize, &'static str)> {
    let mut used = 0;
    let start = Instant::now();
    for _ in 0..MAX_EDITOR_REPLAY_STEPS {
        if start.elapsed() > Duration::from_secs(2) {
            break;
        }
        let result = step::step_preserving_presentation(state);
        // A live host normally drains these on every yield.
        state.shell_events.clear();
        state.host_commands.clear();
        state.effect_queue.clear();
        let pending = answers
            .get(used)
            .filter(|answer| answer.scene == state.current_scene)
            .map(|a| &a.decision);
        let failure = |reason| (used + 1, reason);
        match result {
            StepResult::AwaitClick => {
                if used == answers.len()
                    && let Destination::Dialogue(key) = destination
                    && state.current_dialogue_key().as_ref() == Some(key)
                {
                    return Ok(());
                }
                step::advance(state);
                continue;
            }
            StepResult::AwaitPresentation => {
                if let Some(message) = &state.system_message
                    && message.mode == SystemMessageMode::Confirm
                {
                    let Some(Decision::Confirm(variable, text, confirmed)) = pending else {
                        return Err(failure("Confirmation changed"));
                    };
                    if variable != &message.result_variable || text != &message.message {
                        return Err(failure("Confirmation changed"));
                    }
                    step::resolve_system_message(state, *confirmed);
                } else {
                    if !finish_editor_presentation(state) {
                        return Err(failure("Presentation stalled"));
                    }
                    continue;
                }
            }
            StepResult::AwaitChoice => {
                let Some(choice @ (Decision::ChoiceId(_) | Decision::ChoiceText(_))) = pending
                else {
                    return Err(failure("Unexpected choice"));
                };
                let mut matches = state
                    .menu
                    .iter()
                    .flat_map(|m| &m.choices)
                    .enumerate()
                    .filter(|(_, c)| {
                        c.enabled
                            && match choice {
                                Decision::ChoiceId(id) => c.source_id.as_ref() == Some(id),
                                Decision::ChoiceText(text) => {
                                    c.source_id.is_none() && c.text == *text
                                }
                                _ => false,
                            }
                    });
                let Some((index, _)) = matches.next().filter(|_| matches.next().is_none()) else {
                    return Err(failure("Choice missing, disabled or ambiguous"));
                };
                step::select_choice(state, index);
                if state.menu.is_some() {
                    return Err(failure("Choice failed"));
                }
            }
            StepResult::AwaitInput => {
                let Some(Decision::Input(variable, kind, value)) = pending else {
                    return Err(failure("Unexpected input"));
                };
                let input = state
                    .user_input
                    .as_mut()
                    .ok_or_else(|| failure("Unexpected input"))?;
                if &input.variable != variable || input.value_type != *kind {
                    return Err(failure("Input changed"));
                }
                input.value.clone_from(value);
                if !step::submit_user_input(state) {
                    return Err(failure("Input rejected"));
                }
            }
            StepResult::EndOfScene => {
                if used == answers.len()
                    && matches!(destination, Destination::End(scene) if scene == &state.current_scene)
                {
                    step::end_game(state);
                    return Ok(());
                }
                return Err(failure("Route ended early"));
            }
            StepResult::RuntimeError(_) => return Err(failure("Script error")),
            StepResult::ExecutionLimit => break,
        }
        used += 1;
    }
    Err((used + 1, "Replay limit reached"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use keine_core::{Action, SystemMessageSpec, Value};

    #[test]
    fn route_records_only_accepted_input_and_replays_negative_confirmation() {
        let mut world = World::new();
        world.insert_resource(Route {
            status: RouteStatus::Recording(0),
            ..default()
        });
        let mut params = SystemState::<RouteCapture>::new(&mut world);
        let mut initial = State::new();
        initial.current_scene = "main".into();
        initial.ended = false;
        initial.insert_scene(
            "main".into(),
            vec![
                Action::UserInput {
                    variable: "name".into(),
                    title: "Name".into(),
                    button: "OK".into(),
                },
                Action::SystemMessage {
                    spec: SystemMessageSpec {
                        mode: SystemMessageMode::Confirm,
                        title: String::new(),
                        message: "Continue?".into(),
                        confirm_text: "Yes".into(),
                        cancel_text: "No".into(),
                        result_variable: Some("confirmed".into()),
                    },
                },
                Action::Say {
                    speaker: String::new(),
                    text: "Done".into(),
                    options: default(),
                },
                Action::End,
            ],
        );
        let mut state = initial.clone();
        assert_eq!(step::step(&mut state), StepResult::AwaitInput);
        {
            let mut capture = params.get_mut(&mut world).unwrap();
            assert!(!capture.submit(&mut state));
            state.user_input.as_mut().unwrap().value = "美咲".into();
            assert!(capture.submit(&mut state));
            assert_eq!(step::step(&mut state), StepResult::AwaitPresentation);
            assert!(capture.resolve(&mut state, false));
        }
        assert_eq!(status(&world), RouteStatus::Recording(2));
        assert_eq!(step::step(&mut state), StepResult::AwaitClick);
        let answers = &world.resource::<Route>().answers;
        let mut next = initial.clone();
        replay(
            &mut next,
            answers,
            &Destination::Dialogue(state.current_dialogue_key().unwrap()),
        )
        .unwrap();
        assert_eq!(next.vars["name"], Value::Str("美咲".into()));
        assert_eq!(next.vars["confirmed"], Value::Bool(false));
        replay(&mut initial, answers, &Destination::End("main".into())).unwrap();
        assert!(initial.ended);
    }
}
