//! Source-preserving parser and lowering boundary for keine's native DSL.
//!
//! The lexer keeps every byte range, including whitespace and comments. The
//! lowering pass deliberately accepts only semantics that can be represented
//! exactly by today's typed core IR; accepted syntax is never routed through
//! the permissive WebGAL expression evaluator.

mod format;
mod v11;
mod variables;
pub use format::format_native_source;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::ops::Range;

use keine_core::model::eiyashou::MAX_EXPRESSION_DEPTH;

use keine_core::{
    Action, BlendMode, CameraShakeAxis, CameraShakeFalloff, CameraShakeSpec, CameraTargets,
    ChoiceTarget, Easing, EiyashouAssignOp, EiyashouBinaryOp, EiyashouChoice, EiyashouDialogue,
    EiyashouExpr, EiyashouListOperation, EiyashouPlace, EiyashouScalarType, EiyashouText,
    EiyashouTextPart, EiyashouType, EiyashouUnaryOp, PortraitStyle, Position, SayOptions,
    SpriteLayout, SpriteTransform, TransformPatch, Transition, Value, VideoMode, VideoSpec,
};

use crate::{Diagnostic, DiagnosticLevel, ParseReport, ParsedScene, ScriptLanguage, SourceSpan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeTokenKind {
    Identifier,
    Number,
    String,
    Punctuation,
    Operator,
    Whitespace,
    Comment,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeToken {
    pub kind: NativeTokenKind,
    pub range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSceneSyntax {
    pub name: String,
    /// Exact UTF-8 byte range of the scene identifier. Editor projections may
    /// replace this range without reconstructing the surrounding source.
    pub name_range: Range<usize>,
    pub range: Range<usize>,
}

/// Lossless syntax inventory used by editor-facing consumers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeDocument {
    pub tokens: Vec<NativeToken>,
    pub scenes: Vec<NativeSceneSyntax>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Converts UTF-8 byte offsets and zero-based Unicode scalar positions.
/// Newline and multibyte prefix indexes keep repeated span lookup logarithmic,
/// including files with many statements on a single line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLineIndex {
    starts: Vec<usize>,
    wide: Vec<(usize, usize)>,
}

impl SourceLineIndex {
    pub fn new(source: &str) -> Self {
        let mut index = Self {
            starts: vec![0],
            wide: Vec::new(),
        };
        let mut extra = 0;
        for (offset, character) in source.char_indices() {
            if character == '\n' {
                index.starts.push(offset + 1);
            }
            if character.len_utf8() > 1 {
                extra += character.len_utf8() - 1;
                index.wide.push((offset + character.len_utf8(), extra));
            }
        }
        index
    }

    fn extra_bytes(&self, offset: usize) -> usize {
        self.wide
            .partition_point(|(end, _)| *end <= offset)
            .checked_sub(1)
            .map_or(0, |i| self.wide[i].1)
    }

    pub fn span(&self, source: &str, offset: usize) -> SourceSpan {
        let offset = source.floor_char_boundary(offset.min(source.len()));
        let row = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.starts.get(row).copied().unwrap_or(0);
        SourceSpan {
            line: row + 1,
            column: offset - start - (self.extra_bytes(offset) - self.extra_bytes(start)) + 1,
        }
    }

    pub fn offset(&self, source: &str, row: usize, column: usize) -> usize {
        let Some(&start) = self.starts.get(row) else {
            return source.len();
        };
        let end = self.starts.get(row + 1).copied().unwrap_or(source.len());
        let line = &source[start..end];
        start
            + line
                .char_indices()
                .nth(column)
                .map_or(line.len(), |(offset, _)| offset)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NativeLanguage;

impl ScriptLanguage for NativeLanguage {
    fn name(&self) -> &'static str {
        "keine"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["shou"]
    }

    fn parse(&self, source: &str) -> ParseReport {
        let mut scenes = compile_native(source, true).1;
        if scenes.len() == 1 {
            return scenes.remove(0).report;
        }
        let mut report = ParseReport::default();
        report.diagnostics.push(error_at(
            source,
            0,
            "native sources are multi-scene; use ScriptLanguage::parse_scenes",
        ));
        report
    }

    fn parse_scenes(&self, source: &str) -> Vec<ParsedScene> {
        // Project loading validates the merged native scene set once, after
        // mount overrides have been resolved. That is the only scope in which
        // global Eiyashou declarations can be typed correctly across files.
        let (_, scenes) = compile_native(source, false);
        scenes
    }
}

pub fn parse_native_document(source: &str) -> NativeDocument {
    // A lossless editor document has no project declaration scope. Keep its
    // diagnostics lexical/syntactic; project validation supplies global type
    // and flow diagnostics after every `.shou` source has been loaded.
    compile_native(source, false).0
}

/// Lossless lexical inventory for highlighting/completion without action lowering.
pub fn native_tokens(source: &str) -> Vec<NativeToken> {
    lex(source).0
}

pub fn parse_native_scenes(source: &str) -> Vec<ParsedScene> {
    compile_native(source, true).1
}

/// Shared command inventory for the native parser and source-backed Block view.
pub fn is_native_dotted_command(name: &str) -> bool {
    v11::is_dotted_command(name)
}

/// Structured native calls own an editable child-row block in the source view.
pub fn is_native_structured_command(name: &str) -> bool {
    v11::is_structured_command(name)
}

pub use v11::native_stage_property_names;

/// Large named command field inventories shared with the source-backed Inspector.
pub fn native_expanded_fields(name: &str) -> Option<&'static [&'static str]> {
    v11::expanded_fields(name)
}

const PORTRAIT_STYLE_FIELDS: &[&str] = &[
    "scale",
    "brightness",
    "saturation",
    "contrast",
    "blur",
    "alpha",
];

/// Named options allowed after a text literal and optional voice ID.
pub fn native_text_argument_names() -> &'static [&'static str] {
    &["volume", "auto", "inherit_speaker"]
}

/// Control statements take precedence over a lexed identifier used as a voice ID.
pub fn native_text_voice_allowed(identifier: &str) -> bool {
    !matches!(identifier, "return" | "break")
}

/// Child rows require their parent's command rather than a global name table.
pub fn native_child_command_argument_names(parent: &str, child: &str) -> Option<Vec<&'static str>> {
    v11::child_signature(parent, child).map(|(_, fields)| fields.to_vec())
}

/// Named fields accepted by native commands, in source-editor presentation order.
/// Context-dependent child rows and editor widgets are intentionally separate.
pub fn native_command_argument_names(name: &str) -> Option<Vec<&'static str>> {
    if name == "style" {
        return Some(PORTRAIT_STYLE_FIELDS.to_vec());
    }
    if name == "pop" {
        return Some(vec!["into"]);
    }
    command_signature(name)
        .map(|(_, fields)| fields.to_vec())
        .or_else(|| v11::argument_names(name))
}

fn command_signature(name: &str) -> Option<(usize, &'static [&'static str])> {
    let signature: (usize, &[&str]) = match name {
        "goto" | "call" | "wait" => (1, &[]),
        "background" => (
            1,
            &[
                "blocking",
                "transition",
                "x",
                "y",
                "alpha",
                "scale",
                "scale_x",
                "scale_y",
                "rotation",
                "blur",
                "width",
                "height",
            ],
        ),
        "sprite" => (
            2,
            &[
                "blocking",
                "position",
                "transition",
                "z",
                "blend",
                "layout",
                "x",
                "y",
                "alpha",
                "scale",
                "scale_x",
                "scale_y",
                "rotation",
                "blur",
                "width",
                "height",
                "brightness",
                "contrast",
                "saturation",
                "light",
            ],
        ),
        "hide" => (1, &["transition", "blocking"]),
        "camera.move" => (
            1,
            v11::expanded_fields("camera.move").expect("static camera command"),
        ),
        "camera.reset" => (1, &["duration", "easing", "blocking"]),
        "camera.shake" => (
            1,
            &[
                "amplitude",
                "frequency",
                "amplitude_randomness",
                "frequency_randomness",
                "duration",
                "axis",
                "falloff",
                "blocking",
            ],
        ),
        "sprite.focus" => (1, &[]),
        "sprite.focus.configure" => (
            0,
            &[
                "characters",
                "speaking",
                "others",
                "narration",
                "enabled",
                "duration",
                "easing",
            ],
        ),
        "move" => (2, &["duration", "easing", "blocking"]),
        "bgm" => (1, &["volume", "fade", "loop"]),
        "se" => (1, &["id", "loop", "volume", "fade", "fade_out"]),
        "video" => (1, &["skippable"]),
        _ => return None,
    };
    Some(signature)
}

fn compile_native(source: &str, validate_semantics: bool) -> (NativeDocument, Vec<ParsedScene>) {
    let lines = SourceLineIndex::new(source);
    let (tokens, lex_diagnostics) = lex_with_lines(source, &lines);
    let mut parser = Parser::new(source, &lines, &tokens, lex_diagnostics);
    let mut scenes = parser.parse_file();
    if validate_semantics {
        validate_eiyashou_semantics(&mut scenes);
    }
    let scene_syntax = std::mem::take(&mut parser.scene_syntax);
    let mut diagnostics = std::mem::take(&mut parser.document_diagnostics);
    // Keep lexical/document diagnostics first and scene traversal order intact.
    // Thousands of syntax errors must not turn deduplication into a prefix scan.
    let additional = {
        let mut seen = diagnostics.iter().collect::<HashSet<_>>();
        scenes
            .iter()
            .flat_map(|scene| scene.report.diagnostics.iter())
            .filter(|diagnostic| seen.insert(*diagnostic))
            .cloned()
            .collect::<Vec<_>>()
    };
    diagnostics.extend(additional);
    drop(parser);
    let document = NativeDocument {
        tokens,
        scenes: scene_syntax,
        diagnostics,
    };
    (document, scenes)
}

fn validate_eiyashou_semantics(scenes: &mut [ParsedScene]) {
    let diagnostics = {
        let inputs = scenes
            .iter()
            .map(|scene| {
                (
                    scene.report.actions.as_slice(),
                    scene.report.spans.as_slice(),
                )
            })
            .collect::<Vec<_>>();
        eiyashou_semantic_diagnostics(&inputs)
    };
    for (scene, diagnostics) in scenes.iter_mut().zip(diagnostics) {
        scene.report.diagnostics.extend(diagnostics);
    }
}

/// Analyze one complete Eiyashou declaration scope. Editor callers pass one
/// document; project loading passes every native scene after mount overrides
/// have been resolved, so global variables and stable IDs keep project-wide
/// semantics without teaching the runtime about source files.
pub(crate) fn eiyashou_semantic_diagnostics(
    scenes: &[(&[Action], &[SourceSpan])],
) -> Vec<Vec<Diagnostic>> {
    let mut diagnostics = vec![Vec::new(); scenes.len()];
    let mut declarations = HashMap::<String, (usize, usize, EiyashouExpr)>::new();
    let mut types = HashMap::<String, EiyashouType>::new();
    let mut source_ids = HashSet::<&str>::new();

    for (scene_index, (actions, _)) in scenes.iter().enumerate() {
        for (action_index, action) in actions.iter().enumerate() {
            let source_id = match action {
                Action::EiyashouSay(dialogue) => Some(&dialogue.source_id),
                Action::EiyashouMenu { choices, .. } => {
                    for choice in choices {
                        register_source_id(
                            &mut source_ids,
                            &choice.source_id,
                            scene_index,
                            action_index,
                            scenes,
                            &mut diagnostics,
                        );
                    }
                    None
                }
                _ => None,
            };
            if let Some(source_id) = source_id {
                register_source_id(
                    &mut source_ids,
                    source_id,
                    scene_index,
                    action_index,
                    scenes,
                    &mut diagnostics,
                );
            }
            if let Action::EiyashouSet {
                target: EiyashouPlace::Variable(name),
                expression,
                initialize_once: true,
                ..
            } = action
                && declarations
                    .insert(
                        name.clone(),
                        (scene_index, action_index, expression.clone()),
                    )
                    .is_some()
            {
                push_semantic_error(
                    scenes,
                    &mut diagnostics,
                    scene_index,
                    action_index,
                    format!("variable `{name}` has more than one `let` declaration"),
                );
            }
        }
    }

    let mut remaining = declarations.keys().cloned().collect::<HashSet<_>>();
    loop {
        let before = remaining.len();
        for name in remaining.clone() {
            let (_, _, expression) = &declarations[&name];
            if let Ok(value_type) = infer_expression_type(expression, &types) {
                types.insert(name.clone(), value_type);
                remaining.remove(&name);
            }
        }
        if remaining.is_empty() || remaining.len() == before {
            break;
        }
    }
    for name in remaining {
        let (scene_index, action_index, expression) = &declarations[&name];
        let message = infer_expression_type(expression, &types)
            .err()
            .unwrap_or_else(|| "could not infer declaration type".into());
        push_semantic_error(
            scenes,
            &mut diagnostics,
            *scene_index,
            *action_index,
            format!("invalid declaration `{name}`: {message}"),
        );
    }

    for (scene_index, (actions, _)) in scenes.iter().enumerate() {
        for (action_index, action) in actions.iter().enumerate() {
            if let Err(message) = validate_action_types(action, &types) {
                push_semantic_error(scenes, &mut diagnostics, scene_index, action_index, message);
            }
        }
        for (action_index, message) in definite_initialization_errors(actions, &declarations) {
            push_semantic_error(scenes, &mut diagnostics, scene_index, action_index, message);
        }
    }
    diagnostics
}

fn register_source_id<'a>(
    source_ids: &mut HashSet<&'a str>,
    source_id: &'a str,
    scene_index: usize,
    action_index: usize,
    scenes: &[(&[Action], &[SourceSpan])],
    diagnostics: &mut [Vec<Diagnostic>],
) {
    if !source_ids.insert(source_id) {
        push_semantic_error(
            scenes,
            diagnostics,
            scene_index,
            action_index,
            format!("duplicate stable source id `{source_id}`"),
        );
    }
}

fn push_semantic_error(
    scenes: &[(&[Action], &[SourceSpan])],
    diagnostics: &mut [Vec<Diagnostic>],
    scene_index: usize,
    action_index: usize,
    message: impl Into<String>,
) {
    diagnostics[scene_index].push(Diagnostic {
        level: DiagnosticLevel::Error,
        span: scenes[scene_index]
            .1
            .get(action_index)
            .copied()
            .unwrap_or(SourceSpan { line: 1, column: 1 }),
        message: message.into(),
    });
}

fn infer_expression_type(
    expression: &EiyashouExpr,
    variables: &HashMap<String, EiyashouType>,
) -> Result<EiyashouType, String> {
    use EiyashouBinaryOp as Binary;
    use EiyashouScalarType as Scalar;
    use EiyashouType as Type;
    match expression {
        EiyashouExpr::Literal(value) => match value {
            Value::Bool(_) => Ok(Type::Scalar(Scalar::Bool)),
            Value::Int(_) => Ok(Type::Scalar(Scalar::Int)),
            Value::Float(_) => Ok(Type::Scalar(Scalar::Float)),
            Value::Str(_) => Ok(Type::Scalar(Scalar::String)),
            Value::Array(values) => infer_value_list_type(values),
        },
        EiyashouExpr::Variable(name) => variables
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown variable `{name}`")),
        EiyashouExpr::List(values) => {
            let mut scalar = None;
            for value in values {
                let Type::Scalar(next) = infer_expression_type(value, variables)? else {
                    return Err("nested lists are not allowed".into());
                };
                scalar = Some(merge_scalar_types(scalar, next)?);
            }
            scalar
                .map(Type::List)
                .ok_or_else(|| "empty list literals require `list(type)`".into())
        }
        EiyashouExpr::EmptyList(scalar) => Ok(Type::List(*scalar)),
        EiyashouExpr::Unary { op, value } => {
            let value = infer_expression_type(value, variables)?;
            match (op, value) {
                (EiyashouUnaryOp::Not, Type::Scalar(Scalar::Bool)) => {
                    Ok(Type::Scalar(Scalar::Bool))
                }
                (EiyashouUnaryOp::Negate, Type::Scalar(Scalar::Int)) => {
                    Ok(Type::Scalar(Scalar::Int))
                }
                (EiyashouUnaryOp::Negate, Type::Scalar(Scalar::Float)) => {
                    Ok(Type::Scalar(Scalar::Float))
                }
                _ => Err("invalid unary operand type".into()),
            }
        }
        EiyashouExpr::Binary { op, left, right } => {
            let left = infer_expression_type(left, variables)?;
            let right = infer_expression_type(right, variables)?;
            match op {
                Binary::And | Binary::Or => {
                    require_types(&left, &right, &Type::Scalar(Scalar::Bool))?;
                    Ok(Type::Scalar(Scalar::Bool))
                }
                Binary::Add if left == Type::Scalar(Scalar::String) => {
                    require_type(&right, &Type::Scalar(Scalar::String))?;
                    Ok(Type::Scalar(Scalar::String))
                }
                Binary::Add | Binary::Subtract | Binary::Multiply => {
                    numeric_result(&left, &right, false)
                }
                Binary::Divide => numeric_result(&left, &right, true),
                Binary::Remainder => {
                    require_types(&left, &right, &Type::Scalar(Scalar::Int))?;
                    Ok(Type::Scalar(Scalar::Int))
                }
                Binary::Equal | Binary::NotEqual => {
                    if types_compatible(&left, &right) {
                        Ok(Type::Scalar(Scalar::Bool))
                    } else {
                        Err("equality operands have incompatible types".into())
                    }
                }
                Binary::Less | Binary::LessEqual | Binary::Greater | Binary::GreaterEqual => {
                    numeric_result(&left, &right, false)?;
                    Ok(Type::Scalar(Scalar::Bool))
                }
                Binary::In => match right {
                    Type::List(item) if types_compatible(&left, &Type::Scalar(item)) => {
                        Ok(Type::Scalar(Scalar::Bool))
                    }
                    Type::List(_) => {
                        Err("membership value does not match list element type".into())
                    }
                    _ => Err("right side of `in` must be a list".into()),
                },
            }
        }
        EiyashouExpr::Index { list, index } => {
            require_type(
                &infer_expression_type(index, variables)?,
                &Type::Scalar(Scalar::Int),
            )?;
            if constant_int(index).is_some_and(|value| value < 0) {
                return Err("list indices must not be negative".into());
            }
            if let (EiyashouExpr::List(values), Some(index)) = (list.as_ref(), constant_int(index))
                && usize::try_from(index).is_ok_and(|index| index >= values.len())
            {
                return Err("list index is statically out of bounds".into());
            }
            match infer_expression_type(list, variables)? {
                Type::List(item) => Ok(Type::Scalar(item)),
                _ => Err("only lists can be indexed".into()),
            }
        }
        EiyashouExpr::Length(list) => match infer_expression_type(list, variables)? {
            Type::List(_) => Ok(Type::Scalar(Scalar::Int)),
            _ => Err("`.length` is only valid on a list".into()),
        },
    }
}

fn infer_value_list_type(values: &[Value]) -> Result<EiyashouType, String> {
    let expressions = values
        .iter()
        .cloned()
        .map(EiyashouExpr::Literal)
        .collect::<Vec<_>>();
    infer_expression_type(&EiyashouExpr::List(expressions), &HashMap::new())
}

fn merge_scalar_types(
    current: Option<EiyashouScalarType>,
    next: EiyashouScalarType,
) -> Result<EiyashouScalarType, String> {
    match current {
        None => Ok(next),
        Some(current) if current == next => Ok(current),
        Some(EiyashouScalarType::Int) if next == EiyashouScalarType::Float => {
            Ok(EiyashouScalarType::Float)
        }
        Some(EiyashouScalarType::Float) if next == EiyashouScalarType::Int => {
            Ok(EiyashouScalarType::Float)
        }
        _ => Err("list elements must have one scalar type".into()),
    }
}

fn numeric_result(
    left: &EiyashouType,
    right: &EiyashouType,
    divide: bool,
) -> Result<EiyashouType, String> {
    use EiyashouScalarType::{Float, Int};
    use EiyashouType::Scalar;
    match (left, right) {
        (Scalar(Int), Scalar(Int)) if !divide => Ok(Scalar(Int)),
        (Scalar(Int | Float), Scalar(Int | Float)) => Ok(Scalar(Float)),
        _ => Err("operator requires numeric operands".into()),
    }
}

