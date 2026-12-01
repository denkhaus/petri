//! Fork (denkhaus/work#1327): a `script` on a node that does not lower as
//! a command stage is refused, not warned about.
//!
//! The shape-kind rule — a parallelogram is a command stage — is documented
//! nowhere a workflow author reads it while writing the graph, and the
//! lowering used to answer a dead `script` on an agent-shaped node with the
//! `attractor.inert_attribute` warning (and, without a `prompt`, with
//! `attractor.prompt_missing` beside it): two lines in a wall of output
//! while the engine ran the node as an LLM agent and the script never fired.
//! The retro that filed this (sprint-87, "alle bauen") lost two lab rounds
//! to exactly that.
//!
//! This module owns the fork's rule: a node carrying `script` whose kind is
//! a known non-command kind is an ERROR naming the fix, so `petri check` and
//! every host that embeds Petri (Fabro's validate and publish among them)
//! refuse the workflow. A node with both `script` and `prompt` stays with
//! `attractor.script_prompt_conflict`, which is the more specific refusal;
//! a node whose `type` or shape is unknown stays with `unknown_type` /
//! `unknown_shape` instead of a second, misleading message. The presence
//! pin is `frontend/tests/fork_script_shape.rs`.

use frontend::{Diagnostic, Diagnostics};

use super::{Kind, shape_of};
use crate::model::NodeDecl;

/// Fork (denkhaus/work#1327): `script` runs only on command stages. On any
/// other known kind it is inert — the engine runs the node as its own kind —
/// so the attribute is refused with the shape rule as the fix.
pub(super) fn script_requires_command(node: &NodeDecl, kind: Kind, diags: &mut Diagnostics) {
    if kind == Kind::Command
        || !node.attrs.contains("script")
        // The conflict refusal is strictly more specific: no kind reads both.
        || node.attrs.contains("prompt")
        || !kind_is_known(node)
    {
        return;
    }
    diags.push(
        Diagnostic::error(
            "attractor.script_requires_command",
            node.attrs.span_of("script", &node.span),
            format!(
                "node `{}` carries `script` but is a {} node; a script attribute only runs on \
                 command stages — shape=parallelogram — and is inert on this node",
                node.id,
                kind.name()
            ),
        )
        .with_hint(
            "remove `script`, or make the node a command stage: `shape=parallelogram` \
             (or `type=\"command\"`)",
        ),
    );
}

/// Whether the node's `type` or shape names a kind, mirroring the lowering's
/// own check: a node whose kind is not known carries `unknown_type` or
/// `unknown_shape` already, and a second message naming a kind it does not
/// have would only mislead.
fn kind_is_known(node: &NodeDecl) -> bool {
    match node.attrs.text("type") {
        Some(name) => Kind::from_type(&name).is_some(),
        None => Kind::from_shape(&shape_of(node)).is_some(),
    }
}
