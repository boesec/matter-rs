//! The process adapter with real programs: the reference adapter, the session the contract
//! writes out, and programs that break every rule. A bridge on the fake engine plays the
//! node; the test plays the controller.
//!
//! The programs are Python scripts, as the reference adapter is; the tests need `python3`.
//! Every test waits for what it asserts, never for a time, and checks that the processes it
//! started are gone.

#![cfg(all(unix, feature = "role-bridge"))]

mod support;

use std::fs;
use std::time::Duration;

use matter_rs_adapter_api::{Health, SupervisorOptions};
use matter_rs_adapter_process::{Limits, SecretValue};
use matter_rs_bridge::{Attribute, Options};
use matter_rs_engine::{Secret, Status, Value};
use serde_json::{Value as Json, json};
use support::{
    Harness, OTHER, Scratch, config, exists, file, notes, pid, program, python, quick,
    quick_restarts, repository, runs, support as support_dir, until,
};

/// The process of a program of an earlier run is gone, and so is the one of the last run
/// once the harness has stopped.
async fn gone(pid: u32) {
    until(&format!("process {pid} is gone"), || !exists(pid)).await;
}

/// The reference adapter puts its lamp on the bridge with the state it has, a controller's
/// command reaches it, and it comes back with what it was told after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reference_adapter_bridges_a_lamp() {
    let scratch = Scratch::new("reference");
    let state = scratch.dir.join("state");
    fs::write(&state, "on\n").unwrap();
    let lamp = repository().join("examples/process-adapter/lamp.py");
    // The bounds of the contract, as a service runs it.
    let harness = Harness::start(vec![(
        "lamp",
        config(python(), &[&lamp, &state]),
        Limits::default(),
    )])
    .await;

    // The lamp is on the bridge, and its state is what the node serves.
    harness.until_served("lamp", "lamp").await;
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    // A controller switches it off: the command reaches the program, which acts on it.
    assert_eq!(harness.switch("lamp", false).await, Status::Success);
    until("the lamp has switched off", || {
        fs::read_to_string(&state).is_ok_and(|text| text == "off\n")
    })
    .await;
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(false))
    );
    assert_eq!(harness.switch("lamp", true).await, Status::Success);
    until("the lamp has switched on", || {
        fs::read_to_string(&state).is_ok_and(|text| text == "on\n")
    })
    .await;

    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
}

/// The steps of the session that `doc/process-adapter.md` writes out.
fn documented_session() -> Vec<Json> {
    let document =
        fs::read_to_string(repository().join("doc/process-adapter.md")).expect("read the contract");
    let section = document
        .split("\n## A whole session\n")
        .nth(1)
        .expect("the contract has the section `A whole session`");
    let block = section
        .split("```")
        .nth(1)
        .expect("the section has a block");
    let steps: Vec<Json> = block
        .lines()
        .filter_map(|line| {
            let (from, message) = match line.split_at_checked(2)? {
                ("< ", message) => ("service", message),
                ("> ", message) => ("program", message),
                _ => return None,
            };
            let message: Json = serde_json::from_str(message).unwrap_or_else(|error| {
                panic!("a line of the session is no JSON: {line}: {error}")
            });
            Some(json!({ "from": from, "message": message }))
        })
        .collect();
    assert!(steps.len() >= 10, "the session has its steps: {steps:?}");
    steps
}

