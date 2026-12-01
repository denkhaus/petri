//! Fork presence pin (denkhaus/work#1327): a `script` on a node that does
//! not lower as a command stage is refused. A `just vendor import` from a
//! wrong fork state rewrites the tree cleanly and would silently drop the
//! fork module — this file is the pin that fails when that happens, and it
//! was written red-first against the old warning-only behavior.

mod support;

use frontend::{CompileInputs, NoFiles};
use frontend_attractor::kinds::COMMAND_KIND;
use frontend_attractor::load;
use support::{diagnostics, dot, lower_ok, node};

/// The lab specimen: a box node with a script and no prompt. The engine
/// runs it as an agent and the script never fires, so the lowering refuses
/// it with the shape rule as the teaching error, and a rejected workflow
/// hands back no graph.
#[test]
fn a_script_on_an_agent_node_is_refused_with_the_shape_rule() {
    let lowered = load(
        "w.fabro",
        &dot(r#"
        work [shape=box, label="Work", script="just do it"]
        start -> work -> exit
    "#),
        &NoFiles,
        &CompileInputs::new(),
    );
    let refusal = lowered
        .diagnostics
        .iter()
        .find(|d| d.code == "attractor.script_requires_command")
        .expect("an agent node carrying a script is refused");
    assert!(refusal.is_error());
    assert!(
        refusal.message.contains("parallelogram"),
        "the error teaches the shape rule: {refusal}"
    );
    assert!(refusal.hint.is_some(), "the error names the fix");
    assert!(
        lowered.graph.is_none(),
        "an error rejects the graph, so validate and publish refuse it"
    );
}

/// A script beside a prompt keeps the more specific conflict refusal; an
/// explicitly typed agent node is refused the same way a box-shaped one is.
#[test]
fn typed_agent_nodes_are_refused_and_the_conflict_stays_specific() {
    let conflict = load(
        "w.fabro",
        &dot(r#"
        c [type="agent", prompt="x", script="ls"]
        start -> c -> exit
    "#),
        &NoFiles,
        &CompileInputs::new(),
    )
    .diagnostics;
    assert!(
        conflict
            .iter()
            .any(|d| d.code == "attractor.script_prompt_conflict"),
        "the both-attributes refusal is the specific one"
    );
    assert!(
        !conflict
            .iter()
            .any(|d| d.code == "attractor.script_requires_command"),
        "the fork rule stays out of the conflict's way"
    );

    let typed = load(
        "w.fabro",
        &dot(r#"
        a [type="agent", script="ls"]
        start -> a -> exit
    "#),
        &NoFiles,
        &CompileInputs::new(),
    )
    .diagnostics;
    assert!(
        typed
            .iter()
            .any(|d| d.code == "attractor.script_requires_command" && d.is_error()),
        "an explicit agent type is not a way around the rule"
    );
}

/// The two shapes that keep working: a parallelogram runs the script, and a
/// node with no shape or type at all is inferred to be a command from the
/// `script` itself.
#[test]
fn command_stages_and_inferred_commands_still_lower() {
    for (name, body) in [
        ("c", "c [shape=parallelogram, script=\"true\"]"),
        ("inferred", "inferred [label=\"Inferred\", script=\"true\"]"),
    ] {
        let graph = lower_ok(&dot(&format!("{body}\n        start -> {name} -> exit")));
        assert_eq!(node(&graph, name).step.kind, COMMAND_KIND);
        assert!(
            !diagnostics(&dot(&format!("{body}\n        start -> {name} -> exit")))
                .iter()
                .any(|d| d.code == "attractor.script_requires_command"),
            "command stages are not refused: {body}"
        );
    }
}