fn require_types(
    left: &EiyashouType,
    right: &EiyashouType,
    expected: &EiyashouType,
) -> Result<(), String> {
    require_type(left, expected)?;
    require_type(right, expected)
}

fn require_type(actual: &EiyashouType, expected: &EiyashouType) -> Result<(), String> {
    (actual == expected)
        .then_some(())
        .ok_or_else(|| format!("expected {expected:?}, found {actual:?}"))
}

fn types_compatible(left: &EiyashouType, right: &EiyashouType) -> bool {
    left == right
        || matches!(
            (left, right),
            (
                EiyashouType::Scalar(EiyashouScalarType::Int),
                EiyashouType::Scalar(EiyashouScalarType::Float)
            ) | (
                EiyashouType::Scalar(EiyashouScalarType::Float),
                EiyashouType::Scalar(EiyashouScalarType::Int)
            ) | (
                EiyashouType::List(EiyashouScalarType::Int),
                EiyashouType::List(EiyashouScalarType::Float)
            ) | (
                EiyashouType::List(EiyashouScalarType::Float),
                EiyashouType::List(EiyashouScalarType::Int)
            )
        )
}

fn validate_action_types(
    action: &Action,
    variables: &HashMap<String, EiyashouType>,
) -> Result<(), String> {
    use EiyashouScalarType::{Bool, Float, Int, String as Text};
    use EiyashouType::{List, Scalar};
    let validate_text = |text: &EiyashouText| {
        for part in &text.parts {
            if let EiyashouTextPart::Expression(expression) = part
                && matches!(infer_expression_type(expression, variables)?, List(_))
            {
                return Err("lists cannot be interpolated directly".into());
            }
        }
        Ok(())
    };
    match action {
        Action::EiyashouSay(dialogue) => validate_text(&dialogue.text),
        Action::RequestInput { spec } => {
            use keine_core::InputValueType;
            let target = variables
                .get(&spec.variable)
                .ok_or_else(|| format!("unknown input variable `{}`", spec.variable))?;
            match (spec.value_type, target) {
                (InputValueType::String, Scalar(Text))
                | (InputValueType::Number, Scalar(Int | Float))
                | (InputValueType::Bool, Scalar(Bool)) => Ok(()),
                _ => Err(format!(
                    "input type does not match variable `{}`",
                    spec.variable
                )),
            }
        }
        Action::SystemMessage { spec } => match &spec.result_variable {
            Some(name) if variables.get(name) == Some(&Scalar(Bool)) => Ok(()),
            Some(name) => Err(format!("message result `{name}` must be a declared bool")),
            None => Ok(()),
        },
        Action::EiyashouMenu { prompt, choices } => {
            validate_text(prompt)?;
            for choice in choices {
                validate_text(&choice.text)?;
                if let Some(condition) = &choice.show_when {
                    require_type(&infer_expression_type(condition, variables)?, &Scalar(Bool))?;
                }
            }
            Ok(())
        }
        Action::EiyashouSet {
            target,
            expression,
            operation,
            initialize_once,
        } => {
            let right = infer_expression_type(expression, variables)?;
            let target_type = match target {
                EiyashouPlace::Variable(name) => variables
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unknown variable `{name}`"))?,
                EiyashouPlace::Index { variable, index } => {
                    require_type(&infer_expression_type(index, variables)?, &Scalar(Int))?;
                    match variables.get(variable) {
                        Some(List(item)) => Scalar(*item),
                        Some(_) => return Err(format!("`{variable}` is not a list")),
                        None => return Err(format!("unknown variable `{variable}`")),
                    }
                }
            };
            if !types_compatible(&target_type, &right) {
                return Err("assignment type does not match its target".into());
            }
            if *initialize_once && !matches!(target, EiyashouPlace::Variable(_)) {
                return Err("`let` cannot initialize a list element".into());
            }
            if *operation == EiyashouAssignOp::Remainder
                && (target_type != Scalar(Int) || right != Scalar(Int))
            {
                return Err("`%=` requires int operands".into());
            }
            if *operation != EiyashouAssignOp::Replace {
                let operator = match operation {
                    EiyashouAssignOp::Add => EiyashouBinaryOp::Add,
                    EiyashouAssignOp::Subtract => EiyashouBinaryOp::Subtract,
                    EiyashouAssignOp::Multiply => EiyashouBinaryOp::Multiply,
                    EiyashouAssignOp::Divide => EiyashouBinaryOp::Divide,
                    EiyashouAssignOp::Remainder => EiyashouBinaryOp::Remainder,
                    EiyashouAssignOp::Replace => unreachable!(),
                };
                infer_expression_type(
                    &EiyashouExpr::Binary {
                        op: operator,
                        left: Box::new(type_placeholder(&target_type)),
                        right: Box::new(type_placeholder(&right)),
                    },
                    &HashMap::new(),
                )?;
            }
            Ok(())
        }
        Action::EiyashouList {
            variable,
            operation,
        } => {
            let Some(List(item)) = variables.get(variable) else {
                return Err(format!("`{variable}` is not a declared list"));
            };
            let item_type = Scalar(*item);
            match operation {
                EiyashouListOperation::Append(value) | EiyashouListOperation::Remove(value) => {
                    let value = infer_expression_type(value, variables)?;
                    if types_compatible(&item_type, &value) {
                        Ok(())
                    } else {
                        Err("list mutation value has the wrong type".into())
                    }
                }
                EiyashouListOperation::Clear => Ok(()),
                EiyashouListOperation::Insert { index, value } => {
                    require_type(&infer_expression_type(index, variables)?, &Scalar(Int))?;
                    if constant_int(index).is_some_and(|value| value < 0) {
                        return Err("list indices must not be negative".into());
                    }
                    let value = infer_expression_type(value, variables)?;
                    if types_compatible(&item_type, &value) {
                        Ok(())
                    } else {
                        Err("list insertion value has the wrong type".into())
                    }
                }
                EiyashouListOperation::Pop { index, into } => {
                    if let Some(index) = index {
                        require_type(&infer_expression_type(index, variables)?, &Scalar(Int))?;
                        if constant_int(index).is_some_and(|value| value < 0) {
                            return Err("list indices must not be negative".into());
                        }
                    }
                    let target = variables
                        .get(into)
                        .ok_or_else(|| format!("unknown pop target `{into}`"))?;
                    if types_compatible(&item_type, target) {
                        Ok(())
                    } else {
                        Err("pop target type does not match list element type".into())
                    }
                }
            }
        }
        Action::EiyashouJumpIf { condition, .. } => {
            require_type(&infer_expression_type(condition, variables)?, &Scalar(Bool))
        }
        Action::EiyashouSelectSpriteImageByCondition { variants, .. } => {
            for (condition, _) in variants {
                require_type(&infer_expression_type(condition, variables)?, &Scalar(Bool))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn type_placeholder(value_type: &EiyashouType) -> EiyashouExpr {
    let value = match value_type {
        EiyashouType::Scalar(EiyashouScalarType::Bool) => Value::Bool(false),
        EiyashouType::Scalar(EiyashouScalarType::Int) => Value::Int(0),
        EiyashouType::Scalar(EiyashouScalarType::Float) => Value::Float(0.0),
        EiyashouType::Scalar(EiyashouScalarType::String) => Value::Str(String::new()),
        EiyashouType::List(scalar) => return EiyashouExpr::EmptyList(*scalar),
    };
    EiyashouExpr::Literal(value)
}

fn constant_int(expression: &EiyashouExpr) -> Option<i64> {
    match expression {
        EiyashouExpr::Literal(Value::Int(value)) => Some(*value),
        EiyashouExpr::Unary {
            op: EiyashouUnaryOp::Negate,
            value,
        } => constant_int(value)?.checked_neg(),
        _ => None,
    }
}

fn definite_initialization_errors(
    actions: &[Action],
    declarations: &HashMap<String, (usize, usize, EiyashouExpr)>,
) -> Vec<(usize, String)> {
    if actions.is_empty() {
        return Vec::new();
    }
    let local_declarations = actions
        .iter()
        .filter_map(|action| match action {
            Action::EiyashouSet {
                target: EiyashouPlace::Variable(name),
                initialize_once: true,
                ..
            } => Some(name.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let entry = declarations
        .keys()
        .filter(|name| !local_declarations.contains(*name))
        .cloned()
        .collect::<HashSet<_>>();
    let labels = actions
        .iter()
        .enumerate()
        .filter_map(|(index, action)| match action {
            Action::Label(label) => Some((label.clone(), index)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut incoming = vec![None::<HashSet<String>>; actions.len()];
    incoming[0] = Some(entry);
    let mut queue = VecDeque::from([0usize]);
    while let Some(index) = queue.pop_front() {
        let mut after = incoming[index].clone().unwrap_or_default();
        if let Action::EiyashouSet {
            target: EiyashouPlace::Variable(name),
            initialize_once: true,
            ..
        } = &actions[index]
        {
            after.insert(name.clone());
        }
        for successor in action_successors(index, actions, &labels) {
            let changed = match &mut incoming[successor] {
                Some(existing) => {
                    let intersection = existing.intersection(&after).cloned().collect();
                    if *existing == intersection {
                        false
                    } else {
                        *existing = intersection;
                        true
                    }
                }
                slot @ None => {
                    *slot = Some(after.clone());
                    true
                }
            };
            if changed {
                queue.push_back(successor);
            }
        }
    }
    let mut errors = Vec::new();
    for index in 0..actions.len() {
        let Some(initialized) = &incoming[index] else {
            continue;
        };
        let mut reads = HashSet::new();
        collect_action_reads(&actions[index], &mut reads);
        for variable in reads.difference(initialized) {
            errors.push((
                index,
                format!("variable `{variable}` may be uninitialized on this path"),
            ));
        }
    }
    errors
}

fn action_successors<'a>(
    index: usize,
    actions: &'a [Action],
    labels: &'a HashMap<String, usize>,
) -> impl Iterator<Item = usize> + 'a {
    let next = (index + 1 < actions.len()).then_some(index + 1);
    let empty: &[EiyashouChoice] = &[];
    let (first, second, choices) = match &actions[index] {
        Action::Jump(label) => (labels.get(label).copied(), None, empty),
        Action::EiyashouJumpIf { label, .. } => (labels.get(label).copied(), next, empty),
        Action::EiyashouMenu { choices, .. } => (None, None, choices.as_slice()),
        Action::ChangeScene(_) | Action::End | Action::ReturnScene => (None, None, empty),
        _ => (next, None, empty),
    };
    first
        .into_iter()
        .chain(second)
        .chain(
            choices
                .iter()
                .filter_map(move |choice| match &choice.target {
                    ChoiceTarget::Label(label) => labels.get(label).copied(),
                    ChoiceTarget::Continue | ChoiceTarget::Assign(_) => next,
                    _ => None,
                }),
        )
}

pub(crate) fn collect_action_reads(action: &Action, reads: &mut HashSet<String>) {
    match action {
        Action::RequestInput { spec } => {
            reads.insert(spec.variable.clone());
        }
        Action::SystemMessage { spec } => reads.extend(spec.result_variable.iter().cloned()),
        Action::EiyashouSay(dialogue) => collect_text_reads(&dialogue.text, reads),
        Action::EiyashouMenu { prompt, choices } => {
            collect_text_reads(prompt, reads);
            for choice in choices {
                collect_text_reads(&choice.text, reads);
                if let Some(condition) = &choice.show_when {
                    collect_expression_reads(condition, reads);
                }
            }
        }
        Action::EiyashouSet {
            target,
            expression,
            initialize_once,
            ..
        } => {
            collect_expression_reads(expression, reads);
            match target {
                EiyashouPlace::Variable(name) if !initialize_once => {
                    reads.insert(name.clone());
                }
                EiyashouPlace::Index { variable, index } => {
                    reads.insert(variable.clone());
                    collect_expression_reads(index, reads);
                }
                _ => {}
            }
        }
        Action::EiyashouList {
            variable,
            operation,
        } => {
            reads.insert(variable.clone());
            match operation {
                EiyashouListOperation::Append(value) | EiyashouListOperation::Remove(value) => {
                    collect_expression_reads(value, reads)
                }
                EiyashouListOperation::Insert { index, value } => {
                    collect_expression_reads(index, reads);
                    collect_expression_reads(value, reads);
                }
                EiyashouListOperation::Pop { index, into } => {
                    if let Some(index) = index {
                        collect_expression_reads(index, reads);
                    }
                    reads.insert(into.clone());
                }
                EiyashouListOperation::Clear => {}
            }
        }
        Action::EiyashouJumpIf { condition, .. } => collect_expression_reads(condition, reads),
        Action::EiyashouSelectSpriteImageByCondition { variants, .. } => {
            for (condition, _) in variants {
                collect_expression_reads(condition, reads);
            }
        }
        _ => {}
    }
}

fn collect_text_reads(text: &EiyashouText, reads: &mut HashSet<String>) {
    for part in &text.parts {
        if let EiyashouTextPart::Expression(expression) = part {
            collect_expression_reads(expression, reads);
        }
    }
}

fn collect_expression_reads(expression: &EiyashouExpr, reads: &mut HashSet<String>) {
    match expression {
        EiyashouExpr::Variable(name) => {
            reads.insert(name.clone());
        }
        EiyashouExpr::List(values) => {
            for value in values {
                collect_expression_reads(value, reads);
            }
        }
        EiyashouExpr::Unary { value, .. } | EiyashouExpr::Length(value) => {
            collect_expression_reads(value, reads);
        }
        EiyashouExpr::Binary { left, right, .. } => {
            collect_expression_reads(left, reads);
            collect_expression_reads(right, reads);
        }
        EiyashouExpr::Index { list, index } => {
            collect_expression_reads(list, reads);
            collect_expression_reads(index, reads);
        }
        EiyashouExpr::Literal(_) | EiyashouExpr::EmptyList(_) => {}
    }
}

fn lex(source: &str) -> (Vec<NativeToken>, Vec<Diagnostic>) {
    let lines = SourceLineIndex::new(source);
    lex_with_lines(source, &lines)
}

fn lex_with_lines(source: &str, lines: &SourceLineIndex) -> (Vec<NativeToken>, Vec<Diagnostic>) {
    let error_at = |source: &str, offset: usize, message: String| {
        indexed_error_at(source, lines, offset, message)
    };
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut diagnostics = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        let start = cursor;
        let byte = bytes[cursor];
        if byte.is_ascii_whitespace() {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            push_token(&mut tokens, NativeTokenKind::Whitespace, start, cursor);
            continue;
        }
        if source[start..].starts_with("//") {
            cursor += 2;
            while cursor < bytes.len() && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            push_token(&mut tokens, NativeTokenKind::Comment, start, cursor);
            continue;
        }
        if source[start..].starts_with("/*") {
            cursor += 2;
            let mut depth = 1usize;
            while cursor < bytes.len() && depth > 0 {
                if source[cursor..].starts_with("/*") {
                    depth += 1;
                    cursor += 2;
                } else if source[cursor..].starts_with("*/") {
                    depth -= 1;
                    cursor += 2;
                } else {
                    cursor += source[cursor..].chars().next().unwrap().len_utf8();
                }
            }
            if depth != 0 {
                diagnostics.push(error_at(source, start, "unterminated block comment".into()));
            }
            push_token(&mut tokens, NativeTokenKind::Comment, start, cursor);
            continue;
        }
        if byte == b'"' {
            cursor += 1;
            let mut closed = false;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'\\' => {
                        cursor += 1;
                        if cursor < bytes.len() {
                            cursor += source[cursor..].chars().next().unwrap().len_utf8();
                        }
                    }
                    b'"' => {
                        cursor += 1;
                        closed = true;
                        break;
                    }
                    b'\n' | b'\r' => break,
                    _ => cursor += source[cursor..].chars().next().unwrap().len_utf8(),
                }
            }
            if !closed {
                diagnostics.push(error_at(
                    source,
                    start,
                    "unterminated string literal".into(),
                ));
            }
            push_token(&mut tokens, NativeTokenKind::String, start, cursor);
            continue;
        }
        let character = source[cursor..].chars().next().unwrap();
        if character == '_' || character.is_alphabetic() {
            cursor += character.len_utf8();
            while cursor < bytes.len() {
                let candidate = source[cursor..].chars().next().unwrap();
                if candidate == '_' || candidate.is_alphanumeric() {
                    cursor += candidate.len_utf8();
                } else {
                    break;
                }
            }
            push_token(&mut tokens, NativeTokenKind::Identifier, start, cursor);
            continue;
        }
        if byte.is_ascii_digit() {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'.' {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
            }
            if cursor < bytes.len() && matches!(bytes[cursor], b'e' | b'E') {
                cursor += 1;
                if cursor < bytes.len() && matches!(bytes[cursor], b'+' | b'-') {
                    cursor += 1;
                }
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
            }
            push_token(&mut tokens, NativeTokenKind::Number, start, cursor);
            continue;
        }
        let (kind, width) = if matches!(
            byte,
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b',' | b':' | b'@' | b'.'
        ) {
            (NativeTokenKind::Punctuation, 1)
        } else if matches!(
            byte,
            b'+' | b'-' | b'*' | b'/' | b'%' | b'=' | b'!' | b'<' | b'>'
        ) {
            let width =
                if cursor + 1 < bytes.len() && matches!(bytes[cursor + 1], b'=' | b'&' | b'|') {
                    2
                } else {
                    1
                };
            (NativeTokenKind::Operator, width)
        } else {
            diagnostics.push(error_at(
                source,
                start,
                format!("unexpected character {character:?}"),
            ));
            (NativeTokenKind::Unknown, character.len_utf8())
        };
        cursor += width;
        push_token(&mut tokens, kind, start, cursor);
    }
    (tokens, diagnostics)
}

fn push_token(tokens: &mut Vec<NativeToken>, kind: NativeTokenKind, start: usize, end: usize) {
    tokens.push(NativeToken {
        kind,
        range: start..end,
    });
}

struct Parser<'a> {
    source: &'a str,
    lines: &'a SourceLineIndex,
    tokens: &'a [NativeToken],
    significant: Vec<usize>,
    cursor: usize,
    document_diagnostics: Vec<Diagnostic>,
    scene_syntax: Vec<NativeSceneSyntax>,
    current_scene: String,
    local_variables: HashMap<String, String>,
    label_counter: usize,
    loop_end_labels: Vec<String>,
    source_occurrences: HashMap<String, usize>,
}

impl<'a> Parser<'a> {
    fn new(
        source: &'a str,
        lines: &'a SourceLineIndex,
        tokens: &'a [NativeToken],
        diagnostics: Vec<Diagnostic>,
    ) -> Self {
        let significant = tokens
            .iter()
            .enumerate()
            .filter_map(|(index, token)| {
                (!matches!(
                    token.kind,
                    NativeTokenKind::Whitespace | NativeTokenKind::Comment
                ))
                .then_some(index)
            })
            .collect();
        Self {
            source,
            lines,
            tokens,
            significant,
            cursor: 0,
            document_diagnostics: diagnostics,
            scene_syntax: Vec::new(),
            current_scene: String::new(),
            local_variables: HashMap::new(),
            label_counter: 0,
            loop_end_labels: Vec::new(),
            source_occurrences: HashMap::new(),
        }
    }

    fn parse_file(&mut self) -> Vec<ParsedScene> {
        let mut scenes = Vec::new();
        let mut names = std::collections::HashSet::new();
        while !self.eof() {
            let start = self.offset();
            if !self.eat("scene") {
                self.document_diagnostics
                    .push(self.error("expected `scene` declaration"));
                self.advance();
                continue;
            }
            let name_start = self.offset();
            let Some(name) = self.take_identifier() else {
                self.document_diagnostics
                    .push(self.error("expected scene name"));
                self.recover_top_level();
                continue;
            };
            let mut report = ParseReport::default();
            if !names.insert(name.clone()) {
                report
                    .diagnostics
                    .push(self.error(format!("duplicate scene name `{name}`")));
            }
            self.current_scene.clone_from(&name);
            self.local_variables.clear();
            self.source_occurrences.clear();
            if !self.eat("{") {
                report
                    .diagnostics
                    .push(self.error("expected `{` after scene name"));
                self.recover_top_level();
            } else {
                self.parse_block(&mut report);
            }
            if !self.local_variables.is_empty() {
                for action in &mut report.actions {
                    variables::resolve_local_references(action, &self.local_variables);
                }
            }
            let end = self.previous_end().max(start);
            self.scene_syntax.push(NativeSceneSyntax {
                name: name.clone(),
                name_range: name_start..name_start + name.len(),
                range: start..end,
            });
            scenes.push(ParsedScene {
                name: Some(name),
                report,
            });
        }

        if scenes.is_empty() {
            let mut report = ParseReport::default();
            report
                .diagnostics
                .extend(self.document_diagnostics.iter().cloned());
            if report.diagnostics.is_empty() {
                report.diagnostics.push(error_at(
                    self.source,
                    0,
                    "native source must declare at least one scene",
                ));
            }
            return vec![ParsedScene { name: None, report }];
        }
        if !self.document_diagnostics.is_empty() {
            scenes[0]
                .report
                .diagnostics
                .extend(self.document_diagnostics.iter().cloned());
        }
        scenes
    }

    fn parse_block(&mut self, report: &mut ParseReport) {
        if self.eat("}") {
            return;
        }
        loop {
            let start = self.offset();
            let actions = self.parse_statement(report);
            let span = self.lines.span(self.source, start);
            for action in actions {
                report.push(action, span);
            }
            if self.eat("}") {
                break;
            }
            if self.eof() {
                report
                    .diagnostics
                    .push(self.error_at(start, "unterminated scene block"));
                break;
            }
            if !self.eat(",") {
                report
                    .diagnostics
                    .push(self.error("expected `,` between statements"));
                self.recover_statement();
                if self.eat("}") {
                    break;
                }
            } else if self.peek_text() == Some("}") {
                report
                    .diagnostics
                    .push(self.error("trailing commas are not allowed"));
                self.eat("}");
                break;
            }
        }
    }

    fn parse_statement(&mut self, report: &mut ParseReport) -> Vec<Action> {
        let explicit_id = self.take_annotation(report);
        if self.peek_kind() == Some(NativeTokenKind::String) {
            return self.parse_narration(explicit_id, report);
        }
        let Some(name) = self.take_identifier() else {
            report.diagnostics.push(self.error("expected statement"));
            self.advance();
            return Vec::new();
        };
        match name.as_str() {
            "choice" => return self.parse_choice(explicit_id, report),
            "if" => return self.parse_if(report),
            "loop" => return self.parse_loop(report),
            "let" => return self.parse_let(false, report),
            "public" if self.eat("let") => return self.parse_let(true, report),
            "break" => return self.parse_break(report),
            "return" => {
                self.reject_annotation(explicit_id, report);
                return vec![Action::ReturnScene];
            }
            _ => {}
        }
        if self.eat(":") {
            return self.parse_dialogue(name, explicit_id, report);
        }
        self.reject_annotation(explicit_id, report);
        let mut dotted = name.clone();
        let mut dotted_end = self.cursor;
        while self
            .significant
            .get(dotted_end)
            .is_some_and(|index| self.text(*index) == ".")
            && self
                .significant
                .get(dotted_end + 1)
                .is_some_and(|index| self.tokens[*index].kind == NativeTokenKind::Identifier)
        {
            dotted.push('.');
            dotted.push_str(self.text(self.significant[dotted_end + 1]));
            dotted_end += 2;
        }
        if dotted_end > self.cursor
            && self
                .significant
                .get(dotted_end)
                .is_some_and(|index| self.text(*index) == "(")
            && is_native_dotted_command(&dotted)
        {
            self.cursor = dotted_end;
            if dotted == "camera.reset" {
                return self.parse_camera_reset(report).unwrap_or_default();
            }
            return self.parse_command(dotted, report).into_iter().collect();
        }
        if self.peek_text() == Some(".")
            || matches!(
                self.peek_text(),
                Some("=" | "+=" | "-=" | "*=" | "/=" | "%=" | "[")
            )
        {
            return self.parse_assignment_or_list(name, report);
        }
        if self.peek_text() == Some("(") {
            return self.parse_command(name, report).into_iter().collect();
        }
        report
            .diagnostics
            .push(self.error("expected assignment, list mutation, dialogue, or command"));
        self.skip_statement_shape();
        Vec::new()
    }

    fn parse_narration(
        &mut self,
        explicit_id: Option<String>,
        report: &mut ParseReport,
    ) -> Vec<Action> {
        let Some(text) = self.take_eiyashou_text(report) else {
            return Vec::new();
        };
        let options = self.take_dialogue_options(false, report);
        let source_id = self.source_id(explicit_id, "", &text);
        vec![Action::EiyashouSay(EiyashouDialogue {
            speaker: String::new(),
            speaker_color: None,
            text,
            options,
            source_id,
        })]
    }

    fn parse_dialogue(
        &mut self,
        speaker: String,
        explicit_id: Option<String>,
        report: &mut ParseReport,
    ) -> Vec<Action> {
        if self.eat("{") {
            let mut actions = Vec::new();
            if self.eat("}") {
                report
                    .diagnostics
                    .push(self.error("dialogue blocks must not be empty"));
                return actions;
            }
            loop {
                let entry_id = self.take_annotation(report);
                let Some(text) = self.take_eiyashou_text(report) else {
                    self.recover_statement();
                    break;
                };
                let options = self.take_dialogue_options(true, report);
                let source_id = self.source_id(entry_id, &speaker, &text);
                actions.push(Action::EiyashouSay(EiyashouDialogue {
                    speaker: speaker.clone(),
                    speaker_color: None,
                    text,
                    options,
                    source_id,
                }));
                if self.eat("}") {
                    break;
                }
                if !self.eat(",") {
                    report
                        .diagnostics
                        .push(self.error("expected `,` in dialogue block"));
                    self.recover_statement();
                    break;
                }
                if self.peek_text() == Some("}") {
                    report
                        .diagnostics
                        .push(self.error("trailing commas are not allowed"));
                    self.eat("}");
                    break;
                }
            }
            self.reject_annotation(explicit_id, report);
            return actions;
        }
        let Some(text) = self.take_eiyashou_text(report) else {
            report
                .diagnostics
                .push(self.error("expected string or dialogue block after `:`"));
            return Vec::new();
        };
        let options = self.take_dialogue_options(true, report);
        let source_id = self.source_id(explicit_id, &speaker, &text);
        vec![Action::EiyashouSay(EiyashouDialogue {
            speaker,
            speaker_color: None,
            text,
            options,
            source_id,
        })]
    }

    fn parse_choice(
        &mut self,
        explicit_id: Option<String>,
        report: &mut ParseReport,
    ) -> Vec<Action> {
        self.reject_annotation(explicit_id, report);
        let prompt = if self.eat("(") {
            let prompt = self
                .take_eiyashou_text(report)
                .unwrap_or_else(|| EiyashouText::literal(""));
            if !self.eat(")") {
                report
                    .diagnostics
                    .push(self.error("expected `)` after choice prompt"));
            }
            prompt
        } else {
            EiyashouText::literal("")
        };
        if !self.eat("{") {
            report
                .diagnostics
                .push(self.error("expected `{` after choice"));
            return Vec::new();
        }
        let mut choices = Vec::new();
        let mut branches = Vec::<(String, Vec<Action>)>::new();
        let merge_label = self.next_label("choice_merge");
        while !self.eof() && self.peek_text() != Some("}") {
            let option_id = self.take_annotation(report);
            let Some(text) = self.take_eiyashou_text(report) else {
                report
                    .diagnostics
                    .push(self.error("expected choice option text"));
                self.recover_statement();
                break;
            };
            let show_when = self
                .eat("when")
                .then(|| self.take_parenthesized_expression(report))
                .flatten();
            if !self.eat(":") {
                report
                    .diagnostics
                    .push(self.error("expected `:` after choice option"));
                self.recover_statement();
                break;
            }
            let label = self.next_label("choice_branch");
            let actions = if self.eat("{") {
                self.parse_nested_block(report)
            } else {
                self.parse_statement(report)
            };
            let target = if actions.is_empty() {
                ChoiceTarget::Label(merge_label.clone())
            } else {
                ChoiceTarget::Label(label.clone())
            };
            if !actions.is_empty() {
                branches.push((label, actions));
            }
            let source_id = self.source_id(option_id, "choice", &text);
            choices.push(EiyashouChoice {
                text,
                target,
                show_when,
                source_id,
            });
            if self.peek_text() == Some("}") {
                break;
            }
            if !self.eat(",") {
                report
                    .diagnostics
                    .push(self.error("expected `,` between choice options"));
                self.recover_statement();
                break;
            }
            if self.peek_text() == Some("}") {
                report
                    .diagnostics
                    .push(self.error("trailing commas are not allowed"));
                break;
            }
        }
        self.eat("}");
        if choices.is_empty() {
            report
                .diagnostics
                .push(self.error("choice must contain a valid option"));
            Vec::new()
        } else {
            if choices.len() == 1 {
                report.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Warning,
                    span: self.span(),
                    message: "choice has only one option".into(),
                });
            }
            let mut actions = vec![Action::EiyashouMenu { prompt, choices }];
            for (label, mut branch) in branches {
                actions.push(Action::Label(label));
                actions.append(&mut branch);
                actions.push(Action::Jump(merge_label.clone()));
            }
            actions.push(Action::Label(merge_label));
            actions
        }
    }

    fn take_annotation(&mut self, report: &mut ParseReport) -> Option<String> {
        if !self.eat("@") {
            return None;
        }
        match self.take_identifier() {
            Some(identifier) => Some(identifier),
            None => {
                report
                    .diagnostics
                    .push(self.error("expected identifier after `@`"));
                None
            }
        }
    }

    fn reject_annotation(&self, annotation: Option<String>, report: &mut ParseReport) {
        if annotation.is_some() {
            report.diagnostics.push(
                self.error("stable `@id` is only valid on dialogue, narration, and choice options"),
            );
        }
    }

    fn source_id(
        &mut self,
        explicit: Option<String>,
        speaker: &str,
        text: &EiyashouText,
    ) -> String {
        if let Some(explicit) = explicit {
            return explicit;
        }
        // Reserve for the literal payload before Debug adds its delimiters and
        // escapes. Keep the exact Debug bytes: these IDs persist in history.
        let literal_bytes: usize = text
            .parts
            .iter()
            .map(|part| match part {
                EiyashouTextPart::Literal(value) => value.len(),
                EiyashouTextPart::Expression(_) => 0,
            })
            .sum();
        let mut semantic =
            String::with_capacity(self.current_scene.len() + speaker.len() + literal_bytes + 64);
        write!(semantic, "{}\0{}\0{text:?}", self.current_scene, speaker)
            .expect("writing to a String cannot fail");
        let mut hash = 0xcbf29ce484222325u64;
        for byte in semantic.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let occurrence = self.source_occurrences.entry(semantic).or_default();
        *occurrence += 1;
        format!("{}:{hash:016x}:{}", self.current_scene, *occurrence)
    }

    fn next_label(&mut self, purpose: &str) -> String {
        let label = format!(
            "__eiyashou_{}_{}_{}",
            self.current_scene, purpose, self.label_counter
        );
        self.label_counter += 1;
        label
    }

    fn parse_nested_block(&mut self, report: &mut ParseReport) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.eat("}") {
            return actions;
        }
        loop {
            actions.extend(self.parse_statement(report));
            if self.eat("}") {
                break;
            }
            if self.eof() {
                report
                    .diagnostics
                    .push(self.error("unterminated statement block"));
                break;
            }
            if !self.eat(",") {
                report
                    .diagnostics
                    .push(self.error("expected `,` between statements"));
                self.recover_statement();
                if self.eat("}") {
                    break;
                }
            } else if self.peek_text() == Some("}") {
                report
                    .diagnostics
                    .push(self.error("trailing commas are not allowed"));
                self.eat("}");
                break;
            }
        }
        actions
    }

    fn take_eiyashou_text(&mut self, report: &mut ParseReport) -> Option<EiyashouText> {
        if self.peek_kind() != Some(NativeTokenKind::String) {
            return None;
        }
        let index = self.current_token_index()?;
        self.advance();
        let raw = self.text(index);
        let offset = self.tokens[index].range.start;
        Some(parse_eiyashou_text(
            self.source,
            self.lines,
            raw,
            offset,
            &mut report.diagnostics,
        ))
    }

    fn expression_from_indices(
        &self,
        indices: &[usize],
        report: &mut ParseReport,
    ) -> Option<EiyashouExpr> {
        if indices.is_empty() {
            report.diagnostics.push(self.error("expected expression"));
            return None;
        }
        let mut parser = ExpressionParser::new(self.source, self.tokens, indices);
        match parser.parse() {
            Ok(expression) => Some(expression),
            Err(message) => {
                let offset = indices
                    .get(parser.cursor.min(indices.len().saturating_sub(1)))
                    .map_or(self.offset(), |index| self.tokens[*index].range.start);
                report.diagnostics.push(self.error_at(offset, message));
                None
            }
        }
    }

    fn take_parenthesized_expression(&mut self, report: &mut ParseReport) -> Option<EiyashouExpr> {
        if !self.eat("(") {
            report
                .diagnostics
                .push(self.error("expected `(` before expression"));
            return None;
        }
        let start = self.cursor;
        let mut depth = 0usize;
        while !self.eof() {
            match self.peek_text() {
                Some("(") => {
                    depth += 1;
                    self.advance();
                }
                Some(")") if depth == 0 => break,
                Some(")") => {
                    depth -= 1;
                    self.advance();
                }
                _ => self.advance(),
            }
        }
        let indices = self.significant[start..self.cursor].to_vec();
        if !self.eat(")") {
            report
                .diagnostics
                .push(self.error("expected `)` after expression"));
        }
        self.expression_from_indices(&indices, report)
    }

    fn take_statement_expression(&mut self, report: &mut ParseReport) -> Option<EiyashouExpr> {
        let start = self.cursor;
        let mut depth = 0usize;
        while !self.eof() {
            match self.peek_text() {
                Some("(" | "[") => {
                    depth += 1;
                    self.advance();
                }
                Some(")" | "]") if depth > 0 => {
                    depth -= 1;
                    self.advance();
                }
                Some("," | "}") if depth == 0 => break,
                _ => self.advance(),
            }
        }
        let indices = self.significant[start..self.cursor].to_vec();
        self.expression_from_indices(&indices, report)
    }

    fn parse_let(&mut self, public: bool, report: &mut ParseReport) -> Vec<Action> {
        let Some(name) = self.take_identifier() else {
            report
                .diagnostics
                .push(self.error("expected variable name after `let`"));
            return Vec::new();
        };
        if !self.eat("=") {
            report
                .diagnostics
                .push(self.error("expected `=` in variable declaration"));
            return Vec::new();
        }
        self.take_statement_expression(report)
            .map(|expression| {
                let name = if public {
                    name
                } else {
                    self.local_variables
                        .entry(name)
                        .or_insert_with_key(|name| format!("{}::{name}", self.current_scene))
                        .clone()
                };
                vec![Action::EiyashouSet {
                    target: EiyashouPlace::Variable(name),
                    expression,
                    operation: EiyashouAssignOp::Replace,
                    initialize_once: true,
                }]
            })
            .unwrap_or_default()
    }

    fn parse_assignment_or_list(
        &mut self,
        variable: String,
        report: &mut ParseReport,
    ) -> Vec<Action> {
        if self.eat(".") {
            let Some(method) = self.take_identifier() else {
                report
                    .diagnostics
                    .push(self.error("expected list method after `.`"));
                return Vec::new();
            };
            let args = self.take_call_args(report);
            let expression = |argument: &Argument, report: &mut ParseReport| {
                self.expression_from_indices(&argument.token_indices, report)
            };
            let operation = match method.as_str() {
                "append" | "remove" => {
                    self.validate_signature(&method, &args, 1, &[], report);
                    args.first()
                        .and_then(|argument| expression(argument, report))
                        .map(|value| {
                            if method == "append" {
                                EiyashouListOperation::Append(value)
                            } else {
                                EiyashouListOperation::Remove(value)
                            }
                        })
                }
                "clear" => {
                    self.validate_signature(&method, &args, 0, &[], report);
                    Some(EiyashouListOperation::Clear)
                }
                "insert" => {
                    self.validate_signature(&method, &args, 2, &[], report);
                    args.first()
                        .and_then(|argument| expression(argument, report))
                        .zip(
                            args.get(1)
                                .and_then(|argument| expression(argument, report)),
                        )
                        .map(|(index, value)| EiyashouListOperation::Insert { index, value })
                }
                _ => {
                    report
                        .diagnostics
                        .push(self.error(format!("unknown list method `{method}`")));
                    None
                }
            };
            return operation
                .map(|operation| {
                    vec![Action::EiyashouList {
                        variable,
                        operation,
                    }]
                })
                .unwrap_or_default();
        }

        let target = if self.eat("[") {
            let start = self.cursor;
            let mut depth = 0usize;
            while !self.eof() {
                match self.peek_text() {
                    Some("[") => {
                        depth += 1;
                        self.advance();
                    }
                    Some("]") if depth == 0 => break,
                    Some("]") => {
                        depth -= 1;
                        self.advance();
                    }
                    _ => self.advance(),
                }
            }
            let indices = self.significant[start..self.cursor].to_vec();
            let index = self.expression_from_indices(&indices, report);
            if !self.eat("]") {
                report
                    .diagnostics
                    .push(self.error("expected `]` after list index"));
            }
            index.map(|index| EiyashouPlace::Index {
                variable: variable.clone(),
                index,
            })
        } else {
            Some(EiyashouPlace::Variable(variable))
        };
        let operator = match self.peek_text() {
            Some("=") => EiyashouAssignOp::Replace,
            Some("+=") => EiyashouAssignOp::Add,
            Some("-=") => EiyashouAssignOp::Subtract,
            Some("*=") => EiyashouAssignOp::Multiply,
            Some("/=") => EiyashouAssignOp::Divide,
            Some("%=") => EiyashouAssignOp::Remainder,
            _ => {
                report
                    .diagnostics
                    .push(self.error("expected assignment operator"));
                return Vec::new();
            }
        };
        self.advance();
        target
            .zip(self.take_statement_expression(report))
            .map(|(target, expression)| {
                vec![Action::EiyashouSet {
                    target,
                    expression,
                    operation: operator,
                    initialize_once: false,
                }]
            })
            .unwrap_or_default()
    }

    fn parse_if(&mut self, report: &mut ParseReport) -> Vec<Action> {
        let mut clauses = Vec::new();
        let Some(condition) = self.take_parenthesized_expression(report) else {
            return Vec::new();
        };
        if !self.eat("{") {
            report
                .diagnostics
                .push(self.error("expected `{` after if condition"));
            return Vec::new();
        }
        clauses.push((condition, self.parse_nested_block(report)));
        while self.eat("else") {
            if self.eat("if") {
                let Some(condition) = self.take_parenthesized_expression(report) else {
                    return Vec::new();
                };
                if !self.eat("{") {
                    report
                        .diagnostics
                        .push(self.error("expected `{` after else-if condition"));
                    return Vec::new();
                }
                clauses.push((condition, self.parse_nested_block(report)));
            } else {
                if !self.eat("{") {
                    report
                        .diagnostics
                        .push(self.error("expected `{` after else"));
                    return Vec::new();
                }
                let fallback = self.parse_nested_block(report);
                return self.lower_if(clauses, fallback);
            }
        }
        self.lower_if(clauses, Vec::new())
    }

    fn lower_if(
        &mut self,
        clauses: Vec<(EiyashouExpr, Vec<Action>)>,
        fallback: Vec<Action>,
    ) -> Vec<Action> {
        let end = self.next_label("if_end");
        let mut actions = Vec::new();
        for (condition, mut body) in clauses {
            let next = self.next_label("if_next");
            actions.push(Action::EiyashouJumpIf {
                condition,
                label: next.clone(),
                jump_when: false,
            });
            actions.append(&mut body);
            actions.push(Action::Jump(end.clone()));
            actions.push(Action::Label(next));
        }
        actions.extend(fallback);
        actions.push(Action::Label(end));
        actions
    }

    fn parse_loop(&mut self, report: &mut ParseReport) -> Vec<Action> {
        if !self.eat("{") {
            report
                .diagnostics
                .push(self.error("expected `{` after loop"));
            return Vec::new();
        }
        let start = self.next_label("loop_start");
        let end = self.next_label("loop_end");
        self.loop_end_labels.push(end.clone());
        let mut body = self.parse_nested_block(report);
        self.loop_end_labels.pop();
        let mut actions = vec![Action::Label(start.clone())];
        actions.append(&mut body);
        actions.push(Action::Jump(start));
        actions.push(Action::Label(end));
        actions
    }

    fn parse_break(&mut self, report: &mut ParseReport) -> Vec<Action> {
        match self.loop_end_labels.last() {
            Some(label) => vec![Action::Jump(label.clone())],
            None => {
                report
                    .diagnostics
                    .push(self.error("`break` is only valid inside a loop"));
                Vec::new()
            }
        }
    }

    fn parse_command(&mut self, name: String, report: &mut ParseReport) -> Option<Action> {
        let args = self.take_call_args(report);
        if v11::is_extension_command(&name) {
            return self.parse_v11_command(&name, &args, report);
        }
        let before = report.diagnostics.len();
        if name == "video"
            && (self.named_arg(&args, "loop").is_some() || self.named_arg(&args, "wait").is_some())
        {
            report.diagnostics.push(self.error(
                "video v1 has no `loop` or `wait` parameter; playback is always non-looping and blocking",
            ));
        }
        if let Some((positional, named)) = command_signature(&name) {
            self.validate_signature(&name, &args, positional, named, report);
        } else if name == "pop" {
            let positional = args
                .iter()
                .filter(|argument| argument.name.is_none())
                .count();
            if !(1..=2).contains(&positional) {
                report
                    .diagnostics
                    .push(self.error("`pop` requires a list and optional index"));
            }
            for name in args.iter().filter_map(|argument| argument.name.as_deref()) {
                if name != "into" {
                    report
                        .diagnostics
                        .push(self.error(format!("unknown named argument `{name}` for `pop`")));
                }
            }
        }
        if report.diagnostics.len() != before {
            return None;
        }
        let first = args.first();
        let action = match name.as_str() {
            "goto" | "call" => {
                let scene = first.and_then(|arg| self.argument_identifier(arg));
                match (name.as_str(), scene) {
                    ("goto", Some(scene)) => Some(Action::ChangeScene(scene)),
                    ("call", Some(scene)) => Some(Action::CallScene(scene)),
                    _ => {
                        report
                            .diagnostics
                            .push(self.error(format!("{name}(...) requires one scene identifier")));
                        None
                    }
                }
            }
            "wait" => match first.and_then(|arg| self.argument_duration(arg)) {
                Some(seconds) => Some(Action::Wait { seconds }),
                None => {
                    report
                        .diagnostics
                        .push(self.error("wait(...) requires an `ms` or `s` duration"));
                    None
                }
            },
            "background" => {
                let image = first.and_then(|arg| self.argument_identifier(arg));
                let transition = self.named_transition(&args, report);
                match image.as_deref() {
                    Some("none") => {
                        if args
                            .iter()
                            .filter_map(|arg| arg.name.as_deref())
                            .any(|name| !matches!(name, "transition" | "blocking"))
                        {
                            report.diagnostics.push(
                                self.error("background(none) cannot carry an initial transform"),
                            );
                            None
                        } else {
                            Some(Action::HideBg { transition })
                        }
                    }
                    Some(image) => Some(Action::ShowBg {
                        image: image.into(),
                        transition,
                        transform: self.v11_full_transform(&args, report)?,
                    }),
                    None => {
                        report.diagnostics.push(
                            self.error("background(...) requires a resource identifier or `none`"),
                        );
                        None
                    }
                }
            }
            "sprite" => {
                let slot = first.and_then(|arg| self.argument_identifier(arg));
                let image = args.get(1).and_then(|arg| self.argument_identifier(arg));
                let position = self.author_position(self.named_arg(&args, "position"), report)?;
                let z = self.checked_number(&args, "z", report)?.unwrap_or(0.0);
                if z.fract() != 0.0 || z < i32::MIN as f32 || z > i32::MAX as f32 {
                    report
                        .diagnostics
                        .push(self.error("`z` requires a 32-bit integer"));
                    return None;
                }
                let blend = match self.named_identifier(&args, "blend").as_deref() {
                    None | Some("alpha") => BlendMode::Alpha,
                    Some("add") => BlendMode::Add,
                    Some("multiply") => BlendMode::Multiply,
                    Some("screen") => BlendMode::Screen,
                    _ => {
                        report
                            .diagnostics
                            .push(self.error("unknown sprite blend mode"));
                        return None;
                    }
                };
                match (slot, image) {
                    (Some(id), Some(image)) => {
                        let filter = self.v11_filter_patch(&args, report)?;
                        let action = Action::ShowSprite {
                            id,
                            image,
                            position,
                            layout: self.v11_sprite_layout(&args, report)?,
                            transition: self.named_transition(&args, report),
                            transform: self.v11_full_transform(&args, report)?,
                            z_index: z as i32,
                            blend,
                        };
                        Some(if filter.is_empty() {
                            action
                        } else {
                            Action::SpriteVisual {
                                action: Box::new(action),
                                filter,
                            }
                        })
                    }
                    _ => {
                        report
                            .diagnostics
                            .push(self.error("sprite(...) requires slot and image identifiers"));
                        None
                    }
                }
            }
            "hide" => {
                let target = first.and_then(|arg| self.argument_sprite_target(arg));
                let transition = self.named_transition(&args, report);
                match target.as_deref() {
                    Some("*") => Some(Action::HideSprites {
                        prefix: String::new(),
                        transition,
                    }),
                    Some(prefix) if prefix.ends_with('*') => Some(Action::HideSprites {
                        prefix: prefix[..prefix.len() - 1].into(),
                        transition,
                    }),
                    Some(id) => Some(Action::HideSprite {
                        id: id.into(),
                        transition,
                    }),
                    None => {
                        report
                            .diagnostics
                            .push(self.error("hide(...) requires a sprite slot or `*`"));
                        None
                    }
                }
            }
            "camera.move" => self.camera_move(&args, report),
            "camera.shake" => self.camera_shake(&args, report),
            "sprite.focus" => match first.and_then(|arg| self.argument_identifier(arg)) {
                Some(speaker) => Some(Action::FocusPortrait {
                    speaker_id: (speaker != "none").then_some(speaker),
                }),
                None => {
                    report
                        .diagnostics
                        .push(self.error("sprite.focus(...) requires a speaker ID or `none`"));
                    None
                }
            },
            "sprite.focus.configure" => self.configure_sprite_focus(&args, report),
            "move" => {
                let id = first.and_then(|argument| self.argument_identifier(argument));
                let position = self.author_position(args.get(1), report);
                let duration = self.named_duration_checked(&args, "duration", report)?;
                let easing = self.named_easing(&args, "easing", report)?;
                match (id, position) {
                    (Some(id), Some(position)) => Some(Action::MoveSprite {
                        id,
                        position,
                        duration,
                        easing,
                        blocking: self.checked_bool(&args, "blocking", true, report)?,
                    }),
                    _ => {
                        report.diagnostics.push(
                            self.error("move(...) requires a sprite slot and named position"),
                        );
                        None
                    }
                }
            }
            "bgm" => {
                let file = self.v11_identifier(first, "BGM asset", report)?;
                Some(Action::EiyashouBgm {
                    file: (file != "none").then_some(file),
                    volume: self.v11_volume(&args, report)?,
                    fade_seconds: self.named_duration_checked(&args, "fade", report)?,
                    looped: self.checked_bool(&args, "loop", true, report)?,
                })
            }
            "se" => {
                let file = self.v11_identifier(first, "effect asset", report)?;
                if file == "none" {
                    report.diagnostics.push(
                        self.error("use `se.stop(id)` or `se.stop(*)` to stop sound effects"),
                    );
                    return None;
                }
                let volume = self.v11_volume(&args, report)?;
                let looped = self.checked_bool(&args, "loop", false, report)?;
                let id = match self.named_arg(&args, "id") {
                    Some(arg) => Some(self.v11_identifier(Some(arg), "effect ID", report)?),
                    None => None,
                };
                let fade = self.named_duration_checked(&args, "fade", report)?;
                let fade_out = self.named_duration_checked(&args, "fade_out", report)?;
                if looped && id.is_none() {
                    report
                        .diagnostics
                        .push(self.error("looping se requires an explicit `id`"));
                    return None;
                }
                if self.named_arg(&args, "fade_out").is_some() && looped {
                    report
                        .diagnostics
                        .push(self.error("`fade_out` requires a non-looping effect asset"));
                    return None;
                }
                // Basic effects keep compact IR; envelopes use SoundEffect.
                if looped && self.named_arg(&args, "fade").is_none() {
                    Some(Action::Effect {
                        file: Some(file),
                        volume,
                        id,
                    })
                } else if id.is_some()
                    || self.named_arg(&args, "fade").is_some()
                    || self.named_arg(&args, "fade_out").is_some()
                {
                    Some(Action::SoundEffect {
                        file: Some(file),
                        id,
                        volume,
                        looped,
                        fade,
                        fade_out,
                    })
                } else {
                    Some(Action::Effect {
                        file: Some(file),
                        volume,
                        id: None,
                    })
                }
            }
            "video" => {
                let file = first.and_then(|arg| self.argument_identifier(arg));
                file.map(|file| Action::PlayVideo {
                    video: VideoSpec {
                        id: file.clone(),
                        file,
                        looped: false,
                        muted: false,
                        alpha: 1.0,
                        skippable: self.named_bool(&args, "skippable").unwrap_or(true),
                        wait_for_finished: true,
                        mode: VideoMode::Fullscreen,
                    },
                })
            }
            "pop" => {
                let Some(variable) = first.and_then(|arg| self.argument_identifier(arg)) else {
                    report
                        .diagnostics
                        .push(self.error("pop(...) requires a list variable"));
                    return None;
                };
                let Some(into) = self.named_identifier(&args, "into") else {
                    report
                        .diagnostics
                        .push(self.error("pop(...) requires `into: target`"));
                    return None;
                };
                let index = args
                    .iter()
                    .filter(|argument| argument.name.is_none())
                    .nth(1)
                    .and_then(|argument| {
                        self.expression_from_indices(&argument.token_indices, report)
                    });
                Some(Action::EiyashouList {
                    variable,
                    operation: EiyashouListOperation::Pop { index, into },
                })
            }
            "setting" => {
                report
                    .diagnostics
                    .push(self.error("generic `setting(...)` is not part of Eiyashou v2.0"));
                None
            }
            _ => {
                report
                    .diagnostics
                    .push(self.error(format!("unknown native command `{name}`")));
                None
            }
        }?;
        if matches!(name.as_str(), "background" | "sprite" | "hide")
            && !self.checked_bool(&args, "blocking", true, report)?
        {
            Some(Action::Flow {
                action: Box::new(action),
                when: None,
                next: true,
            })
        } else {
            Some(action)
        }
    }

    fn take_call_args(&mut self, report: &mut ParseReport) -> Vec<Argument> {
        if !self.eat("(") {
            report.diagnostics.push(self.error("expected `(`"));
            return Vec::new();
        }
        let mut args = Vec::new();
        if self.eat(")") {
            return args;
        }
        loop {
            let start = self.cursor;
            let mut depth = 0usize;
            while !self.eof() {
                match self.peek_text() {
                    Some("(" | "[") => {
                        depth += 1;
                        self.advance();
                    }
                    Some(")") if depth == 0 => break,
                    Some(",") if depth == 0 => break,
                    Some(")" | "]") => {
                        depth = depth.saturating_sub(1);
                        self.advance();
                    }
                    _ => self.advance(),
                }
            }
            let tokens = &self.significant[start..self.cursor];
            let (name, value_tokens) = match tokens {
                [name, colon, value @ ..]
                    if self.text(*name) != "*" && self.text(*colon) == ":" =>
                {
                    (Some(self.text(*name).to_owned()), value)
                }
                _ => (None, tokens),
            };
            if value_tokens.is_empty() {
                report
                    .diagnostics
                    .push(self.error("argument must not be empty"));
            }
            args.push(Argument {
                name,
                token_indices: value_tokens.to_vec(),
            });
            if self.eat(")") {
                break;
            }
            if !self.eat(",") {
                report
                    .diagnostics
                    .push(self.error("expected `,` or `)` in argument list"));
                break;
            }
            if self.peek_text() == Some(")") {
                report
                    .diagnostics
                    .push(self.error("trailing commas are not allowed"));
                self.eat(")");
                break;
            }
        }
        let mut named = false;
        let mut seen = std::collections::HashSet::new();
        for arg in &args {
            if let Some(name) = &arg.name {
                named = true;
                if !seen.insert(name.clone()) {
                    report
                        .diagnostics
                        .push(self.error(format!("duplicate named argument `{name}`")));
                }
            } else if named {
                report
                    .diagnostics
                    .push(self.error("positional arguments must precede named arguments"));
            }
        }
        args
    }

    fn take_dialogue_options(&mut self, has_speaker: bool, report: &mut ParseReport) -> SayOptions {
        let mut options = SayOptions {
            vocal: self.take_optional_voice(),
            ..SayOptions::default()
        };
        let mut seen = std::collections::HashSet::new();
        while self.peek_text() == Some(",") {
            let name = self
                .significant
                .get(self.cursor + 1)
                .map(|index| self.text(*index));
            if !name.is_some_and(|name| native_text_argument_names().contains(&name))
                || self
                    .significant
                    .get(self.cursor + 2)
                    .map(|index| self.text(*index))
                    != Some(":")
            {
                break;
            }
            // An existing speaker named auto/volume remains a separate dialogue.
            if self.significant.get(self.cursor + 3).is_some_and(|index| {
                self.tokens[*index].kind == NativeTokenKind::String || self.text(*index) == "{"
            }) {
                break;
            }
            let name = name.unwrap().to_owned();
            self.advance();
            self.advance();
            self.advance();
            let start = self.cursor;
            while !self.eof() && !matches!(self.peek_text(), Some("," | "}")) {
                self.advance();
            }
            let arg = Argument {
                name: Some(name.clone()),
                token_indices: self.significant[start..self.cursor].to_vec(),
            };
            if !seen.insert(name.clone()) {
                report
                    .diagnostics
                    .push(self.error(format!("duplicate dialogue option `{name}`")));
            }
            if name == "volume" {
                match self.named_number(std::slice::from_ref(&arg), "volume") {
                    Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => {
                        options.volume = value as f32
                    }
                    _ => report
                        .diagnostics
                        .push(self.error("dialogue volume must be a number from 0 to 1")),
                }
            } else if let Some(value) = self.named_bool(std::slice::from_ref(&arg), &name) {
                match name.as_str() {
                    "auto" => options.auto_advance = value,
                    "inherit_speaker" if has_speaker => report.diagnostics.push(
                        self.error("`inherit_speaker` requires a line without an explicit speaker"),
                    ),
                    "inherit_speaker" => options.inherit_speaker = value,
                    _ => unreachable!(),
                }
            } else {
                report
                    .diagnostics
                    .push(self.error(format!("dialogue `{name}` must be true or false")));
            }
        }
        options
    }

    fn take_optional_voice(&mut self) -> Option<String> {
        if self.peek_text() != Some(",") {
            return None;
        }
        let saved = self.cursor;
        self.advance();
        let voice = self.take_identifier();
        // Standalone control statements take precedence over optional voice IDs.
        if voice.is_some()
            && voice.as_deref().is_some_and(native_text_voice_allowed)
            && matches!(self.peek_text(), Some("," | "}") | None)
        {
            voice
        } else {
            self.cursor = saved;
            None
        }
    }

    fn validate_signature(
        &self,
        command: &str,
        args: &[Argument],
        positional: usize,
        named: &[&str],
        report: &mut ParseReport,
    ) {
        let actual_positional = args
            .iter()
            .filter(|argument| argument.name.is_none())
            .count();
        if actual_positional != positional {
            report.diagnostics.push(self.error(format!(
                "`{command}` requires {positional} positional argument(s), found {actual_positional}"
            )));
        }
        for name in args.iter().filter_map(|argument| argument.name.as_deref()) {
            if !named.contains(&name) {
                report
                    .diagnostics
                    .push(self.error(format!("unknown named argument `{name}` for `{command}`")));
            }
        }
    }

    fn argument_identifier(&self, argument: &Argument) -> Option<String> {
        self.argument_identifier_text(argument).map(str::to_owned)
    }

    fn argument_identifier_text(&self, argument: &Argument) -> Option<&'a str> {
        match argument.token_indices.as_slice() {
            [index] if self.tokens[*index].kind == NativeTokenKind::Identifier => {
                Some(self.text(*index))
            }
            _ => None,
        }
    }

    fn argument_sprite_target(&self, argument: &Argument) -> Option<String> {
        match argument.token_indices.as_slice() {
            [index] if self.text(*index) == "*" => Some("*".into()),
            [index] if self.tokens[*index].kind == NativeTokenKind::Identifier => {
                Some(self.text(*index).into())
            }
            [prefix, star]
                if self.tokens[*prefix].kind == NativeTokenKind::Identifier
                    && self.text(*star) == "*" =>
            {
                Some(format!("{}*", self.text(*prefix)))
            }
            _ => None,
        }
    }

    fn argument_number(&self, argument: &Argument) -> Option<f64> {
        match argument.token_indices.as_slice() {
            [number] => self.text(*number).parse().ok(),
            [sign, number] if matches!(self.text(*sign), "+" | "-") => {
                let value = self.text(*number).parse::<f64>().ok()?;
                Some(if self.text(*sign) == "-" {
                    -value
                } else {
                    value
                })
            }
            _ => None,
        }
    }

    fn argument_bool(&self, argument: &Argument) -> Option<bool> {
        match self.argument_identifier_text(argument)? {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    fn argument_duration(&self, argument: &Argument) -> Option<f32> {
        if argument.token_indices.len() != 2 {
            return None;
        }
        let value = self.text(argument.token_indices[0]).parse::<f32>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        match self.text(argument.token_indices[1]) {
            "ms" => Some(value / 1000.0),
            "s" => Some(value),
            _ => None,
        }
    }

    fn named_arg<'b>(&self, args: &'b [Argument], name: &str) -> Option<&'b Argument> {
        args.iter()
            .find(|argument| argument.name.as_deref() == Some(name))
    }

    fn named_identifier(&self, args: &[Argument], name: &str) -> Option<String> {
        self.named_arg(args, name)
            .and_then(|argument| self.argument_identifier(argument))
    }

    fn named_number(&self, args: &[Argument], name: &str) -> Option<f64> {
        self.named_arg(args, name)
            .and_then(|argument| self.argument_number(argument))
    }

    fn named_bool(&self, args: &[Argument], name: &str) -> Option<bool> {
        self.named_arg(args, name)
            .and_then(|argument| self.argument_bool(argument))
    }

    fn named_duration_checked(
        &self,
        args: &[Argument],
        name: &str,
        report: &mut ParseReport,
    ) -> Option<f32> {
        let Some(argument) = self.named_arg(args, name) else {
            return Some(0.0);
        };
        match self.argument_duration(argument) {
            Some(duration) => Some(duration),
            None => {
                report.diagnostics.push(self.error(format!(
                    "`{name}` requires a non-negative `ms` or `s` duration"
                )));
                None
            }
        }
    }

    fn v11_full_transform(
        &self,
        args: &[Argument],
        report: &mut ParseReport,
    ) -> Option<SpriteTransform> {
        let mut transform = SpriteTransform::default();
        if let Some(scale) = self.v11_uniform_scale(args, report)? {
            transform.scale_x = scale;
            transform.scale_y = scale;
        }
        for (name, slot) in [
            ("x", &mut transform.offset_x),
            ("y", &mut transform.offset_y),
            ("alpha", &mut transform.alpha),
            ("scale_x", &mut transform.scale_x),
            ("scale_y", &mut transform.scale_y),
            ("rotation", &mut transform.rotation),
            ("blur", &mut transform.blur),
            ("width", &mut transform.width),
            ("height", &mut transform.height),
        ] {
            if let Some(value) = self.checked_number(args, name, report)? {
                *slot = value;
            }
        }
        Some(transform)
    }

    fn parse_camera_reset(&mut self, report: &mut ParseReport) -> Option<Vec<Action>> {
        let before = report.diagnostics.len();
        let args = self.take_call_args(report);
        let (positional, named) = command_signature("camera.reset").expect("static camera command");
        self.validate_signature("camera.reset", &args, positional, named, report);
        if report.diagnostics.len() != before {
            return None;
        }
        let targets = self.camera_targets(&args, report)?;
        let duration = self.named_duration_checked(&args, "duration", report)?;
        let easing = self.named_easing(&args, "easing", report)?;
        let blocking = self.checked_bool(&args, "blocking", true, report)?;
        Some(crate::adapter::camera::reset(
            targets, duration, easing, blocking,
        ))
    }

    fn camera_targets(&self, args: &[Argument], report: &mut ParseReport) -> Option<CameraTargets> {
        match args
            .first()
            .and_then(|arg| self.argument_identifier(arg))
            .as_deref()
        {
            Some("scene") => Some(CameraTargets::SCENE),
            Some("characters") => Some(CameraTargets::CHARACTERS),
            Some("all") => Some(CameraTargets::ALL),
            Some("none") => Some(CameraTargets::NONE),
            _ => {
                report.diagnostics.push(
                    self.error("camera target must be `scene`, `characters`, `all`, or `none`"),
                );
                None
            }
        }
    }

    fn checked_number(
        &self,
        args: &[Argument],
        name: &str,
        report: &mut ParseReport,
    ) -> Option<Option<f32>> {
        let Some(argument) = self.named_arg(args, name) else {
            return Some(None);
        };
        match self.argument_number(argument) {
            Some(value)
                if value.is_finite() && value >= f32::MIN as f64 && value <= f32::MAX as f64 =>
            {
                Some(Some(value as f32))
            }
            _ => {
                report.diagnostics.push(self.error(format!(
                    "`{name}` requires a finite number within the engine's range"
                )));
                None
            }
        }
    }

    fn checked_bool(
        &self,
        args: &[Argument],
        name: &str,
        default: bool,
        report: &mut ParseReport,
    ) -> Option<bool> {
        let Some(argument) = self.named_arg(args, name) else {
            return Some(default);
        };
        match self.argument_bool(argument) {
            Some(value) => Some(value),
            None => {
                report
                    .diagnostics
                    .push(self.error(format!("`{name}` requires `true` or `false`")));
                None
            }
        }
    }

    fn camera_move(&self, args: &[Argument], report: &mut ParseReport) -> Option<Action> {
        let targets = self.camera_targets(args, report)?;
        let mut transform = TransformPatch::default();
        let mut any = false;
        for name in [
            "x", "y", "alpha", "scale_x", "scale_y", "rotation", "blur", "width", "height",
        ] {
            let Some(value) = self.checked_number(args, name, report)? else {
                continue;
            };
            any = true;
            match name {
                "x" => transform.set_offset_x(value),
                "y" => transform.set_offset_y(value),
                "alpha" => transform.set_alpha(value),
                "scale_x" => transform.set_scale_x(value),
                "scale_y" => transform.set_scale_y(value),
                "rotation" => transform.set_rotation(value),
                "blur" => transform.set_blur(value),
                "width" => transform.set_width(value),
                "height" => transform.set_height(value),
                _ => unreachable!(),
            }
        }
        self.combined_camera_move(args, targets, any.then_some(transform), report)
    }

    fn configure_sprite_focus(
        &self,
        args: &[Argument],
        report: &mut ParseReport,
    ) -> Option<Action> {
        let Some(characters) = self.named_arg(args, "characters") else {
            report
                .diagnostics
                .push(self.error("sprite.focus.configure(...) requires `characters`"));
            return None;
        };
        let character_ids = self.portrait_character_ids(characters, report)?;
        let mut style = |name| {
            let Some(argument) = self.named_arg(args, name) else {
                report.diagnostics.push(self.error(format!(
                    "sprite.focus.configure(...) requires `{name}: style(...)`"
                )));
                return None;
            };
            self.portrait_style(argument, report)
        };
        let speaking = style("speaking")?;
        let others = style("others")?;
        let narration = style("narration")?;
        Some(Action::ConfigurePortraits {
            enabled: self.checked_bool(args, "enabled", true, report)?,
            character_ids,
            speaking,
            others,
            narration,
            duration: self.named_duration_checked(args, "duration", report)?,
            easing: self.named_easing(args, "easing", report)?,
        })
    }

    fn portrait_character_ids(
        &self,
        argument: &Argument,
        report: &mut ParseReport,
    ) -> Option<Vec<String>> {
        let tokens = &argument.token_indices;
        if tokens.len() < 2 || self.text(tokens[0]) != "[" || self.text(*tokens.last()?) != "]" {
            report
                .diagnostics
                .push(self.error("`characters` requires a list of sprite or character IDs"));
            return None;
        }
        let mut ids = Vec::new();
        let mut cursor = 1;
        while cursor < tokens.len() - 1 {
            if self.tokens[tokens[cursor]].kind != NativeTokenKind::Identifier {
                report
                    .diagnostics
                    .push(self.error("`characters` contains an invalid ID"));
                return None;
            }
            ids.push(self.text(tokens[cursor]).to_owned());
            cursor += 1;
            if cursor < tokens.len() - 1 {
                if self.text(tokens[cursor]) != "," || cursor + 1 == tokens.len() - 1 {
                    report
                        .diagnostics
                        .push(self.error("`characters` requires comma-separated IDs"));
                    return None;
                }
                cursor += 1;
            }
        }
        Some(ids)
    }

    fn portrait_style(
        &self,
        argument: &Argument,
        report: &mut ParseReport,
    ) -> Option<PortraitStyle> {
        let tokens = &argument.token_indices;
        if tokens.len() < 3
            || self.text(tokens[0]) != "style"
            || self.text(tokens[1]) != "("
            || self.text(*tokens.last()?) != ")"
        {
            report
                .diagnostics
                .push(self.error("portrait style requires `style(...)`"));
            return None;
        }
        let mut style = PortraitStyle::default();
        let mut seen = HashSet::new();
        let mut cursor = 2;
        while cursor < tokens.len() - 1 {
            if cursor + 2 >= tokens.len() - 1 || self.text(tokens[cursor + 1]) != ":" {
                report
                    .diagnostics
                    .push(self.error("portrait style requires named fields"));
                return None;
            }
            let name = self.text(tokens[cursor]);
            let value = self.text(tokens[cursor + 2]).parse::<f32>().ok();
            let Some(value) = value.filter(|value| value.is_finite()) else {
                report
                    .diagnostics
                    .push(self.error("portrait style requires finite numbers"));
                return None;
            };
            if !seen.insert(name) {
                report
                    .diagnostics
                    .push(self.error(format!("duplicate portrait style field `{name}`")));
                return None;
            }
            if !PORTRAIT_STYLE_FIELDS.contains(&name) {
                report
                    .diagnostics
                    .push(self.error(format!("unknown portrait style field `{name}`")));
                return None;
            }
            match name {
                "scale" => style.scale = value,
                "brightness" => style.brightness = value,
                "saturation" => style.saturation = value,
                "contrast" => style.contrast = value,
                "blur" => style.blur = value,
                "alpha" => style.alpha = value,
                _ => unreachable!("validated portrait style field"),
            }
            cursor += 3;
            if cursor < tokens.len() - 1 {
                if self.text(tokens[cursor]) != "," || cursor + 1 == tokens.len() - 1 {
                    report
                        .diagnostics
                        .push(self.error("portrait style requires comma-separated fields"));
                    return None;
                }
                cursor += 1;
            }
        }
        Some(style)
    }

    fn camera_shake(&self, args: &[Argument], report: &mut ParseReport) -> Option<Action> {
        let targets = self.camera_targets(args, report)?;
        let amplitude = self.checked_number(args, "amplitude", report)?;
        let frequency = self.checked_number(args, "frequency", report)?;
        let (Some(amplitude), Some(frequency)) = (amplitude, frequency) else {
            report
                .diagnostics
                .push(self.error("camera.shake(...) requires `amplitude` and `frequency`"));
            return None;
        };
        if amplitude < 0.0 || frequency < 0.0 {
            report
                .diagnostics
                .push(self.error("camera.shake amplitude and frequency must be non-negative"));
            return None;
        }
        let duration = self
            .named_arg(args, "duration")
            .and_then(|argument| self.argument_duration(argument));
        let Some(duration) = duration else {
            report.diagnostics.push(
                self.error("camera.shake(...) requires a non-negative `duration` in `ms` or `s`"),
            );
            return None;
        };
        let axis = match self.named_identifier(args, "axis").as_deref() {
            None | Some("both") => CameraShakeAxis::Both,
            Some("x") => CameraShakeAxis::X,
            Some("y") => CameraShakeAxis::Y,
            _ => {
                report
                    .diagnostics
                    .push(self.error("camera.shake axis must be `x`, `y`, or `both`"));
                return None;
            }
        };
        let falloff = match self.named_identifier(args, "falloff").as_deref() {
            None | Some("linear") => CameraShakeFalloff::Linear,
            Some("exponential") => CameraShakeFalloff::Exponential,
            _ => {
                report
                    .diagnostics
                    .push(self.error("camera.shake falloff must be `linear` or `exponential`"));
                return None;
            }
        };
        let randomness = self.camera_randomness(args, report)?;
        let action = Action::ShakeCamera {
            targets,
            shake: CameraShakeSpec {
                amplitude,
                frequency,
                duration,
                axis,
                falloff,
            },
            blocking: self.checked_bool(args, "blocking", true, report)?,
        };
        if randomness.is_zero() {
            Some(action)
        } else if let Action::ShakeCamera {
            targets,
            shake,
            blocking,
        } = action
        {
            Some(Action::ShakeCameraRandomized {
                targets,
                shake,
                randomness,
                blocking,
            })
        } else {
            None
        }
    }

    fn named_easing(
        &self,
        args: &[Argument],
        name: &str,
        report: &mut ParseReport,
    ) -> Option<Easing> {
        let Some(argument) = self.named_arg(args, name) else {
            return Some(Easing::Linear);
        };
        let easing = match self.argument_identifier(argument).as_deref() {
            Some("linear") => Easing::Linear,
            Some("ease_in") => Easing::EaseIn,
            Some("ease_out") => Easing::EaseOut,
            Some("ease_in_out") => Easing::EaseInOut,
            Some("in_out_quad") => Easing::InOutQuad,
            Some("out_cubic") => Easing::OutCubic,
            Some("in_out_cubic") => Easing::InOutCubic,
            Some("out_back") => Easing::OutBack,
            Some("out_bounce") => Easing::OutBounce,
            _ => {
                report
                    .diagnostics
                    .push(self.error(format!("unknown `{name}` value")));
                return None;
            }
        };
        Some(easing)
    }

    fn named_transition(&self, args: &[Argument], report: &mut ParseReport) -> Transition {
        let Some(argument) = self.named_arg(args, "transition") else {
            return Transition::Instant;
        };
        let tokens = &argument.token_indices;
        if tokens.len() == 1 && self.text(tokens[0]) == "instant" {
            return Transition::Instant;
        }
        if tokens.len() < 4
            || self.text(tokens[1]) != "("
            || self.text(*tokens.last().unwrap()) != ")"
        {
            report.diagnostics.push(self.error("malformed transition"));
            return Transition::Instant;
        }
        let raw = tokens
            .iter()
            .map(|index| self.text(*index))
            .collect::<String>();
        let Some((transition_name, duration)) = parse_transition_text(&raw) else {
            report
                .diagnostics
                .push(self.error("transition requires an `ms` or `s` duration"));
            return Transition::Instant;
        };
        match transition_name {
            "fade" => Transition::Fade(duration),
            "slide_from_left" => Transition::SlideFromLeft(duration),
            "slide_from_right" => Transition::SlideFromRight(duration),
            "crossfade" => Transition::Crossfade(duration),
            "wipe" => Transition::Wipe(duration),
            "dissolve" => Transition::Dissolve(duration),
            _ => {
                report.diagnostics.push(self.error("unknown transition"));
                Transition::Instant
            }
        }
    }

    fn skip_statement_shape(&mut self) {
        let mut depth = 0usize;
        while !self.eof() {
            match self.peek_text() {
                Some("{" | "(" | "[") => {
                    depth += 1;
                    self.advance();
                }
                Some("}" | ")" | "]") if depth > 0 => {
                    depth -= 1;
                    self.advance();
                }
                Some("," | "}") if depth == 0 => break,
                _ => self.advance(),
            }
        }
    }

    fn recover_statement(&mut self) {
        self.skip_statement_shape();
        if self.peek_text() == Some(",") {
            self.advance();
        }
    }

    fn recover_top_level(&mut self) {
        while !self.eof() && self.peek_text() != Some("scene") {
            self.advance();
        }
    }

    fn take_identifier(&mut self) -> Option<String> {
        if self.peek_kind() != Some(NativeTokenKind::Identifier) {
            return None;
        }
        let value = self.peek_text()?.to_owned();
        self.advance();
        Some(value)
    }

    fn eat(&mut self, expected: &str) -> bool {
        if self.peek_text() == Some(expected) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn advance(&mut self) {
        self.cursor = (self.cursor + 1).min(self.significant.len());
    }

    fn eof(&self) -> bool {
        self.cursor >= self.significant.len()
    }

    fn current_token_index(&self) -> Option<usize> {
        self.significant.get(self.cursor).copied()
    }

    fn peek_text(&self) -> Option<&'a str> {
        self.current_token_index().map(|index| self.text(index))
    }

    fn peek_kind(&self) -> Option<NativeTokenKind> {
        self.current_token_index()
            .map(|index| self.tokens[index].kind)
    }

    fn text(&self, index: usize) -> &'a str {
        &self.source[self.tokens[index].range.clone()]
    }

    fn offset(&self) -> usize {
        self.current_token_index()
            .map(|index| self.tokens[index].range.start)
            .unwrap_or(self.source.len())
    }

    fn previous_end(&self) -> usize {
        self.cursor
            .checked_sub(1)
            .and_then(|cursor| self.significant.get(cursor))
            .map(|index| self.tokens[*index].range.end)
            .unwrap_or(0)
    }

    fn span(&self) -> SourceSpan {
        self.lines.span(self.source, self.offset())
    }

    fn error(&self, message: impl Into<String>) -> Diagnostic {
        self.error_at(self.offset(), message)
    }

    fn error_at(&self, offset: usize, message: impl Into<String>) -> Diagnostic {
        indexed_error_at(self.source, self.lines, offset, message)
    }
}