/// The session of the contract, played against the adapter: a program that sends exactly the
/// lines of the program gets exactly the lines of the service, and the node shows what the
/// session says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_of_the_contract_runs_as_written() {
    let scratch = Scratch::new("session");
    let dir = scratch.of("garden");
    let steps = documented_session();
    let steps_file = dir.join("steps");
    fs::write(
        &steps_file,
        steps
            .iter()
            .map(|step| format!("{step}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let stop = steps
        .iter()
        .position(|step| step["message"]["type"] == "stop")
        .expect("the session ends with the request to stop");
    assert_eq!(stop, steps.len() - 1, "nothing follows the request to stop");
    let replay = support_dir().join("replay.py");
    let harness = Harness::start(vec![(
        "garden",
        config(python(), &[&replay, &dir, &steps_file]),
        quick(),
    )])
    .await;
    let outcome = || file(&scratch, "garden", "outcome");
    let step = || {
        file(&scratch, "garden", "step")
            .and_then(|text| text.parse::<usize>().ok())
            .unwrap_or(0)
    };

    // The program announces a lamp and a gate and says that it is ready.
    harness.until_served("garden", "lamp").await;
    assert_eq!(harness.reachable("gate"), Some(true));
    assert_eq!(
        harness.value("lamp", Attribute::CurrentLevel),
        Some(Value::U8(128))
    );

    // A controller switches the lamp on: answered at once, and the program is told.
    assert_eq!(harness.switch("lamp", true).await, Status::Success);
    // A controller opens the gate, which answers its commands itself: the controller has its
    // answer when the program has sent its result.
    assert_eq!(harness.switch("gate", true).await, Status::Success);
    assert_eq!(
        harness.value("gate", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    // What the program reports on its own shows on the node.
    until("the session is through but for the request to stop", || {
        assert_eq!(outcome(), None, "the session differs");
        step() == stop
    })
    .await;
    until("the node shows what the program reported last", || {
        harness.value("lamp", Attribute::CurrentLevel) == Some(Value::U8(40))
            && harness.reachable("gate") == Some(false)
            && harness.health("garden") == Health::Degraded("the gate does not answer".into())
    })
    .await;

    // The service stops: the program is asked to, and ends.
    let program = file(&scratch, "garden", "pid");
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    assert_eq!(outcome().as_deref(), Some("ok"));
    assert_eq!(program, None, "the replay writes no process id");
}

/// A light whose program switches it on the first command and dies on the second.
const CRASHES: &str = r#"
hello()
lamp()
send({"type": "ready"})
def on_command(message):
    if RUN == 1:
        os._exit(3)
    send({"type": "values", "key": "lamp", "values": {"on-off": message["on"]}})
serve(on_command)
"#;

/// A program that ends without a word is started again; its devices are unreachable in
/// between and come back, and nothing of it shows on another adapter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_crashes_is_started_again() {
    let scratch = Scratch::new("crash");
    let harness = Harness::start(vec![(
        "crash",
        program(&scratch, "crash", CRASHES),
        quick(),
    )])
    .await;
    harness.until_served("crash", "lamp").await;
    let endpoint = harness.endpoint("lamp");
    let first = pid(&scratch, "crash").unwrap();

    assert_eq!(harness.switch("lamp", true).await, Status::Success);
    until("the program runs a second time and serves its lamp", || {
        runs(&scratch, "crash") == 2
            && harness.reachable_changes(endpoint) == [false, true]
            && harness.health("crash") == Health::Healthy
    })
    .await;
    gone(first).await;
    // The second run takes commands as if nothing had happened.
    assert_eq!(harness.switch("lamp", false).await, Status::Success);
    until("the second run got the command", || {
        notes(&scratch, "crash")
            .iter()
            .any(|note| note.contains("\"on\": false"))
    })
    .await;

    harness.other_is_unharmed().await;
    let second = pid(&scratch, "crash").unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(second).await;
}

/// A program that greets, announces its light and then neither reads nor writes any more.
const HANGS: &str = r#"
hello()
lamp()
send({"type": "ready"})
if RUN == 1:
    sleep_forever()
serve()
"#;

/// A program that hangs is found by the ping it does not answer, ended and started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_hangs_is_ended_and_started_again() {
    let scratch = Scratch::new("hang");
    let limits = Limits {
        ping_interval: Duration::from_millis(50),
        ping_timeout: Duration::from_millis(500),
        ..quick()
    };
    let harness = Harness::start(vec![("hang", program(&scratch, "hang", HANGS), limits)]).await;
    until("the first run has announced its lamp", || {
        harness.has("lamp")
    })
    .await;
    let endpoint = harness.endpoint("lamp");
    let first = pid(&scratch, "hang").unwrap();

    until("the program runs a second time and serves its lamp", || {
        // A later run that is slow to answer on a busy machine is ended like the first.
        let changes = harness.reachable_changes(endpoint);
        runs(&scratch, "hang") >= 2
            && changes.first() == Some(&false)
            && changes.last() == Some(&true)
            && harness.health("hang") == Health::Healthy
    })
    .await;
    gone(first).await;
    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "hang").unwrap()).await;
}

/// A program that reports a new state of its light as fast as it can write, for ever, while
/// it still answers pings.
const FLOODS: &str = r#"
hello()
lamp()
send({"type": "ready"})
def flood():
    on = False
    while True:
        on = not on
        send({"type": "values", "key": "lamp", "values": {"on-off": on}})
threading.Thread(target=flood, daemon=True).start()
serve()
"#;

