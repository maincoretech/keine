//! Scene-local bindings lower to distinct keys in the existing variable store.

use std::collections::HashMap;

use keine_core::{
    Action, EiyashouExpr, EiyashouListOperation, EiyashouPlace, EiyashouText, EiyashouTextPart,
};

pub(super) fn resolve_local_references(action: &mut Action, locals: &HashMap<String, String>) {
    let resolve = |name: &mut String| {
        if let Some(key) = locals.get(name) {
            name.clone_from(key);
        }
    };
    let expr = |value: &mut EiyashouExpr| resolve_expression(value, &resolve);
    let text = |value: &mut EiyashouText| {
        for part in &mut value.parts {
            if let EiyashouTextPart::Expression(value) = part {
                expr(value);
            }
        }
    };
    match action {
        Action::EiyashouSet {
            target,
            expression,
            initialize_once,
            ..
        } => {
            // Declarations already carry their own visibility; resolve only
            // assignment targets and initializer reads.
            match target {
                EiyashouPlace::Variable(name) if !*initialize_once => resolve(name),
                EiyashouPlace::Index { variable, index } => {
                    resolve(variable);
                    expr(index);
                }
                EiyashouPlace::Variable(_) => {}
            }
            expr(expression);
        }
        Action::EiyashouList {
            variable,
            operation,
        } => {
            resolve(variable);
            match operation {
                EiyashouListOperation::Append(value) | EiyashouListOperation::Remove(value) => {
                    expr(value)
                }
                EiyashouListOperation::Insert { index, value } => {
                    expr(index);
                    expr(value);
                }
                EiyashouListOperation::Pop { index, into } => {
                    if let Some(index) = index {
                        expr(index);
                    }
                    resolve(into);
                }
                EiyashouListOperation::Clear => {}
            }
        }
        Action::EiyashouSay(dialogue) => text(&mut dialogue.text),
        Action::EiyashouMenu { prompt, choices } => {
            text(prompt);
            for choice in choices {
                text(&mut choice.text);
                if let Some(condition) = &mut choice.show_when {
                    expr(condition);
                }
            }
        }
        Action::EiyashouJumpIf { condition, .. } => expr(condition),
        Action::EiyashouSelectSpriteImageByCondition { variants, .. } => {
            for (condition, _) in variants {
                expr(condition);
            }
        }
        Action::SelectSpriteImage { variable, .. } => resolve(variable),
        Action::RequestInput { spec } => resolve(&mut spec.variable),
        Action::SystemMessage { spec } => {
            if let Some(variable) = &mut spec.result_variable {
                resolve(variable);
            }
        }
        Action::Flow { action, .. } | Action::SpriteVisual { action, .. } => {
            resolve_local_references(action, locals);
        }
        _ => {}
    }
}

fn resolve_expression(expression: &mut EiyashouExpr, resolve: &impl Fn(&mut String)) {
    match expression {
        EiyashouExpr::Variable(name) => resolve(name),
        EiyashouExpr::Unary { value, .. } | EiyashouExpr::Length(value) => {
            resolve_expression(value, resolve);
        }
        EiyashouExpr::Binary { left, right, .. }
        | EiyashouExpr::Index {
            list: left,
            index: right,
        } => {
            resolve_expression(left, resolve);
            resolve_expression(right, resolve);
        }
        EiyashouExpr::List(values) => {
            for value in values {
                resolve_expression(value, resolve);
            }
        }
        EiyashouExpr::Literal(_) | EiyashouExpr::EmptyList(_) => {}
    }
}