struct ExpressionParser<'a> {
    source: &'a str,
    tokens: &'a [NativeToken],
    indices: &'a [usize],
    cursor: usize,
    depth: usize,
}

impl<'a> ExpressionParser<'a> {
    fn new(source: &'a str, tokens: &'a [NativeToken], indices: &'a [usize]) -> Self {
        Self {
            source,
            tokens,
            indices,
            cursor: 0,
            depth: 0,
        }
    }

    fn parse(&mut self) -> Result<EiyashouExpr, String> {
        self.validate_explicit_grouping()?;
        let expression = self.parse_or()?;
        if self.cursor != self.indices.len() {
            return Err(format!(
                "unexpected token `{}` in expression",
                self.peek().unwrap_or("")
            ));
        }
        Ok(expression)
    }

    fn validate_explicit_grouping(&mut self) -> Result<(), String> {
        let mut categories = vec![HashSet::new()];
        let mut delimiters = Vec::new();
        for (cursor, index) in self.indices.iter().enumerate() {
            self.cursor = cursor;
            let text = &self.source[self.tokens[*index].range.clone()];
            match text {
                "(" | "[" => {
                    if delimiters.len() >= MAX_EXPRESSION_DEPTH {
                        return Err(expression_depth_error());
                    }
                    delimiters.push((text, cursor));
                    categories.push(HashSet::new());
                }
                ")" | "]" => {
                    let Some((open, _)) = delimiters.pop() else {
                        return Err(format!("unmatched closing delimiter `{text}`"));
                    };
                    if !matches!((open, text), ("(", ")") | ("[", "]")) {
                        return Err(format!(
                            "mismatched closing delimiter `{text}` for `{open}`"
                        ));
                    }
                    if categories
                        .pop()
                        .is_some_and(|operators| operators.len() > 1)
                    {
                        return Err("comparison, membership, and logic operators require explicit parentheses when mixed".into());
                    }
                }
                "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                    if let Some(operators) = categories.last_mut() {
                        operators.insert("comparison");
                    }
                }
                "in" => {
                    if let Some(operators) = categories.last_mut() {
                        operators.insert("membership");
                    }
                }
                "and" | "or" => {
                    if let Some(operators) = categories.last_mut() {
                        operators.insert("logic");
                    }
                }
                _ => {}
            }
        }
        if let Some((open, cursor)) = delimiters.last() {
            self.cursor = *cursor;
            return Err(format!("unclosed delimiter `{open}`"));
        }
        self.cursor = 0;
        if categories.iter().any(|operators| operators.len() > 1) {
            Err("comparison, membership, and logic operators require explicit parentheses when mixed".into())
        } else {
            Ok(())
        }
    }

    fn parse_or(&mut self) -> Result<EiyashouExpr, String> {
        let mut expression = self.parse_and()?;
        while self.eat("or") {
            expression = binary(EiyashouBinaryOp::Or, expression, self.parse_and()?)?;
        }
        Ok(expression)
    }

    fn parse_and(&mut self) -> Result<EiyashouExpr, String> {
        let mut expression = self.parse_comparison()?;
        while self.eat("and") {
            expression = binary(EiyashouBinaryOp::And, expression, self.parse_comparison()?)?;
        }
        Ok(expression)
    }

    fn parse_comparison(&mut self) -> Result<EiyashouExpr, String> {
        let expression = self.parse_additive()?;
        let operation = match self.peek() {
            Some("==") => Some(EiyashouBinaryOp::Equal),
            Some("!=") => Some(EiyashouBinaryOp::NotEqual),
            Some("<") => Some(EiyashouBinaryOp::Less),
            Some("<=") => Some(EiyashouBinaryOp::LessEqual),
            Some(">") => Some(EiyashouBinaryOp::Greater),
            Some(">=") => Some(EiyashouBinaryOp::GreaterEqual),
            Some("in") => Some(EiyashouBinaryOp::In),
            _ => None,
        };
        let Some(operation) = operation else {
            return Ok(expression);
        };
        self.cursor += 1;
        let expression = binary(operation, expression, self.parse_additive()?)?;
        if matches!(
            self.peek(),
            Some("==" | "!=" | "<" | "<=" | ">" | ">=" | "in")
        ) {
            return Err("chained comparisons are not allowed".into());
        }
        Ok(expression)
    }

    fn parse_additive(&mut self) -> Result<EiyashouExpr, String> {
        let mut expression = self.parse_multiplicative()?;
        loop {
            let operation = match self.peek() {
                Some("+") => EiyashouBinaryOp::Add,
                Some("-") => EiyashouBinaryOp::Subtract,
                _ => break,
            };
            self.cursor += 1;
            expression = binary(operation, expression, self.parse_multiplicative()?)?;
        }
        Ok(expression)
    }

    fn parse_multiplicative(&mut self) -> Result<EiyashouExpr, String> {
        let mut expression = self.parse_unary()?;
        loop {
            let operation = match self.peek() {
                Some("*") => EiyashouBinaryOp::Multiply,
                Some("/") => EiyashouBinaryOp::Divide,
                Some("%") => EiyashouBinaryOp::Remainder,
                _ => break,
            };
            self.cursor += 1;
            expression = binary(operation, expression, self.parse_unary()?)?;
        }
        Ok(expression)
    }

    fn parse_unary(&mut self) -> Result<EiyashouExpr, String> {
        if self.depth >= MAX_EXPRESSION_DEPTH {
            return Err(expression_depth_error());
        }
        self.depth += 1;
        let result = self.parse_unary_inner().and_then(bounded_expression);
        self.depth -= 1;
        result
    }

    fn parse_unary_inner(&mut self) -> Result<EiyashouExpr, String> {
        if self.eat("not") {
            return Ok(EiyashouExpr::Unary {
                op: EiyashouUnaryOp::Not,
                value: Box::new(self.parse_unary()?),
            });
        }
        if self.eat("-") {
            return Ok(EiyashouExpr::Unary {
                op: EiyashouUnaryOp::Negate,
                value: Box::new(self.parse_unary()?),
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<EiyashouExpr, String> {
        let mut expression = self.parse_primary()?;
        loop {
            if self.eat("[") {
                let index = self.parse_or()?;
                if !self.eat("]") {
                    return Err("expected `]` after list index".into());
                }
                expression = bounded_expression(EiyashouExpr::Index {
                    list: Box::new(expression),
                    index: Box::new(index),
                })?;
            } else if self.eat(".") {
                if !self.eat("length") {
                    return Err("only `.length` is valid in an expression".into());
                }
                expression = bounded_expression(EiyashouExpr::Length(Box::new(expression)))?;
            } else {
                break;
            }
        }
        Ok(expression)
    }

    fn parse_primary(&mut self) -> Result<EiyashouExpr, String> {
        let Some(index) = self.indices.get(self.cursor).copied() else {
            return Err("expected expression".into());
        };
        let token = &self.tokens[index];
        let text = &self.source[token.range.clone()];
        if token.kind == NativeTokenKind::Number {
            self.cursor += 1;
            if text.contains(['.', 'e', 'E']) {
                let value = text
                    .parse::<f64>()
                    .map_err(|_| format!("invalid number literal `{text}`"))?;
                if !value.is_finite() {
                    return Err("float literals must be finite".into());
                }
                return Ok(EiyashouExpr::Literal(Value::Float(value)));
            }
            let value = text
                .parse::<i64>()
                .map_err(|_| format!("integer literal `{text}` is out of range"))?;
            return Ok(EiyashouExpr::Literal(Value::Int(value)));
        }
        if token.kind == NativeTokenKind::String {
            self.cursor += 1;
            return decode_expression_string(text)
                .map(Value::Str)
                .map(EiyashouExpr::Literal);
        }
        if self.eat("true") {
            return Ok(EiyashouExpr::Literal(Value::Bool(true)));
        }
        if self.eat("false") {
            return Ok(EiyashouExpr::Literal(Value::Bool(false)));
        }
        if self.eat("list") {
            if !self.eat("(") {
                return Err("expected `(` after `list`".into());
            }
            let scalar = match self.peek() {
                Some("bool") => EiyashouScalarType::Bool,
                Some("int") => EiyashouScalarType::Int,
                Some("float") => EiyashouScalarType::Float,
                Some("string") => EiyashouScalarType::String,
                _ => return Err("list type must be bool, int, float, or string".into()),
            };
            self.cursor += 1;
            if !self.eat(")") {
                return Err("expected `)` after list type".into());
            }
            return Ok(EiyashouExpr::EmptyList(scalar));
        }
        if self.eat("[") {
            let mut values = Vec::new();
            if self.eat("]") {
                return Err("empty list literals require `list(type)`".into());
            }
            loop {
                values.push(self.parse_or()?);
                if self.eat("]") {
                    break;
                }
                if !self.eat(",") {
                    return Err("expected `,` or `]` in list literal".into());
                }
                if self.peek() == Some("]") {
                    return Err("trailing commas are not allowed".into());
                }
            }
            return Ok(EiyashouExpr::List(values));
        }
        if self.eat("(") {
            let expression = self.parse_or()?;
            if !self.eat(")") {
                return Err("expected `)` after expression".into());
            }
            return Ok(expression);
        }
        if token.kind == NativeTokenKind::Identifier {
            self.cursor += 1;
            return Ok(EiyashouExpr::Variable(text.to_owned()));
        }
        Err(format!("expected expression, found `{text}`"))
    }

    fn peek(&self) -> Option<&'a str> {
        self.indices
            .get(self.cursor)
            .map(|index| &self.source[self.tokens[*index].range.clone()])
    }

    fn eat(&mut self, expected: &str) -> bool {
        if self.peek() == Some(expected) {
            self.cursor += 1;
            true
        } else {
            false
        }
    }
}

fn binary(
    op: EiyashouBinaryOp,
    left: EiyashouExpr,
    right: EiyashouExpr,
) -> Result<EiyashouExpr, String> {
    bounded_expression(EiyashouExpr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    })
}

fn expression_depth_error() -> String {
    format!("expression exceeds maximum depth of {MAX_EXPRESSION_DEPTH}")
}

// Check each constructed tree before it can grow further. Iterative operator
// chains can create deep IR even without recursive source nesting.
fn bounded_expression(expression: EiyashouExpr) -> Result<EiyashouExpr, String> {
    let mut pending = vec![(&expression, 1)];
    while let Some((node, depth)) = pending.pop() {
        if depth > MAX_EXPRESSION_DEPTH {
            return Err(expression_depth_error());
        }
        match node {
            EiyashouExpr::Unary { value, .. } | EiyashouExpr::Length(value) => {
                pending.push((value, depth + 1));
            }
            EiyashouExpr::Binary { left, right, .. } => {
                pending.push((left, depth + 1));
                pending.push((right, depth + 1));
            }
            EiyashouExpr::Index { list, index } => {
                pending.push((list, depth + 1));
                pending.push((index, depth + 1));
            }
            EiyashouExpr::List(items) => {
                pending.extend(items.iter().map(|item| (item, depth + 1)));
            }
            EiyashouExpr::Literal(_) | EiyashouExpr::Variable(_) | EiyashouExpr::EmptyList(_) => {}
        }
    }
    Ok(expression)
}

#[derive(Debug, Clone)]
struct Argument {
    name: Option<String>,
    token_indices: Vec<usize>,
}

fn parse_eiyashou_text(
    source: &str,
    lines: &SourceLineIndex,
    raw: &str,
    source_offset: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> EiyashouText {
    let content = raw.strip_circumfix('"', '"').unwrap_or("");
    // Plain text needs one owned literal, with the same lowering as the escape
    // path. `$` keeps interpolation and its slash escape on the checked path.
    if !content.contains(['\\', '$']) {
        return EiyashouText::literal(content);
    }
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut cursor = 0usize;
    while cursor < content.len() {
        let remainder = &content[cursor..];
        if remainder.starts_with("/${") {
            literal.push_str("${");
            cursor += 3;
            continue;
        }
        if remainder.starts_with("${") {
            if !literal.is_empty() {
                parts.push(EiyashouTextPart::Literal(std::mem::take(&mut literal)));
            }
            let expression_start = cursor + 2;
            let Some(expression_end) = interpolation_end(content, expression_start) else {
                diagnostics.push(indexed_error_at(
                    source,
                    lines,
                    source_offset + 1 + cursor,
                    "unterminated `${...}` interpolation",
                ));
                literal.push_str(&content[cursor..]);
                break;
            };
            let expression_source = &content[expression_start..expression_end];
            let (tokens, lex_diagnostics) = lex(expression_source);
            if !lex_diagnostics.is_empty() {
                diagnostics.push(indexed_error_at(
                    source,
                    lines,
                    source_offset + 1 + expression_start,
                    "invalid interpolation expression",
                ));
            } else {
                let indices = tokens
                    .iter()
                    .enumerate()
                    .filter_map(|(index, token)| {
                        (!matches!(
                            token.kind,
                            NativeTokenKind::Whitespace | NativeTokenKind::Comment
                        ))
                        .then_some(index)
                    })
                    .collect::<Vec<_>>();
                let mut parser = ExpressionParser::new(expression_source, &tokens, &indices);
                match parser.parse() {
                    Ok(expression) => parts.push(EiyashouTextPart::Expression(expression)),
                    Err(message) => diagnostics.push(indexed_error_at(
                        source,
                        lines,
                        source_offset
                            + 1
                            + expression_start
                            + indices
                                .get(parser.cursor.min(indices.len().saturating_sub(1)))
                                .map_or(0, |index| tokens[*index].range.start),
                        format!("invalid interpolation: {message}"),
                    )),
                }
            }
            cursor = expression_end + 1;
            continue;
        }
        let character = remainder.chars().next().unwrap();
        if character == '\\' {
            let escape_offset = cursor;
            cursor += 1;
            if cursor >= content.len() {
                diagnostics.push(indexed_error_at(
                    source,
                    lines,
                    source_offset + 1 + escape_offset,
                    "unterminated string escape",
                ));
                break;
            }
            let escaped = content[cursor..].chars().next().unwrap();
            match escaped {
                '"' => literal.push('"'),
                '\\' => literal.push('\\'),
                'n' => literal.push('\n'),
                'r' => literal.push('\r'),
                't' => literal.push('\t'),
                other => diagnostics.push(indexed_error_at(
                    source,
                    lines,
                    source_offset + 1 + escape_offset,
                    format!("unknown string escape `\\{other}`"),
                )),
            }
            cursor += escaped.len_utf8();
        } else {
            literal.push(character);
            cursor += character.len_utf8();
        }
    }
    if !literal.is_empty() || parts.is_empty() {
        parts.push(EiyashouTextPart::Literal(literal));
    }
    EiyashouText { parts }
}

fn interpolation_end(content: &str, mut cursor: usize) -> Option<usize> {
    let mut string = false;
    let mut escaped = false;
    while cursor < content.len() {
        let character = content[cursor..].chars().next()?;
        if string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                string = false;
            }
        } else if character == '"' {
            string = true;
        } else if character == '}' {
            return Some(cursor);
        }
        cursor += character.len_utf8();
    }
    None
}