/// A program that floods is read at the rate of the contract and no faster: the node is not
/// drowned in reports, another adapter works as before, and the service stops as always.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_floods_is_read_at_a_bounded_rate() {
    let scratch = Scratch::new("flood");
    let limits = Limits {
        message_burst: 20,
        messages_per_second: 50,
        ..quick()
    };
    let harness = Harness::start(vec![("flood", program(&scratch, "flood", FLOODS), limits)]).await;
    until("the lamp is announced", || harness.has("lamp")).await;
    let endpoint = harness.endpoint("lamp");
    let started = std::time::Instant::now();
    let before = harness.on_off_changes(endpoint);
    until("120 more reports came through", || {
        harness.on_off_changes(endpoint) >= before + 120
    })
    .await;
    // 120 messages are the burst of 20 and 100 more at 50 a second: two seconds at least.
    // A program that was read as fast as it writes would be through in milliseconds.
    assert!(
        started.elapsed() >= Duration::from_millis(1900),
        "120 reports took {:?}",
        started.elapsed()
    );
    harness.other_is_unharmed().await;
    assert_eq!(harness.health("flood"), Health::Healthy);
    assert_eq!(runs(&scratch, "flood"), 1);
    let program = pid(&scratch, "flood").unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
}

/// A program that writes anything but messages between its messages.
const JUNK: &str = r#"
hello()
raw("this is not JSON\n")
raw("[1, 2, 3]\n")
raw("{\"no\": \"type\"}\n")
raw("{\"type\": \"values\", \"key\": \"lamp\"}\n")
sys.stdout.buffer.write(b"\xff\xfe\x00\x1b[2J\n")
sys.stdout.flush()
raw("\n\n")
send({"type": "device", "key": "lamp", "name": "lamp", "kind": "toaster"})
send({"type": "from-a-newer-version", "anything": {"goes": [1, 2]}})
send({"type": "values", "key": "nobody", "values": {"on-off": True}})
send({"type": "values", "key": "other", "values": {"on-off": True}})
send({"type": "device", "key": "other", "name": "Mine now", "kind": "on-off-light", "values": {"on-off": True}})
send({"type": "remove", "key": "other", "forget": True})
lamp(surplus="fields", are={"ignored": True})
send({"type": "values", "key": "lamp", "values": {"on-off": 7}})
send({"type": "values", "key": "lamp", "part": 3, "values": {"on-off": True}})
send({"type": "values", "key": "lamp", "values": {"level": 3}})
send({"type": "event", "key": "lamp", "event": "initial-press", "position": 1})
send({"type": "result", "id": 99, "ok": True})
send({"type": "pong", "id": 99})
send({"type": "ready", "more": 1})
serve()
"#;

/// Junk between the messages of a program is refused line by line: the program is told, the
/// messages that are right are used, and the device of another adapter cannot be touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn junk_is_refused_and_the_rest_is_used() {
    let scratch = Scratch::new("junk");
    let harness = Harness::start(vec![("junk", program(&scratch, "junk", JUNK), quick())]).await;
    harness.until_served("junk", "lamp").await;
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(false))
    );

    let errors = || -> Vec<String> {
        notes(&scratch, "junk")
            .into_iter()
            .filter_map(|note| note.strip_prefix("error: ").map(str::to_owned))
            .collect()
    };
    until(
        "the program was told about every line that was not used",
        || errors().len() >= 14,
    )
    .await;
    let errors = errors();
    assert_eq!(errors.len(), 14, "{errors:#?}");
    for (error, expected) in errors.iter().zip([
        "the line is not JSON",
        "the line is not a JSON object",
        "the message has no `type`",
        "missing field `values`",
        "the line is not JSON",
        "`toaster` is not a device kind",
        "device `nobody` is not announced",
        "device `other` is not announced",
        "device other belongs to adapter mock/other",
        "device other belongs to adapter mock/other",
        "invalid value",
        "has no part 3",
        "has no CurrentLevel",
        "does not produce this event",
    ]) {
        assert!(
            error.contains(expected),
            "{error:?} does not say {expected:?}"
        );
        assert!(error.chars().all(|c| !c.is_control()), "{error:?}");
    }

    assert_eq!(runs(&scratch, "junk"), 1, "junk does not end the program");
    assert_eq!(
        harness.value(OTHER, Attribute::OnOff),
        Some(Value::Bool(false))
    );
    harness.other_is_unharmed().await;
    let program = pid(&scratch, "junk").unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
}

/// A program whose first run writes a line that never ends.
const ENDLESS_LINE: &str = r#"
hello()
lamp()
send({"type": "ready"})
if RUN == 1:
    block = "x" * 65536
    try:
        while True:
            raw(block)
    except OSError:
        os._exit(0)
serve()
"#;

/// A line without end is not read to its end: at the bound the program is ended, and the next
/// run is served. The service held no more of the line than the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_without_end_ends_the_program() {
    let scratch = Scratch::new("endless");
    let harness = Harness::start(vec![(
        "endless",
        program(&scratch, "endless", ENDLESS_LINE),
        quick(),
    )])
    .await;
    until("the first run has announced its lamp", || {
        harness.has("lamp")
    })
    .await;
    let endpoint = harness.endpoint("lamp");
    let first = pid(&scratch, "endless").unwrap();
    until("the program runs a second time and serves its lamp", || {
        runs(&scratch, "endless") == 2
            && harness.reachable_changes(endpoint) == [false, true]
            && harness.health("endless") == Health::Healthy
    })
    .await;
    gone(first).await;
    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "endless").unwrap()).await;
}

