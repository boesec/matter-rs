//! The web UI against the list of the engine: what the controller names is said in words.

use matter_rs_engine::CommissioningStep;
use matter_rs_ui_core::controller::{Commissioning, words};
use serde_json::json;

/// What the page shows of a commissioning that failed at `step`, with the message as the
/// service words it.
fn failed_at(step: &str) -> String {
    let commissioning: Commissioning = serde_json::from_value(json!({
        "node": 2, "state": "failed",
        "error": {
            "code": "commissioning_failed",
            "message": format!("the commissioning failed while {step}: no answer"),
            "step": step,
        },
    }))
    .unwrap();
    words::commissioning(&commissioning).0
}

#[test]
fn every_step_of_the_engine_has_words() {
    for step in CommissioningStep::ALL {
        let name = step.name();
        assert_ne!(words::step(name), name, "the step {name} has no words");
    }
}

#[test]
fn a_failure_at_any_step_of_the_engine_names_it_in_words() {
    for step in CommissioningStep::ALL {
        let name = step.name();
        let said = failed_at(name);
        assert!(
            said.starts_with(&format!(
                "The commissioning failed at the step “{}”: no answer.",
                words::step(name)
            )),
            "{said}"
        );
    }
}