fn decode_expression_string(raw: &str) -> Result<String, String> {
    let content = raw
        .strip_circumfix('"', '"')
        .ok_or_else(|| "unterminated string literal".to_owned())?;
    if content
        .match_indices("${")
        .any(|(offset, _)| !content[..offset].ends_with('/'))
    {
        return Err("interpolation is only valid in dialogue, narration, and choice text".into());
    }
    let mut output = String::new();
    let mut cursor = 0usize;
    while cursor < content.len() {
        let remainder = &content[cursor..];
        if remainder.starts_with("/${") {
            output.push_str("${");
            cursor += 3;
            continue;
        }
        let character = remainder.chars().next().unwrap();
        if character != '\\' {
            output.push(character);
            cursor += character.len_utf8();
            continue;
        }
        cursor += 1;
        let escaped = content[cursor..]
            .chars()
            .next()
            .ok_or_else(|| "unterminated string escape".to_owned())?;
        match escaped {
            '"' => output.push('"'),
            '\\' => output.push('\\'),
            'n' => output.push('\n'),
            'r' => output.push('\r'),
            't' => output.push('\t'),
            other => return Err(format!("unknown string escape `\\{other}`")),
        }
        cursor += escaped.len_utf8();
    }
    Ok(output)
}

fn parse_transition_text(raw: &str) -> Option<(&str, f32)> {
    let (name, duration) = raw.split_once('(')?;
    let duration = duration.strip_suffix(')')?;
    let seconds = if let Some(value) = duration.strip_suffix("ms") {
        value.parse::<f32>().ok()? / 1000.0
    } else {
        let value = duration.strip_suffix('s')?;
        value.parse::<f32>().ok()?
    };
    Some((name, seconds))
}