/// A program that fills its standard error: megabytes without a line end, then lines without
/// number, with everything a terminal obeys.
const NOISY: &str = r#"
hello()
lamp()
send({"type": "ready"})
def noise():
    sys.stderr.write("y" * (4 * 1024 * 1024))
    sys.stderr.flush()
    while True:
        sys.stderr.write("\x1b[2J fake\rline \x00 " + "z" * 5000 + "\n")
threading.Thread(target=noise, daemon=True).start()
def on_command(message):
    send({"type": "values", "key": "lamp", "values": {"on-off": message["on"]}})
serve(on_command)
"#;

/// Whatever a program writes to its standard error, it is served as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noise_on_standard_error_changes_nothing() {
    let scratch = Scratch::new("noisy");
    let harness = Harness::start(vec![("noisy", program(&scratch, "noisy", NOISY), quick())]).await;
    harness.until_served("noisy", "lamp").await;
    for on in [true, false, true] {
        let wanted = format!("\"on\": {on}");
        let seen = notes(&scratch, "noisy").len();
        assert_eq!(harness.switch("lamp", on).await, Status::Success);
        until("the program got the command", || {
            notes(&scratch, "noisy")
                .iter()
                .skip(seen)
                .any(|note| note.contains(&wanted))
        })
        .await;
    }
    assert_eq!(runs(&scratch, "noisy"), 1);
    assert_eq!(harness.health("noisy"), Health::Healthy);
    harness.other_is_unharmed().await;
    let program = pid(&scratch, "noisy").unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
}

/// A program that never says a word.
const SILENT: &str = "sleep_forever()\n";

/// A program that does not greet is ended and started again, with a pause that grows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_greet_is_restarted_with_a_growing_pause() {
    let scratch = Scratch::new("silent");
    let limits = Limits {
        hello_timeout: Duration::from_millis(200),
        ..quick()
    };
    let harness = Harness::start(vec![(
        "silent",
        program(&scratch, "silent", SILENT),
        limits,
    )])
    .await;
    let mut pauses: Vec<(u32, Duration)> = Vec::new();
    until("the program was started again three times", || {
        if let Health::Restarting { attempt, next_in } = harness.health("silent")
            && pauses.last().is_none_or(|(last, _)| *last != attempt)
        {
            pauses.push((attempt, next_in));
        }
        pauses.last().is_some_and(|(attempt, _)| *attempt >= 3)
    })
    .await;
    // 20 ms, 40 ms, 80 ms, ... up to 200 ms, as the supervisor of the test is set up; a poll
    // may miss one.
    for (attempt, pause) in &pauses {
        let doubled = Duration::from_millis(20) * 2_u32.saturating_pow(attempt - 1).min(1 << 10);
        assert_eq!(*pause, doubled.min(Duration::from_millis(200)));
    }
    harness.other_is_unharmed().await;
    harness.stop().await;
    // No run is left, not even one that was ended before it could write down who it is.
    scratch.until_no_process_is_left().await;
}

/// Junk in place of the greeting ends the run at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anything_but_a_greeting_first_ends_the_run() {
    let scratch = Scratch::new("no-greeting");
    for (name, body) in [
        (
            "words",
            "if RUN == 1:\n    raw('Starting up...\\n')\nhello()\nlamp()\nsend({'type': 'ready'})\nserve()\n",
        ),
        (
            "early",
            "if RUN == 1:\n    lamp()\nhello()\nlamp()\nsend({'type': 'ready'})\nserve()\n",
        ),
        (
            "closed",
            "if RUN == 1:\n    sys.exit(4)\nhello()\nlamp()\nsend({'type': 'ready'})\nserve()\n",
        ),
    ] {
        let harness = Harness::start(vec![(name, program(&scratch, name, body), quick())]).await;
        harness.until_served(name, "lamp").await;
        assert_eq!(runs(&scratch, name), 2, "{name}");
        let program = pid(&scratch, name).unwrap();
        harness.stop().await;
        scratch.until_no_process_is_left().await;
        gone(program).await;
    }
}

/// A program of another version of the protocol is not started again: it would not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_of_another_version_is_given_up() {
    let scratch = Scratch::new("version");
    let harness = Harness::start(vec![(
        "version",
        program(&scratch, "version", "hello(2)\nserve()\n"),
        quick(),
    )])
    .await;
    until("the instance has failed for good", || {
        matches!(harness.health("version"), Health::Failed(_))
    })
    .await;
    let Health::Failed(reason) = harness.health("version") else {
        unreachable!();
    };
    assert!(reason.contains("version 2"), "{reason}");
    let program = pid(&scratch, "version").unwrap();
    gone(program).await;
    assert_eq!(runs(&scratch, "version"), 1);
    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
}

/// A program that cannot be started is tried again, and is served once it is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_is_not_there_is_tried_again() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("missing");
    let dir = scratch.of("missing");
    let missing = scratch.dir.join("no-such-program");
    let harness =
        Harness::start(vec![("missing", config(missing.clone(), &[&dir]), quick())]).await;
    until(
        "the instance was tried twice",
        || matches!(harness.health("missing"), Health::Restarting { attempt, .. } if attempt >= 2),
    )
    .await;
    assert!(!harness.has("lamp"));
    harness.other_is_unharmed().await;

    // The program appears, whole at once: the next try finds it.
    let prelude = fs::read_to_string(support_dir().join("prelude.py")).unwrap();
    let body = format!(
        "#!{}\n{prelude}\nhello()\nlamp()\nsend({{'type': 'ready'}})\nserve()\n",
        python().display()
    );
    let staged = scratch.dir.join("staged");
    fs::write(&staged, body).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&staged, &missing).unwrap();
    harness.until_served("missing", "lamp").await;
    assert_eq!(runs(&scratch, "missing"), 1);
    let program = pid(&scratch, "missing").unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
}

/// A light that answers its commands itself: the first with yes, the second with no, the
/// third not at all.
const CONFIRMS: &str = r#"
hello()
lamp(confirm=True)
send({"type": "ready"})
count = 0
def on_command(message):
    global count
    count += 1
    if count == 1:
        send({"type": "result", "id": message["id"], "ok": True})
    elif count == 2:
        send({"type": "result", "id": message["id"], "ok": False, "status": "busy"})
    elif count == 4:
        send({"type": "result", "id": message["id"], "ok": True})
serve(on_command)
"#;

/// A device announced with `confirm` has its commands answered by the program: the
/// controller hears what the program says, and nothing changes without its yes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_are_answered_by_the_program() {
    let scratch = Scratch::new("confirm");
    let harness = Harness::start_with(
        quick_restarts(),
        Duration::from_millis(500),
        vec![("confirm", program(&scratch, "confirm", CONFIRMS), quick())],
    )
    .await;
    harness.until_served("confirm", "lamp").await;

    assert_eq!(harness.switch("lamp", true).await, Status::Success);
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(true))
    );
    let commands = || -> Vec<Json> {
        notes(&scratch, "confirm")
            .iter()
            .filter_map(|note| note.strip_prefix("command: "))
            .map(|command| serde_json::from_str(command).unwrap())
            .collect()
    };
    assert_eq!(
        commands()[0],
        json!({ "type": "command", "key": "lamp", "part": 0, "command": "set-on-off",
                "on": true, "id": 1 })
    );

    assert_eq!(harness.switch("lamp", false).await, Status::Busy);
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    // No answer: the bridge gives up after its response timeout.
    assert_eq!(harness.switch("lamp", false).await, Status::Failure);
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    assert_eq!(harness.switch("lamp", false).await, Status::Success);
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(false))
    );
    assert_eq!(commands().len(), 4);
    assert_eq!(commands()[3]["id"], 4);

    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "confirm").unwrap()).await;
}

/// A program that does not know the state of its light at first, and one that says later
/// whether it reaches its light.
const UNKNOWN: &str = r#"
hello()
send({"type": "device", "key": "lamp", "name": "lamp", "kind": "on-off-light",
      "unknown": {"on-off": False}})
send({"type": "device", "key": "far", "name": "far", "kind": "on-off-light",
      "values": {"on-off": True}, "reachable": False})
send({"type": "ready"})
def on_command(message):
    if message["key"] == "far" and message["command"] == "identify":
        return
    if message["on"]:
        send({"type": "values", "key": "lamp", "values": {"on-off": True}})
        send({"type": "reachable", "key": "far", "reachable": True})
    else:
        send({"type": "reachable", "key": "lamp", "reachable": False})
serve(on_command)
"#;