fn indexed_error_at(
    source: &str,
    lines: &SourceLineIndex,
    offset: usize,
    message: impl Into<String>,
) -> Diagnostic {
    Diagnostic {
        level: DiagnosticLevel::Error,
        span: lines.span(source, offset),
        message: message.into(),
    }
}

fn error_at(source: &str, offset: usize, message: impl Into<String>) -> Diagnostic {
    indexed_error_at(source, &SourceLineIndex::new(source), offset, message)
}

#[cfg(test)]
mod tests {

    #[test]
    fn expression_depth_limits_cover_nesting_and_iterative_trees() {
        for repetitions in [MAX_EXPRESSION_DEPTH - 1, MAX_EXPRESSION_DEPTH, 4096] {
            for source in [
                format!("{}1", "- ".repeat(repetitions)),
                format!("{}true", "not ".repeat(repetitions)),
                format!("{}1{}", "(".repeat(repetitions), ")".repeat(repetitions)),
                format!("{}1{}", "[".repeat(repetitions), "]".repeat(repetitions)),
                format!("1{}", " + 1".repeat(repetitions)),
                format!("items{}", "[0]".repeat(repetitions)),
                format!("items{}", ".length".repeat(repetitions)),
            ] {
                let (tokens, diagnostics) = lex(&source);
                assert!(diagnostics.is_empty());
                let indices = tokens
                    .iter()
                    .enumerate()
                    .filter_map(|(index, token)| {
                        (token.kind != NativeTokenKind::Whitespace).then_some(index)
                    })
                    .collect::<Vec<_>>();
                let mut parser = ExpressionParser::new(&source, &tokens, &indices);
                let result = parser.parse();
                if repetitions < MAX_EXPRESSION_DEPTH {
                    assert!(
                        result.is_ok(),
                        "{}: {result:?}",
                        &source[..source.len().min(80)]
                    );
                } else {
                    assert_eq!(result.unwrap_err(), expression_depth_error());
                }
            }
        }
        // A deep operand within a binary or list must not reset the budget.
        for expression in [
            format!("1 + ({}1)", "- ".repeat(MAX_EXPRESSION_DEPTH - 1)),
            format!("[{}1]", "- ".repeat(MAX_EXPRESSION_DEPTH - 1)),
        ] {
            let source = format!("scene x {{ let a = {expression} }}");
            let document = parse_native_document(&source);
            assert!(
                document.diagnostics.iter().any(|diagnostic| {
                    diagnostic.level == DiagnosticLevel::Error
                        && diagnostic.message == expression_depth_error()
                        && diagnostic.span.column > 1
                }),
                "{:?}",
                document.diagnostics
            );
        }
        let source = format!("scene x {{ \"value ${{{}1}}\" }}", "- ".repeat(4096));
        assert!(
            parse_native_document(&source)
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.message.contains(&expression_depth_error()) })
        );
    }

    #[test]
    fn malformed_expression_delimiters_report_the_offending_position() {
        for (expression, offending) in [
            (") == 1", ")"),
            ("] in [1]", "]"),
            ("1) and true", ")"),
            ("([1)]", ")"),
            ("(1", "("),
            ("[1", "["),
            ("()", ")"),
        ] {
            let source = format!("scene x {{\n  let a = {expression}\n}}");
            let document = parse_native_document(&source);
            let offset = source.find(expression).unwrap() + expression.find(offending).unwrap();
            let expected = SourceLineIndex::new(&source).span(&source, offset);
            assert!(
                document.diagnostics.iter().any(|diagnostic| {
                    diagnostic.level == DiagnosticLevel::Error && diagnostic.span == expected
                }),
                "{expression}: {:?}",
                document.diagnostics
            );
        }
        for expression in ["(1) == 1", "([1])[0]", "((1))", "[1, (2 + 3)]"] {
            let document = parse_native_document(&format!("scene x {{ let a = {expression} }}"));
            assert!(
                document.diagnostics.is_empty(),
                "{:?}",
                document.diagnostics
            );
        }
        let source = "scene x { \"value ${) == 1}\" }";
        let document = parse_native_document(source);
        assert!(document.diagnostics.iter().any(|diagnostic| {
            diagnostic.span == SourceLineIndex::new(source).span(source, source.find(')').unwrap())
                && diagnostic.message.contains("unmatched closing delimiter")
        }));
    }

    #[test]
    fn empty_choice_options_continue_and_dynamic_assets_are_collected() {
        let parsed = parse_native_scenes(
            "scene a { choice { \"Continue\": {}, \"Other\": {} }, \"After\" }",
        );
        assert!(
            !parsed[0]
                .report
                .diagnostics
                .iter()
                .any(|d| d.level == DiagnosticLevel::Error),
            "{:?}",
            parsed[0].report.diagnostics
        );
        let mut state = keine_core::State::default();
        state.install_program(keine_core::Program::from_scenes([(
            "a".into(),
            parsed[0].report.actions.clone(),
        )]));
        state.current_scene = "a".into();
        assert_eq!(
            keine_core::step::step(&mut state),
            keine_core::StepResult::AwaitChoice
        );
        assert_eq!(state.menu.as_ref().unwrap().choices.len(), 2);
        keine_core::step::select_choice(&mut state, 0);
        assert!(state.menu.is_none());
        assert_eq!(
            keine_core::step::step(&mut state),
            keine_core::StepResult::AwaitClick
        );
        assert_eq!(state.dialogue.as_ref().unwrap().text, "After");
        let parsed = parse_native_scenes(
            "scene a { sprite.sequence(eyes, mode: blink, interval: 3s, fps: 10) { frame(open), frame(closed) }, particle.show(snow, LIGHT_SNOW, size: 20, speed: 80, alpha: 0.6, color: rgba(1, 0.9, 0.8, 1)) }",
        );
        assert!(
            parsed[0].report.diagnostics.is_empty(),
            "{:?}",
            parsed[0].report.diagnostics
        );
        assert!(
            matches!(&parsed[0].report.actions[0], Action::ConfigureDynamicSpriteSequence { playback: keine_core::SequencePlayback::Blink { interval }, .. } if *interval == 3.0)
        );
        assert_eq!(parsed[0].report.resources.len(), 2);
        assert!(
            matches!(&parsed[0].report.actions[1], Action::ShowParticlesWithOptions { options, .. } if options.size == Some(20.0))
        );
        for command in [
            "particle.show(snow, snow, size: 0)",
            "sprite.sequence(eyes, mode: talk) { frame(open), frame(closed) }",
            "sprite.sequence(eyes, interval: 3s) { frame(open) }",
        ] {
            let report = parse_native_scenes(&format!("scene a {{ {command} }}"));
            assert!(
                report[0]
                    .report
                    .diagnostics
                    .iter()
                    .any(|d| d.level == DiagnosticLevel::Error),
                "{command}"
            );
        }
    }

    use super::*;

    #[test]
    fn sprite_update_is_sparse_and_uniform_scale_is_unambiguous() {
        let scenes = parse_native_scenes(
            "scene start { sprite(hero, face, scale: 1.2), sprite.transform(hero, scale: 0.8), sprite.update(hero, other), sprite.update(hero, face, position: center, layout: natural, scale: 1) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(
            matches!(&actions[0], Action::ShowSprite { transform, .. } if transform.scale_x == 1.2 && transform.scale_y == 1.2)
        );
        let Action::SetTransform { transform, .. } = &actions[1] else {
            panic!("missing scale patch")
        };
        let scaled = transform.apply_to(SpriteTransform {
            offset_x: 42.0,
            ..Default::default()
        });
        assert_eq!(
            (scaled.scale_x, scaled.scale_y, scaled.offset_x),
            (0.8, 0.8, 42.0)
        );
        assert!(matches!(
            &actions[2],
            Action::PatchSprite {
                position: None,
                layout: None,
                scale: None,
                ..
            }
        ));
        assert!(
            matches!(&actions[3], Action::PatchSprite { position: Some(position), layout: Some(SpriteLayout::Natural), scale: Some(1.0), .. } if *position == Position::center(0.0))
        );
        for command in [
            "sprite(hero, face, scale: 0)",
            "sprite.update(hero, face, scale: -1)",
            "sprite.transform(hero, scale: 0)",
            "sprite(hero, face, scale: 1, scale_x: 2)",
            "sprite.transform(hero, scale: 1, scale_y: 2)",
        ] {
            let parsed = parse_native_scenes(&format!("scene start {{ {command} }}"));
            assert!(!errors(&parsed[0]).is_empty(), "{command}");
            assert!(parsed[0].report.actions.is_empty(), "{command}");
        }
    }

    #[test]
    fn grouped_positions_and_layouts_preserve_distinct_coordinate_spaces() {
        let scenes = parse_native_scenes(
            "scene start { sprite(hero, face, position: right(x: 500, y: -20), layout: viewport(height: 0.85), x: 12, y: 24), sprite.update(hero, other, position: left(y: 30), layout: scene(fit: cover, x: 960, y: 540, anchor: point(y: 1), width: 700, height: 900)), move(hero, center(x: -50, y: 10), duration: 300ms), sprite(layer, face, layout: composite(canvas: size(width: 1920, height: 1080), rect: rect(x: 10, y: 20, width: 700, height: 900), height: 0.8)) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(
            matches!(&actions[0], Action::ShowSprite { position, layout: SpriteLayout::ViewportHeight(height), transform, .. } if position.x == keine_core::Anchor::Right(500.0) && position.y == -20.0 && *height == 0.85 && transform.offset_x == 12.0 && transform.offset_y == 24.0)
        );
        assert!(
            matches!(&actions[1], Action::PatchSprite { position: Some(position), layout: Some(SpriteLayout::Scene(layout)), .. } if position.x == keine_core::Anchor::Left(0.0) && position.y == 30.0 && layout.position == [960.0, 540.0] && layout.anchor == [0.5, 1.0] && layout.size == Some([700.0, 900.0]))
        );
        assert!(
            matches!(&actions[2], Action::MoveSprite { position, .. } if position.x == keine_core::Anchor::Center(-50.0) && position.y == 10.0)
        );
        assert!(
            matches!(&actions[3], Action::ShowSprite { layout: SpriteLayout::Composite { canvas, rect, height_ratio }, .. } if *canvas == [1920.0, 1080.0] && *rect == Some([10.0, 20.0, 700.0, 900.0]) && *height_ratio == Some(0.8))
        );
        for command in [
            "sprite(hero, face, position: right(x: 1, x: 2))",
            "sprite(hero, face, position: right(z: 1))",
            "sprite(hero, face, position: right(1))",
            "sprite(hero, face, position: right(x: 1,))",
            "sprite(hero, face, position: right(x: 1)(y: 2))",
            "sprite(hero, face, layout: viewport(height: 0))",
            "sprite(hero, face, layout: viewport(width: 1))",
            "sprite(hero, face, layout: scene(width: 10))",
            "sprite(hero, face, layout: scene(anchor: point(x: true)))",
            "sprite(hero, face, layout: scene(fit: 3))",
            "sprite(hero, face, layout: composite(canvas: size(width: 1920)))",
            "sprite(hero, face, layout: composite(canvas: size(width: 1920, height: 1080), rect: rect(x: 0, y: 0, width: 10)))",
            "sprite(hero, face, anchor_offset: 10)",
            "sprite(hero, face, position_y: 10)",
            "sprite(hero, face, layout: viewport_height, layout_height: 0.85)",
            "sprite.update(hero, face, y: 10)",
            "move(hero, right, y: 10)",
        ] {
            let parsed = parse_native_scenes(&format!("scene start {{ {command} }}"));
            assert!(!errors(&parsed[0]).is_empty(), "{command}");
            assert!(parsed[0].report.actions.is_empty(), "{command}");
        }
    }

    #[test]
    fn portrait_light_is_a_strict_sparse_boolean() {
        let parsed = parse_native_scenes(
            "scene start { sprite(hero, face, light: false), sprite.transform(hero, light: true) }",
        );
        assert!(
            errors(&parsed[0]).is_empty(),
            "{:?}",
            parsed[0].report.diagnostics
        );
        assert!(
            matches!(&parsed[0].report.actions[0], Action::SpriteVisual { filter, .. } if filter.environment_light == Some(false))
        );
        assert!(
            matches!(&parsed[0].report.actions[1], Action::SpriteVisual { filter, .. } if filter.environment_light == Some(true))
        );
        for source in [
            "sprite(hero, face, light: 0)",
            "sprite.transform(hero, light: nope)",
            "background.transform(light: false)",
            "sprite(hero, face, environment_light: false)",
            "sprite.transform(hero, environment_light: true)",
        ] {
            assert!(
                !errors(&parse_native_scenes(&format!("scene start {{ {source} }}"))[0]).is_empty(),
                "{source}"
            );
        }
    }

    #[test]
    fn unified_visual_commands_are_sparse_and_removed_spellings_fail() {
        let scenes = parse_native_scenes(
            "scene start { sprite(hero, face, x: 20, y: 10, brightness: 0.8), sprite.transform(hero, saturation: 0.4), camera.effect(all, speed_lines_intensity: 0.3, speed_lines_radial: false), camera.move(all, x: 10, mirror_shatter_intensity: 0.2), sprite.sequence(hero) { frame(face, duration: 100ms), frame(other, duration: 200ms) } }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert_eq!(actions.len(), 5);
        assert!(
            matches!(&actions[0], Action::SpriteVisual { action, filter } if matches!(action.as_ref(), Action::ShowSprite { transform, .. } if transform.offset_x == 20.0 && transform.offset_y == 10.0) && filter.brightness == Some(0.8))
        );
        assert!(
            matches!(&actions[2], Action::SetPostProcess { effect, .. } if effect.speed_lines_intensity == Some(0.3) && effect.speed_lines_radial == Some(false) && effect.speed_lines_density.is_none())
        );
        assert!(
            matches!(&actions[3], Action::SetCameraTween { spec } if spec.v2.is_none() && spec.effect.as_ref().unwrap().mirror_shatter_intensity == Some(0.2))
        );
        assert!(
            matches!(&actions[4], Action::ConfigureTimedSpriteSequence { frame_durations, .. } if frame_durations == &[0.1, 0.2])
        );
        let cleared = parse_native_scenes(
            "scene start { background(none, transition: fade(200ms), blocking: false) }",
        );
        assert!(errors(&cleared[0]).is_empty());
        for removed in [
            "camera.effect.v2(all, mirror_shatter_intensity: 1)",
            "sprite.filter(hero, brightness: 1)",
            "sprite.offset(hero, x: 20)",
            "sprite.sequence.timed(hero) { frame(face, duration: 100ms) }",
            "input.simple(name)",
            "sprite(hero, face, transform_alpha: 1)",
            "sprite.sequence(hero, fps: 12) { frame(face, duration: 100ms) }",
            "sprite.sequence(hero) { frame(face, duration: 100ms), frame(other) }",
        ] {
            let scenes = parse_native_scenes(&format!("scene start {{ {removed} }}"));
            assert!(!errors(&scenes[0]).is_empty(), "{removed}");
        }
    }

    #[test]
    fn dialogue_options_validate_without_consuming_the_next_statement() {
        let parsed = parse_native_scenes(
            "scene start { hero: \"Hi\", \"Again\", voice, volume: 0.4, auto: true, inherit_speaker: true, wait(1s) }",
        );
        assert!(
            parsed[0].report.diagnostics.is_empty(),
            "{:?}",
            parsed[0].report.diagnostics
        );
        assert_eq!(parsed[0].report.actions.len(), 3);
        let Action::EiyashouSay(dialogue) = &parsed[0].report.actions[1] else {
            panic!("dialogue")
        };
        assert_eq!(dialogue.options.volume, 0.4);
        assert!(dialogue.options.auto_advance && dialogue.options.inherit_speaker);
        for invalid in [
            r#"hero: "Hi", inherit_speaker: true"#,
            r#"hero: { "Hi", inherit_speaker: false }"#,
        ] {
            let parsed = parse_native_scenes(&format!("scene start {{ {invalid} }}"));
            assert!(
                errors(&parsed[0])
                    .iter()
                    .any(|error| error.contains("explicit speaker"))
            );
        }
        let legacy = parse_native_scenes(
            "scene start { \"first\", auto: \"speaker named auto\", volume: { \"speaker named volume\" } }",
        );
        assert!(
            legacy[0].report.diagnostics.is_empty(),
            "{:?}",
            legacy[0].report.diagnostics
        );
        assert_eq!(legacy[0].report.actions.len(), 3);
        for invalid in ["volume: 2", "concat: true", "auto: true, auto: false"] {
            let parsed = parse_native_scenes(&format!("scene start {{ \"Hi\", {invalid} }}"));
            assert!(
                parsed[0]
                    .report
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.level == DiagnosticLevel::Error)
            );
        }
    }

    #[test]
    fn dialogue_voice_does_not_consume_return_or_break() {
        let scenes = parse_native_scenes(
            "scene start { hero: \"Hi\", return, loop { \"Loop\", break }, loop { \"Spoken\", voice, auto: true, break } }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(
            matches!(&actions[0], Action::EiyashouSay(dialogue) if dialogue.options.vocal.is_none())
        );
        assert!(matches!(&actions[1], Action::ReturnScene));
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, Action::Jump(_)))
                .count(),
            4
        );
        assert!(actions.iter().any(|action| matches!(action, Action::EiyashouSay(dialogue) if dialogue.options.vocal.as_deref() == Some("voice") && dialogue.options.auto_advance)));
    }

    #[test]
    fn merged_diagnostics_preserve_order_and_distinct_errors_at_the_same_position() {
        let source = "scene start { ? }\nscene next { \"bad\\q\" }";
        let (document, scenes) = compile_native(source, false);
        let mut expected = Vec::new();
        for diagnostic in lex(source).1.into_iter().chain(
            scenes
                .iter()
                .flat_map(|scene| scene.report.diagnostics.iter().cloned()),
        ) {
            if !expected.contains(&diagnostic) {
                expected.push(diagnostic);
            }
        }
        assert_eq!(document.diagnostics, expected);
        assert_eq!(document.diagnostics.len(), 3);
        assert_eq!(document.diagnostics[0].span, document.diagnostics[1].span);
        assert_ne!(
            document.diagnostics[0].message,
            document.diagnostics[1].message
        );
    }

    #[test]
    fn string_error_positions_share_the_unicode_source_index() {
        let source = "scene start {\n  \"中文😀\",\n  \"bad\\q\"\n}\n";
        let document = parse_native_document(source);
        let error = document
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.message.contains("unknown string escape"))
            .unwrap();
        assert_eq!(
            error.span,
            SourceLineIndex::new(source).span(source, source.find("\\q").unwrap())
        );
    }

    #[test]
    fn source_positions_use_scalar_columns_and_utf8_byte_offsets() {
        let source = "中文😀\n  wait(1s)";
        let lines = SourceLineIndex::new(source);
        assert_eq!(lines.span(source, 6), SourceSpan { line: 1, column: 3 });
        assert_eq!(lines.span(source, 13), SourceSpan { line: 2, column: 3 });
        assert_eq!(lines.offset(source, 0, 2), 6);
        assert_eq!(lines.offset(source, 1, 2), 13);
        assert_eq!(lines.offset(source, 999, 0), source.len());
    }

    fn errors(scene: &ParsedScene) -> Vec<&str> {
        scene
            .report
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.level == DiagnosticLevel::Error)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect()
    }

    #[test]
    fn retains_trivia_ranges_and_parses_multiple_named_scenes() {
        let source = "// heading\nscene opening {\n  \"Hello\"\n}\n\nscene ending { \"Bye\" }\n";
        let document = parse_native_document(source);
        let scenes = parse_native_scenes(source);

        assert!(
            document
                .tokens
                .iter()
                .any(|token| token.kind == NativeTokenKind::Comment)
        );
        assert!(
            document
                .tokens
                .iter()
                .any(|token| token.kind == NativeTokenKind::Whitespace)
        );
        assert_eq!(
            document
                .scenes
                .iter()
                .map(|scene| scene.name.as_str())
                .collect::<Vec<_>>(),
            ["opening", "ending"]
        );
        assert_eq!(
            scenes
                .iter()
                .map(|scene| scene.name.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["opening", "ending"]
        );
        assert!(scenes.iter().all(|scene| errors(scene).is_empty()));
    }

    #[test]
    fn lowers_dialogue_media_and_strict_video_defaults() {
        let source = r#"
scene opening {
  rin: "Hi", rin_001,
  background(day, transition: fade(300ms)),
  wait(500ms),
  video(opening_movie, skippable: false),
  goto(ending)
}
scene ending { "Done" }
"#;
        let scenes = parse_native_scenes(source);
        assert!(
            scenes.iter().all(|scene| errors(scene).is_empty()),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(matches!(
            scenes[0].report.actions[0],
            Action::EiyashouSay(_)
        ));
        assert!(
            matches!(scenes[0].report.actions[1], Action::ShowBg { transition: Transition::Fade(value), .. } if (value - 0.3).abs() < f32::EPSILON)
        );
        assert!(matches!(
            scenes[0].report.actions[3],
            Action::PlayVideo {
                video: VideoSpec {
                    looped: false,
                    wait_for_finished: true,
                    skippable: false,
                    mode: VideoMode::Fullscreen,
                    ..
                }
            }
        ));
    }

    #[test]
    fn lowers_named_anchor_moves_without_replacing_sprite_content() {
        let scenes = parse_native_scenes(
            "scene a { move(hero, right), move(hero, center, duration: 300ms, easing: ease_out) }",
        );
        assert!(errors(&scenes[0]).is_empty());
        assert!(matches!(
            scenes[0].report.actions[0],
            Action::MoveSprite {
                ref id,
                position,
                duration,
                easing: Easing::Linear,
                blocking: true,
            } if id == "hero" && position == Position::right(0.0) && duration == 0.0
        ));
        assert!(matches!(
            scenes[0].report.actions[1],
            Action::MoveSprite {
                ref id,
                position,
                duration,
                easing: Easing::EaseOut,
                blocking: true,
            } if id == "hero" && position == Position::center(0.0) && (duration - 0.3).abs() < f32::EPSILON
        ));
    }

    #[test]
    fn lowers_prefix_hide_and_dotted_camera_commands() {
        let scenes = parse_native_scenes(
            "scene a { hide(hero_*), camera.move(scene, x: 20, y: 0, duration: 300ms), camera.shake(all, amplitude: 8, frequency: 12, duration: 300ms), sprite.focus.configure(characters: [hero_], speaking: style(scale: 1.1), others: style(brightness: 0.7), narration: style(), duration: 300ms), sprite.focus(none) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(matches!(
            &scenes[0].report.actions[0],
            Action::HideSprites { prefix, .. } if prefix == "hero_"
        ));
        assert!(matches!(
            &scenes[0].report.actions[1],
            Action::SetCameraTransform { targets, duration, .. }
                if *targets == CameraTargets::SCENE && (*duration - 0.3).abs() < f32::EPSILON
        ));
        assert!(matches!(
            &scenes[0].report.actions[2],
            Action::ShakeCamera { targets, shake, .. }
                if *targets == CameraTargets::ALL && (shake.amplitude - 8.0).abs() < f32::EPSILON
        ));
        assert!(matches!(
            &scenes[0].report.actions[3],
            Action::ConfigurePortraits { character_ids, speaking, others, .. }
                if character_ids == &["hero_"] && (speaking.scale - 1.1).abs() < f32::EPSILON && (others.brightness - 0.7).abs() < f32::EPSILON
        ));
        assert!(matches!(
            &scenes[0].report.actions[4],
            Action::FocusPortrait { speaker_id: None }
        ));
    }

    #[test]
    fn rejects_invalid_prefix_and_camera_arguments() {
        let scenes = parse_native_scenes(
            "scene a { hide(hero_*tail), camera.move(scene, duration: 300ms), camera.shake(scene, amplitude: -1, frequency: 12, duration: 300ms) }",
        );
        assert!(!errors(&scenes[0]).is_empty());
        assert!(!scenes[0].report.actions.iter().any(|action| matches!(
            action,
            Action::HideSprites { .. }
                | Action::SetCameraTransform { .. }
                | Action::ShakeCamera { .. }
        )));
    }

    #[test]
    fn camera_tween_and_randomness_are_typed_and_validate_domains() {
        let scenes = parse_native_scenes(
            "scene a { camera.move(scene, x: 120, scale_x: 1.5, tween: [x, blur_amount], duration: 1s), camera.effect(scene, blur_amount: 4, tween: [], duration: 1s), camera.effect(scene, mirror_shatter_intensity: 0, mirror_shatter_center_x: 0.5, mirror_shatter_center_y: 0.5, mirror_shatter_spread: 1, mirror_shatter_seed: 0, speed_lines_intensity: 0, speed_lines_radial: true, speed_lines_density: 0.8, speed_lines_angle: 0, speed_lines_speed: 0, speed_lines_center_x: 0.5, speed_lines_center_y: 0.5, speed_lines_region_ellipse: false, speed_lines_region_x: 0.5, speed_lines_region_y: 0.5, speed_lines_region_width: 1, speed_lines_region_height: 1, speed_lines_region_feather: 0.05, tween: [speed_lines_density], duration: 1s), camera.shake(all, amplitude: 8, frequency: 12, amplitude_randomness: 0.3, frequency_randomness: 0.2, duration: 300ms), stage.animate(a, duration: 1s) { event.camera.shake(time: 0ms, amplitude: 8, frequency: 12, amplitude_randomness: 0.3, duration: 300ms) } }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(
            matches!(&actions[0], Action::SetCameraTween { spec } if spec.fields == [keine_core::CameraTweenField::X, keine_core::CameraTweenField::BlurAmount])
        );
        assert!(matches!(&actions[1], Action::SetCameraTween { spec } if spec.fields.is_empty()));
        assert!(
            matches!(&actions[2], Action::SetCameraTween { spec } if spec.fields == [keine_core::CameraTweenField::SpeedLinesDensity])
        );
        assert!(
            matches!(&actions[3], Action::ShakeCameraRandomized { randomness, .. } if randomness.amplitude == 0.3 && randomness.frequency == 0.2)
        );
        assert!(
            matches!(&actions[4], Action::StageAnimation { animation } if matches!(animation.events[0].kind, keine_core::StageEventKind::CameraShakeRandomized { .. }))
        );
        for command in [
            "camera.move(scene, x: 1, tween: [unknown])",
            "camera.move(scene, x: 1, tween: [x,x])",
            "camera.move(scene, x: 1, tween: [x,])",
            "camera.effect(scene, blur_amount: 1, tween: [color_tone])",
            "camera.shake(all, amplitude: 8, frequency: 12, amplitude_randomness: 1.1, duration: 1s)",
            "camera.shake(all, amplitude: 8, frequency: 12, frequency_randomness: -0.1, duration: 1s)",
        ] {
            let invalid = parse_native_scenes(&format!("scene a {{ {command} }}"));
            assert!(!errors(&invalid[0]).is_empty(), "accepted {command}");
            assert!(invalid[0].report.actions.is_empty());
        }
    }

    #[test]
    fn dotted_camera_namespace_preserves_existing_list_methods() {
        let scenes = parse_native_scenes(
            "scene a { let camera = [1], let sprite = [2], camera.append(3), sprite.clear() }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(matches!(
            scenes[0].report.actions[2],
            Action::EiyashouList { .. }
        ));
        assert!(matches!(
            scenes[0].report.actions[3],
            Action::EiyashouList { .. }
        ));
    }

    #[test]
    fn lowers_v11_shell_text_media_and_ui_commands() {
        let scenes = parse_native_scenes(
            r#"scene a {
  avatar.show(face), avatar.hide(),
  vocal.play(voice, volume: 0.5), vocal.stop(),
  screen.film(true), text.box(visible: true, auto: false),
  wait.advance(), playback.auto(false),
  ui.show(save), ui.hide(save), particle.layers.clear(),
  text.presentation(paragraph), text.retract(source: "Hello", keep: "He"),
  text.float.hide(), text.float.configure(infinite: true),
  text.style(cinematic), scene.parallax.stop(),
  particle.hide(*, duration: 300ms), video.stop(*, fade: 300ms),
  extra.unlock(cg, image, name: "Artwork"),
  camera.bind(hero, distance: 1.5), camera.unbind(hero, distance: 1.5),
  story.end()
}"#,
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert_eq!(actions.len(), 23);
        assert!(matches!(actions[0], Action::MiniAvatar { .. }));
        assert!(matches!(actions[4], Action::FilmMode { enabled: true }));
        assert!(matches!(actions[12], Action::RetractDialogue { .. }));
        assert!(matches!(
            actions[20],
            Action::SetCameraBinding { bound: true, .. }
        ));
        assert!(matches!(actions[22], Action::End));
    }

    #[test]
    fn extra_unlock_is_the_only_unlock_command() {
        for (kind, expected) in [
            ("cg", keine_core::UnlockKind::Cg),
            ("bgm", keine_core::UnlockKind::Bgm),
        ] {
            let extra = parse_native_scenes(&format!(
                "scene a {{ extra.unlock({kind}, artwork, name: \"Artwork\") }}"
            ));
            assert!(
                errors(&extra[0]).is_empty(),
                "{kind}: {:?}",
                extra[0].report.diagnostics
            );
            assert!(matches!(
                extra[0].report.actions.as_slice(),
                [Action::Unlock { kind, file, name }] if *kind == expected && file == "artwork" && name == "Artwork"
            ));
        }
        for call in [
            "gallery.unlock(cg, artwork, name: \"Artwork\")",
            "extra.unlock(video, artwork)",
            "extra.unlock(cg)",
            "extra.unlock(cg, artwork, name: 42)",
            "extra.unlock(cg, artwork, unknown: true)",
        ] {
            let scenes = parse_native_scenes(&format!("scene a {{ {call} }}"));
            assert!(!errors(&scenes[0]).is_empty(), "{call}");
        }
    }

    #[test]
    fn named_effects_keep_single_use_loop_and_fade_distinct() {
        let scenes = parse_native_scenes(
            "scene a { se(door, id: hit, fade: 100ms), se(rain_asset, id: rain, loop: true, fade: 200ms), se.stop(hit, fade: 300ms) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(&scenes[0].report.actions[0], Action::SoundEffect { looped: false, id: Some(id), fade, .. } if id == "hit" && *fade == 0.1)
        );
        assert!(
            matches!(&scenes[0].report.actions[1], Action::SoundEffect { looped: true, fade, .. } if *fade == 0.2)
        );
        assert!(
            matches!(&scenes[0].report.actions[2], Action::SoundEffect { file: None, fade, .. } if *fade == 0.3)
        );
        for source in [
            "scene a { se(door, volume: 2) }",
            "scene a { se(door, loop: true) }",
            "scene a { se(none) }",
            "scene a { se(none, id: rain, fade: 100ms) }",
            "scene a { se(door, id: rain, loop: maybe) }",
            "scene a { se(door, fade: -1s) }",
            "scene a { bgm(song, fade: -1s) }",
            "scene a { bgm(song, fade: 450) }",
            "scene a { bgm(song, volume: invalid) }",
            "scene a { bgm(song, loop: maybe) }",
            "scene a { se.loop(rain, rain_asset) }",
            "scene a { se(click, fade_out: -1s) }",
            "scene a { se(click, loop: true, id: rain, fade_out: 1s) }",
        ] {
            let scenes = parse_native_scenes(source);
            assert!(!errors(&scenes[0]).is_empty());
            assert!(scenes[0].report.actions.is_empty());
        }
    }

    #[test]
    fn unified_se_accepts_named_argument_order_and_rejects_old_loop_command() {
        let canonical = parse_native_scenes(
            "scene a { se(rain_asset, volume: 0.5, loop: true, id: rain), se(click, fade_out: 200ms), se.stop(*, fade: 1s) }",
        );
        assert!(
            errors(&canonical[0]).is_empty(),
            "{:?}",
            canonical[0].report.diagnostics
        );
        assert!(
            matches!(&canonical[0].report.actions[1], Action::SoundEffect { fade_out, .. } if *fade_out == 0.2)
        );
        assert!(
            matches!(&canonical[0].report.actions[2], Action::SoundEffect { file: None, id: None, fade, .. } if *fade == 1.0)
        );
        let old = parse_native_scenes("scene a { se.loop(rain, rain_asset) }");
        assert!(!errors(&old[0]).is_empty());
        assert!(old[0].report.actions.is_empty());
    }

    #[test]
    fn camera_move_groups_shake_into_one_atomic_tween() {
        let scenes = parse_native_scenes(
            "scene a { camera.move(all, x: 10, shake: shake(amplitude: 4, frequency: 2, amplitude_randomness: 0.3), duration: 1s, tween: [x, shake_amplitude, shake_frequency], blocking: false) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(scenes[0].report.actions.as_slice(), [Action::SetCameraTween { spec }]
            if spec.shake.is_some_and(|value| value.shake.duration == 1.0 && value.randomness.amplitude == 0.3)
                && spec.transform.is_some() && !spec.blocking)
        );
        for source in [
            "scene a { camera.move(all, shake: shake(amplitude: -1, frequency: 2), duration: 1s) }",
            "scene a { camera.move(all, shake: shake(amplitude: 4), duration: 1s) }",
            "scene a { camera.move(all, shake: shake(amplitude: 4, frequency: 2, axis: invalid), duration: 1s) }",
            "scene a { camera.move(all, shake: shake(amplitude: 4, frequency: 2, frequency: 3), duration: 1s) }",
        ] {
            let scenes = parse_native_scenes(source);
            assert!(!errors(&scenes[0]).is_empty(), "{source}");
            assert!(scenes[0].report.actions.is_empty());
        }
    }

    #[test]
    fn rejects_invalid_v11_arguments_without_lowering() {
        let scenes = parse_native_scenes(
            "scene a { avatar.show(), vocal.play(voice, volume: 2), screen.film(maybe), ui.show(unknown) }",
        );
        assert!(!errors(&scenes[0]).is_empty());
        assert!(scenes[0].report.actions.is_empty());
    }

    #[test]
    fn lowers_v11_visual_and_media_commands_without_changing_v1() {
        let scenes = parse_native_scenes(
            "scene a { sprite.transform(hero, x: -24, duration: 300ms), sprite.transform(hero, alpha: 0.5), background.transform(scale_x: 1.1), sprite.transform(hero, brightness: 0.7), sprite.animate(hero, shake, duration: 300ms), sprite.transition(hero, enter: enter, duration: 300ms), se(rain_sound, id: rain, loop: true, volume: 0.5), se.stop(rain), video.play(cutscene, movie, loop: true, muted: true, alpha: 0.8, skippable: false, mode: mixed), background(room), sprite(hero, face) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert_eq!(actions.len(), 11);
        assert!(
            matches!(&actions[0], Action::SetTransform { id, transform, duration, .. } if id == "hero" && transform.apply_to(SpriteTransform::default()).offset_x == -24.0 && (*duration - 0.3).abs() < f32::EPSILON)
        );
        assert!(matches!(&actions[2], Action::SetTransform { id, .. } if id == "background"));
        assert!(
            matches!(&actions[3], Action::SpriteVisual { action, filter } if matches!(action.as_ref(), Action::SetTransform { id, .. } if id == "hero") && filter.brightness == Some(0.7))
        );
        assert!(
            matches!(&actions[6], Action::Effect { id: Some(id), file: Some(file), .. } if id == "rain" && file == "rain_sound")
        );
        assert!(
            matches!(&actions[7], Action::SoundEffect { id: Some(id), file: None, .. } if id == "rain")
        );
        assert!(
            matches!(&actions[8], Action::PlayVideo { video } if video.looped && !video.wait_for_finished && video.muted && video.mode == VideoMode::Mixed)
        );
        assert!(matches!(&actions[9], Action::ShowBg { .. }));
        assert!(matches!(&actions[10], Action::ShowSprite { .. }));
        let video = parse_native_scenes("scene a { video.play(cutscene, movie) }");
        assert!(
            matches!(&video[0].report.actions[0], Action::PlayVideo { video } if video.wait_for_finished)
        );
        let invalid =
            parse_native_scenes("scene a { video.play(cutscene, movie, loop: true, wait: true) }");
        assert!(
            errors(&invalid[0])
                .iter()
                .any(|error| error.contains("cannot use `wait: true`"))
        );
    }

    #[test]
    fn lowers_v11_shell_commands_with_typed_values() {
        let scenes = parse_native_scenes(
            r#"scene a { screen.curtain.show(color: rgba(0, 0.2, 0.4, 1), duration: 300ms), screen.curtain.hide(color: rgba(1, 1, 1, 0), duration: 300ms), text.float("Hello", x: 120, y: 240, color: rgba(1, 1, 1, 1), hold: 1s), scene.parallax(amplitude_percent: 5, scale: 1.1), particle.show(snow, snow, count: 120, wind: -4, fade_in: 200ms), let answer = false, ui.message(confirm, title: "Question", message: "Continue?", confirm_text: "Yes", cancel_text: "No", result: answer) }"#,
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert_eq!(actions.len(), 7);
        assert!(
            matches!(actions[0], Action::Curtain { visible: true, color, .. } if color[2] == 0.4)
        );
        assert!(matches!(actions[1], Action::Curtain { visible: false, .. }));
        assert!(
            matches!(&actions[2], Action::FloatingText { text, position, .. } if text == "Hello" && position[0] == 120.0)
        );
        assert!(
            matches!(&actions[3], Action::ConfigureSceneMouseParallax { parallax: Some(parallax) } if parallax.amplitude_percent == 5.0)
        );
        assert!(
            matches!(&actions[4], Action::ShowParticles { effect, .. } if effect.count == 120 && effect.wind == Some(-4.0))
        );
        assert!(
            matches!(&actions[6], Action::SystemMessage { spec } if spec.result_variable.as_deref() == Some("a::answer"))
        );
    }

    #[test]
    fn lowers_v11_structured_rows_in_source_order() {
        let scenes = parse_native_scenes(
            r#"scene a {
  text.intro(hold: true) { page("First"), page("Second") },
  sprite.sequence(hero, fps: 12, loop: true) { frame(hero_a), frame(hero_b) },
  sprite.sequence(hero, loop: false) { frame(hero_a, duration: 120ms), frame(hero_b, duration: 200ms) },
  sprite.select(hero, mood, default: hero_a) { case("happy", hero_b) },
  sprite.keyframes(hero, repeat: 2, blocking: true) { frame(x: -20, duration: 300ms), frame(x: 20, duration: 300ms) },
  assets.loading(mode: manual, lookahead: 5, blocking: true) { resource(room, kind: background), resource(hero_a, kind: figure) }
}"#,
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert_eq!(actions.len(), 6);
        assert!(
            matches!(&actions[0], Action::Intro { pages, hold: true } if pages == &["First", "Second"])
        );
        assert!(
            matches!(&actions[1], Action::ConfigureSpriteSequence { frames, fps, looped: true, .. } if frames == &["hero_a", "hero_b"] && *fps == 12.0)
        );
        assert!(
            matches!(&actions[2], Action::ConfigureTimedSpriteSequence { frame_durations, .. } if frame_durations == &[0.12, 0.2])
        );
        assert!(
            matches!(&actions[3], Action::SelectSpriteImage { variants, .. } if variants == &[("happy".into(), "hero_b".into())])
        );
        assert!(
            matches!(&actions[4], Action::AnimateKeyframes { frames, repeat: 2, .. } if frames.len() == 2)
        );
        assert!(
            matches!(&actions[5], Action::ConfigureLoading { strategy } if strategy.resources.len() == 2)
        );
    }

    #[test]
    fn lowers_rich_input_and_paragraph_style_without_legacy_wrappers() {
        let scenes = parse_native_scenes(
            r#"scene a { let age = 0, input.request(age, type: number, title: "Age", description: "Years", placeholder: "18", confirm_text: "OK", required_text: "Required", required: true, min_length: 0, max_length: 3, min_value: 0, max_value: 120, step: 1, true_text: "Yes", false_text: "No"), text.paragraph.style("custom-style", typewriter_speed: 0.03, reveal_duration: 300ms, reveal_effect: smooth_rise, reveal_distance: 12, reveal_scale: 1.1, reveal_rotation: 0, reveal_blur: 0) }"#,
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(
            matches!(&actions[1], Action::RequestInput { spec } if spec.variable == "a::age" && spec.max_value == Some(120.0) && spec.max_length == 3)
        );
        assert!(
            matches!(&actions[2], Action::SetParagraphStyle { typewriter_speed: Some(speed), text_reveal: Some(reveal), .. } if *speed == 0.03 && reveal.duration == 0.3)
        );
    }

    #[test]
    fn input_and_message_results_require_initialized_variables_of_the_right_type() {
        for (source, expected) in [
            (r#"input.request(name)"#, "unknown input variable"),
            (
                r#"let name = 0, input.request(name)"#,
                "input type does not match",
            ),
            (
                r#"let answer = "", input.request(answer, type: bool)"#,
                "input type does not match",
            ),
            (
                r#"input.request(name), let name = """#,
                "may be uninitialized",
            ),
            (
                r#"let answer = 0, ui.message(confirm, title: "?", message: "?", confirm_text: "OK", cancel_text: "Cancel", result: answer)"#,
                "must be a declared bool",
            ),
        ] {
            let parsed = parse_native_scenes(&format!("scene start {{ {source} }}"));
            assert!(
                errors(&parsed[0])
                    .iter()
                    .any(|error| error.contains(expected)),
                "{source}: {:?}",
                parsed[0].report.diagnostics
            );
        }
    }

    #[test]
    fn sprite_and_background_initial_state_survive_transition_lowering() {
        let scenes = parse_native_scenes(
            "scene a { background(room, transition: fade(300ms), alpha: 0.4), sprite(hero, face, position: right(x: 12, y: -20), layout: scene(fit: cover, x: 40, y: 10, anchor: point(x: 0.5, y: 1), width: 700, height: 900), blend: add, scale_x: 1.2, transition: fade(300ms)), sprite.update(hero, face_alt, position: center, layout: viewport(height: 0.8), scale: 1.1, blocking: false) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        let actions = &scenes[0].report.actions;
        assert!(matches!(&actions[0], Action::ShowBg { transform, .. } if transform.alpha == 0.4));
        assert!(
            matches!(&actions[1], Action::ShowSprite { position, layout: SpriteLayout::Scene(_), transform, blend: BlendMode::Add, .. } if matches!(position.x, keine_core::Anchor::Right(12.0)) && position.y == -20.0 && transform.scale_x == 1.2)
        );
        assert!(
            matches!(&actions[2], Action::PatchSprite { layout: Some(SpriteLayout::ViewportHeight(height)), blocking: false, .. } if *height == 0.8)
        );
    }

    #[test]
    fn camera_effect_patch_preserves_sparse_and_clear_values() {
        let scenes = parse_native_scenes(
            "scene a { camera.effect(scene, bloom_intensity: 0.4, focal_distance: none, lut_preset: \"warm\", godray_parallel: true, duration: 300ms) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(&scenes[0].report.actions[0], Action::SetPostProcess { effect, targets, .. } if *targets == CameraTargets::SCENE && effect.bloom_intensity == Some(0.4) && effect.focal_distance == Some(None) && effect.lut_preset == Some(Some("warm".into())))
        );
    }

    #[test]
    fn stage_mask_show_and_hide_preserve_typed_fields() {
        let scenes = parse_native_scenes(
            "scene a { stage.mask.show(iris, mode: clip, plane: topmost, scope: selected, targets: [hero], shape: ellipse, center_x: 50, center_y: 45, opacity: 0.7, color: rgba(1, 0, 0, 0.8), duration: 300ms), stage.mask.hide(iris, duration: 200ms, blocking: false) }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(&scenes[0].report.actions[0], Action::StageMask { mask: Some(mask), .. } if mask.targets == ["hero"] && mask.opacity == 0.7 && mask.color[0] == 1.0)
        );
        assert!(matches!(
            &scenes[0].report.actions[1],
            Action::StageMask {
                mask: None,
                blocking: false,
                ..
            }
        ));
    }

    #[test]
    fn conditional_sprite_selection_uses_strict_eiyashou_expression() {
        let scenes = parse_native_scenes(
            r#"scene a { let mood = "happy", sprite.select.when(hero, default: neutral) { case(mood == "happy", smile), case(mood == "sad", frown) } }"#,
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(&scenes[0].report.actions[1], Action::EiyashouSelectSpriteImageByCondition { variants, .. } if variants.len() == 2)
        );
        let invalid = parse_native_scenes(
            "scene a { sprite.select.when(hero, default: neutral) { case(1, smile) } }",
        );
        assert!(!errors(&invalid[0]).is_empty());
    }

    #[test]
    fn stage_timeline_lowers_tracks_and_all_event_kinds() {
        let scenes = parse_native_scenes(
            "scene a { stage.animate(opening, duration: 2s, repeat: 1, playback_rate: 1, blocking: false) { track(camera, x) { key(time: 0ms, value: 0), key(time: 1s, value: 20) }, track(character(hero), alpha, image: face) { key(time: 0ms, value: 1) }, event.camera.shake(time: 500ms, amplitude: 8, frequency: 12, duration: 300ms), event.camera.patch(time: 500ms, targets: scene, bloom_intensity: 0.4), event.particle(snow, snow, time: 400ms, duration: 1s), event.scene(next, time: 1s, fit: cover) { layer(fg, room, distance: 1, x: 0, y: 0) }, event.audio(theme, bgm, music, time: 100ms, volume: 0.8, loop: true) } }",
        );
        assert!(
            errors(&scenes[0]).is_empty(),
            "{:?}",
            scenes[0].report.diagnostics
        );
        assert!(
            matches!(&scenes[0].report.actions[0], Action::StageAnimation { animation } if animation.tracks.len() == 2 && animation.events.len() == 5 && animation.repeat == 1 && !animation.blocking && matches!(&animation.events[3].kind, keine_core::StageEventKind::Scene(scene) if scene.layers.len() == 1))
        );
    }

    #[test]
    fn lowers_explicit_scene_return_to_typed_ir() {
        let scenes = parse_native_scenes("scene a { return }");

        assert!(errors(&scenes[0]).is_empty());
        assert_eq!(scenes[0].report.actions, vec![Action::ReturnScene]);
    }

    #[test]
    fn interpolation_escape_and_typed_interpolation_are_lowered() {
        // IDs are persistent reading-history keys. Freeze values from the
        // original lowering, including repeated text occurrence suffixes.
        for (literal, text, id) in [
            (r#""你好""#, "你好", "a:8a0f9ad96dd222f8"),
            (
                r#""ASCII / literal""#,
                "ASCII / literal",
                "a:78792837a321d897",
            ),
            (r#""""#, "", "a:635e321f59277502"),
        ] {
            let scenes = parse_native_scenes(&format!("scene a {{ {literal}, {literal} }}"));
            assert!(errors(&scenes[0]).is_empty(), "{literal}");
            for (index, action) in scenes[0].report.actions.iter().enumerate() {
                let Action::EiyashouSay(dialogue) = action else {
                    panic!("{literal}: expected text")
                };
                assert_eq!(dialogue.text, EiyashouText::literal(text), "{literal}");
                assert_eq!(
                    dialogue.source_id,
                    format!("{id}:{}", index + 1),
                    "{literal}"
                );
            }
        }
        let escaped =
            parse_native_scenes(r#"scene a { "literal /${amount}; / and $ stay literal" }"#);
        assert!(errors(&escaped[0]).is_empty());
        assert!(
            matches!(&escaped[0].report.actions[0], Action::EiyashouSay(dialogue) if dialogue.text == EiyashouText::literal("literal ${amount}; / and $ stay literal"))
        );

        let interpolation = parse_native_scenes(r#"scene a { let amount = 3, "value ${amount}" }"#);
        assert!(errors(&interpolation[0]).is_empty());
        assert!(matches!(
            &interpolation[0].report.actions[1],
            Action::EiyashouSay(dialogue)
                if matches!(dialogue.text.parts.as_slice(), [EiyashouTextPart::Literal(prefix), EiyashouTextPart::Expression(EiyashouExpr::Variable(name))] if prefix == "value " && name == "a::amount")
        ));
    }

    #[test]
    fn removed_generic_setting_and_wide_video_parameters_are_errors() {
        let scenes = parse_native_scenes(
            r#"scene a { setting(theme, dark), video(movie, loop: true, wait: false) }"#,
        );
        let messages = errors(&scenes[0]);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("generic `setting"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("no `loop` or `wait`"))
        );
    }

    #[test]
    fn lowers_typed_variables_lists_control_flow_and_choice_branches() {
        let scenes = parse_native_scenes(
            r#"
scene start {
  let score = 0,
  let items = list(string),
  public let removed = "",
  items.append("key"),
  if ((score == 0) and ("key" in items)) {
    score += 1
  } else {
    score = 3
  },
  loop { break },
  choice("Next?") {
    @take "Take" when (score == 1): {
      items.insert(1, "ticket"),
      pop(items, 0, into: removed),
      goto(done)
    },
    @leave "Leave": goto(done)
  }
}
scene done { "${removed}" }
"#,
        );
        let diagnostics = scenes
            .iter()
            .flat_map(|scene| errors(scene))
            .collect::<Vec<_>>();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(scenes[0].report.actions.iter().any(|action| matches!(
            action,
            Action::EiyashouList {
                operation: EiyashouListOperation::Insert { .. },
                ..
            }
        )));
        assert!(
            scenes[0]
                .report
                .actions
                .iter()
                .any(|action| matches!(action, Action::EiyashouJumpIf { .. }))
        );
        assert!(scenes[0].report.actions.iter().any(
            |action| matches!(action, Action::EiyashouMenu { choices, .. } if choices.len() == 2)
        ));
    }

    #[test]
    fn rejects_type_errors_duplicate_ids_and_maybe_uninitialized_reads() {
        // IDs are compared by content across scenes, including every repeat,
        // even when the duplicate registry borrows separate action strings.
        let repeated = parse_native_scenes(
            "scene a { @shared \"one\" }\nscene b { @shared \"two\" }\nscene c { @shared \"three\" }",
        );
        assert!(errors(&repeated[0]).is_empty());
        for scene in &repeated[1..] {
            assert_eq!(scene.report.diagnostics.len(), 1);
            let diagnostic = &scene.report.diagnostics[0];
            assert_eq!(diagnostic.level, DiagnosticLevel::Error);
            assert_eq!(diagnostic.span, scene.report.spans[0]);
            assert_eq!(diagnostic.message, "duplicate stable source id `shared`");
        }
        let scenes = parse_native_scenes(
            r#"
scene start {
  let condition = true,
  if (condition) { let key = "yes" },
  @same "first",
  @same "second",
  condition = 1,
  "${key}"
}
"#,
        );
        let messages = errors(&scenes[0]);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("duplicate stable source id"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("assignment type"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("may be uninitialized"))
        );
    }
}