/// A device whose state the program does not know is not shown as reachable until the
/// program reports it; `reachable` is the program's word on a device it knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_without_a_known_state_is_unreachable_until_it_has_one() {
    let scratch = Scratch::new("unknown");
    let harness = Harness::start(vec![(
        "unknown",
        program(&scratch, "unknown", UNKNOWN),
        quick(),
    )])
    .await;
    until("the program is ready", || {
        harness.health("unknown") == Health::Healthy
    })
    .await;
    assert_eq!(harness.reachable("lamp"), Some(false));
    assert_eq!(harness.reachable("far"), Some(false));
    assert_eq!(
        harness.value("far", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    // The mock adapter's light is switched; the program hears nothing of it.
    harness.other_is_unharmed().await;
    assert!(notes(&scratch, "unknown").is_empty());

    assert_eq!(harness.switch("far", true).await, Status::Success);
    until("the lamp has a state and both are reachable", || {
        harness.reachable("lamp") == Some(true) && harness.reachable("far") == Some(true)
    })
    .await;
    assert_eq!(
        harness.value("lamp", Attribute::OnOff),
        Some(Value::Bool(true))
    );

    assert_eq!(harness.switch("far", false).await, Status::Success);
    until("the lamp is out of reach again", || {
        harness.reachable("lamp") == Some(false)
    })
    .await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "unknown").unwrap()).await;
}

/// A program with two lights in its first run and one in its second, which replaces that
/// one, removes it and forgets it as it is told.
const COMES_AND_GOES: &str = r#"
hello()
lamp("kept")
if RUN == 1:
    lamp("dropped")
send({"type": "ready"})
def on_command(message):
    if RUN == 1:
        os._exit(1)
    if message["command"] == "set-on-off" and message["on"]:
        send({"type": "device", "key": "kept", "name": "Kept and dimmed", "kind": "dimmable-light",
              "values": {"on-off": True, "level": 77}})
    elif message["command"] == "set-level":
        send({"type": "remove", "key": "kept"})
        lamp("kept")
    else:
        send({"type": "remove", "key": "kept", "forget": True})
serve(on_command)
"#;

/// Devices change while a program runs and between its runs: one that the next run does not
/// announce leaves the node when that run is ready, one that is announced again is replaced
/// on its endpoint, one that is removed leaves and comes back, one that is forgotten is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn devices_come_change_and_go() {
    let scratch = Scratch::new("devices");
    let harness = Harness::start(vec![(
        "devices",
        program(&scratch, "devices", COMES_AND_GOES),
        quick(),
    )])
    .await;
    harness.until_served("devices", "kept").await;
    assert_eq!(harness.reachable("dropped"), Some(true));
    let kept = harness.endpoint("kept");

    // The first run dies; the second announces `kept` alone.
    assert_eq!(harness.switch("kept", true).await, Status::Success);
    until(
        "the second run is ready and `dropped` has left the node",
        || {
            runs(&scratch, "devices") == 2
                && harness.health("devices") == Health::Healthy
                && harness.reachable("kept") == Some(true)
                && !harness.has("dropped")
        },
    )
    .await;
    assert_eq!(harness.endpoint("kept"), kept);

    // Announced again with another kind: replaced, on the same endpoint.
    assert_eq!(harness.switch("kept", true).await, Status::Success);
    until("`kept` is a dimmable light", || {
        harness.has("kept") && harness.value("kept", Attribute::CurrentLevel) == Some(Value::U8(77))
    })
    .await;
    assert_eq!(harness.endpoint("kept"), kept);

    // Removed and announced again: back on its endpoint, as a plain light.
    let level = matter_rs_engine::ClusterId::new(0x0008);
    let response = harness
        .fake
        .invoke(
            kept,
            level,
            matter_rs_engine::CommandId::new(0x00),
            Value::Struct(vec![
                (0, Value::U8(10)),
                (1, Value::Null),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(response.status, Status::Success);
    until("`kept` is a plain light again", || {
        harness.has("kept")
            && harness.value("kept", Attribute::CurrentLevel).is_none()
            && harness.value("kept", Attribute::OnOff) == Some(Value::Bool(false))
    })
    .await;
    assert_eq!(harness.endpoint("kept"), kept);

    // Forgotten: gone, and the key is free for anybody.
    assert_eq!(harness.switch("kept", false).await, Status::Success);
    until("`kept` is forgotten", || !harness.has("kept")).await;
    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "devices").unwrap()).await;
}

/// A button, sensors and a thermostat: everything that is not a light, with the values that
/// can be negative.
const KINDS: &str = r#"
hello()
send({"type": "device", "key": "button", "name": "Button", "kind": "generic-switch",
      "features": ["switch-release"],
      "values": {"number-of-positions": 2, "current-position": 0}})
send({"type": "device", "key": "weather", "name": "Weather", "layout": "split", "parts": [
    {"kind": "temperature-sensor", "name": "Outside", "values": {
        "temperature": -1250, "temperature-min": -4000, "temperature-max": 8500}},
    {"kind": "pressure-sensor", "label": "Air", "values": {
        "pressure": 10132, "pressure-min": -100, "pressure-max": 11000}},
    {"kind": "humidity-sensor", "values": {"humidity": None}},
]})
send({"type": "device", "key": "heating", "name": "Heating", "kind": "thermostat",
      "features": ["heating", "cooling", "auto-mode", "system-mode-off", "system-mode-heat",
                   "system-mode-cool"],
      "values": {"local-temperature": -50, "heating-setpoint": 2000, "cooling-setpoint": 2600,
                 "heating-setpoint-min": -500, "heating-setpoint-max": 3000,
                 "cooling-setpoint-min": 1600, "cooling-setpoint-max": 3200,
                 "dead-band": 25, "system-mode": 4}})
send({"type": "ready"})
send({"type": "event", "key": "button", "event": "initial-press", "position": 1})
send({"type": "event", "key": "button", "event": "short-release", "previous_position": 1})
send({"type": "values", "key": "weather", "part": 0, "values": {"temperature": -1300}})
send({"type": "values", "key": "weather", "part": 2, "values": {"humidity": 5550}})
send({"type": "values", "key": "heating", "values": {"local-temperature": None}})
serve()
"#;

/// The kinds, features, events and signed values of the contract are those of the bridge.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_sort_of_device_and_value_is_taken() {
    let scratch = Scratch::new("kinds");
    let harness = Harness::start(vec![("kinds", program(&scratch, "kinds", KINDS), quick())]).await;
    harness.until_served("kinds", "heating").await;
    let read = |key: &str, part: u16, attribute: Attribute| {
        let (cluster, id) = attribute.path();
        harness
            .fake
            .read(harness.endpoint_of(key, part), cluster, id)
    };
    until("the last value has arrived", || {
        read("heating", 0, Attribute::LocalTemperature) == Some(Value::Null)
    })
    .await;
    assert!(
        notes(&scratch, "kinds").is_empty(),
        "nothing was refused: {:?}",
        notes(&scratch, "kinds")
    );
    assert_eq!(
        read("weather", 0, Attribute::Temperature),
        Some(Value::I16(-1300))
    );
    assert_eq!(
        read("weather", 0, Attribute::TemperatureMin),
        Some(Value::I16(-4000))
    );
    assert_eq!(
        read("weather", 0, Attribute::TemperatureMax),
        Some(Value::I16(8500))
    );
    assert_eq!(
        read("weather", 1, Attribute::Pressure),
        Some(Value::I16(10132))
    );
    assert_eq!(
        read("weather", 1, Attribute::PressureMin),
        Some(Value::I16(-100))
    );
    assert_eq!(
        read("weather", 2, Attribute::Humidity),
        Some(Value::U16(5550))
    );
    for (attribute, value) in [
        (Attribute::OccupiedHeatingSetpoint, Value::I16(2000)),
        (Attribute::OccupiedCoolingSetpoint, Value::I16(2600)),
        (Attribute::AbsMinHeatSetpointLimit, Value::I16(-500)),
        (Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000)),
        (Attribute::AbsMinCoolSetpointLimit, Value::I16(1600)),
        (Attribute::AbsMaxCoolSetpointLimit, Value::I16(3200)),
        (Attribute::MinSetpointDeadBand, Value::I8(25)),
        (Attribute::SystemMode, Value::U8(4)),
    ] {
        assert_eq!(read("heating", 0, attribute), Some(value), "{attribute:?}");
    }
    // The two presses of the button, in order, on its endpoint.
    let button = harness.endpoint("button");
    let presses: Vec<_> = harness
        .fake
        .event_log()
        .into_iter()
        .filter(|event| event.endpoint == button)
        .collect();
    assert_eq!(presses.len(), 2, "{presses:?}");
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "kinds").unwrap()).await;
}

/// A program that ignores the request to stop and the end of its input, and has started a
/// process of its own that does the same.
const STAYS: &str = r#"
import signal
import subprocess
child = subprocess.Popen([sys.executable, "-c", "import time\nwhile True: time.sleep(3600)"])
put("child", str(child.pid))
hello()
lamp()
send({"type": "ready"})
sleep_forever()
"#;

/// A program that does not stop when asked is ended after the time it has for it, together
/// with what it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_stop_is_ended_with_everything_it_started() {
    let scratch = Scratch::new("stays");
    let limits = Limits {
        stop_timeout: Duration::from_millis(300),
        // It answers no ping either; that is not what this test is about.
        ping_interval: Duration::from_secs(3600),
        ..quick()
    };
    let harness = Harness::start(vec![("stays", program(&scratch, "stays", STAYS), limits)]).await;
    harness.until_served("stays", "lamp").await;
    let program = pid(&scratch, "stays").unwrap();
    let child: u32 = file(&scratch, "stays", "child").unwrap().parse().unwrap();
    assert!(exists(program) && exists(child));
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
    gone(child).await;
}

/// The same program when the supervisor does not wait for the adapter to stop it: the task of
/// the adapter is dropped, and the program goes with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_goes_with_an_adapter_that_is_dropped() {
    let scratch = Scratch::new("dropped");
    let limits = Limits {
        stop_timeout: Duration::from_secs(3600),
        ping_interval: Duration::from_secs(3600),
        ..quick()
    };
    let options = SupervisorOptions {
        stop_timeout: Duration::from_millis(100),
        ..quick_restarts()
    };
    let harness = Harness::start_with(
        options,
        Options::default().response_timeout,
        vec![("stays", program(&scratch, "stays", STAYS), limits)],
    )
    .await;
    harness.until_served("stays", "lamp").await;
    let program = pid(&scratch, "stays").unwrap();
    let child: u32 = file(&scratch, "stays", "child").unwrap().parse().unwrap();
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(program).await;
    gone(child).await;
}

/// A program that stops reading its input.
const DEAF: &str = r#"
hello()
lamp()
send({"type": "ready"})
if RUN == 1:
    sleep_forever()
serve()
"#;

/// A program that does not read what it is sent is ended once a line has waited too long;
/// until then its commands pile up in a queue with an end, not in the service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_read_is_ended() {
    let scratch = Scratch::new("deaf");
    let limits = Limits {
        write_timeout: Duration::from_millis(300),
        // No ping: the commands alone must find it.
        ping_interval: Duration::from_secs(3600),
        outbound_queue: 16,
        ..quick()
    };
    let harness = Harness::start(vec![("deaf", program(&scratch, "deaf", DEAF), limits)]).await;
    harness.until_served("deaf", "lamp").await;
    let endpoint = harness.endpoint("lamp");
    let first = pid(&scratch, "deaf").unwrap();
    // More than the pipe to the program holds.
    let mut on = false;
    let mut sent = 0;
    while harness.reachable_changes(endpoint).is_empty() {
        on = !on;
        assert_eq!(harness.switch("lamp", on).await, Status::Success);
        sent += 1;
        assert!(sent < 1_000_000, "the program was never found deaf");
    }
    until("the program runs a second time and serves its lamp", || {
        runs(&scratch, "deaf") == 2 && harness.reachable("lamp") == Some(true)
    })
    .await;
    gone(first).await;
    harness.other_is_unharmed().await;
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "deaf").unwrap()).await;
}

/// A program that writes down the environment and the open files it was started with.
const LOOKS_AROUND: &str = r#"
with open("/proc/self/environ", "rb") as environ:
    names = sorted(entry.split(b"=", 1)[0].decode() for entry in environ.read().split(b"\0") if entry)
put("environment", json.dumps(names))
put("token", os.environ.get("TOKEN", ""))
put("cwd", os.getcwd())
put("arguments", json.dumps(sys.argv[2:]))
hello()
lamp()
send({"type": "ready"})
serve()
"#;

/// The program is started with the variables of its configuration and no others, in the
/// directory and with the arguments of its configuration, each argument as it is written.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_program_gets_the_environment_of_its_configuration_alone() {
    let scratch = Scratch::new("environment");
    // What the test itself has in its environment must not arrive.
    assert!(std::env::var_os("PATH").is_some());
    let mut config = program(&scratch, "looks", LOOKS_AROUND);
    config.env.insert(
        "TOKEN".into(),
        SecretValue::Plain(Secret::new("hunter2 $HOME `id`".into())),
    );
    config.env.insert(
        "EMPTY".into(),
        SecretValue::Plain(Secret::new(String::new())),
    );
    config.cwd = Some(scratch.dir.clone());
    for argument in ["$HOME", "a b", "; touch injected", "*", ""] {
        config.args.push(argument.into());
    }
    let harness = Harness::start(vec![("looks", config, quick())]).await;
    harness.until_served("looks", "lamp").await;
    let names: Vec<String> =
        serde_json::from_str(&file(&scratch, "looks", "environment").unwrap()).unwrap();
    assert_eq!(names, ["EMPTY", "TOKEN"]);
    // No shell saw the value or the arguments.
    assert_eq!(
        file(&scratch, "looks", "token").as_deref(),
        Some("hunter2 $HOME `id`")
    );
    let arguments: Vec<String> =
        serde_json::from_str(&file(&scratch, "looks", "arguments").unwrap()).unwrap();
    assert_eq!(arguments, ["$HOME", "a b", "; touch injected", "*", ""]);
    assert_eq!(
        fs::canonicalize(file(&scratch, "looks", "cwd").unwrap()).unwrap(),
        fs::canonicalize(&scratch.dir).unwrap()
    );
    assert!(!scratch.dir.join("injected").exists());
    harness.stop().await;
    scratch.until_no_process_is_left().await;
    gone(pid(&scratch, "looks").unwrap()).await;
}
