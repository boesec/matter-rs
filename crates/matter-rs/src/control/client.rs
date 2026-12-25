//! `matter-rs nodes ...`: the command line of the running controller (Unix).
//!
//! The command connects to the control socket in the state directory of the running
//! service, sends one request and prints the answer: as text for people, or with `--json`
//! as the answer's JSON for scripts. A commissioning shows its steps as they happen; Ctrl-C
//! cancels it and the command waits for the service to say that the device is free again.
//!
//! The pairing code is never a command-line argument, where every user of the machine could
//! read it in the process list: it is read from a prompt without echo, from standard input
//! or from a file.

use matter_rs_engine::Secret;
use serde_json::Value;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::lines::{Line, Lines};
use super::protocol::{
    ErrorCode, Failure, MAX_CODE_LEN, MAX_LINE, Reply, Request, check_code, parse_reply,
    request_line,
};
use super::socket::{SOCKET_NAME, path_in};
use crate::commissioning::cli::configured_state_dir;
use crate::{EXIT_FAILURE, fail};

/// The exit code after Ctrl-C at the prompt, as shells report an interrupted command.
const EXIT_INTERRUPTED: u8 = 130;

/// What the command line asks for.
#[derive(Debug)]
pub(crate) enum Action {
    /// A request whose answer is printed.
    Ask(Request),
    /// A commissioning; the pairing code is still to be read.
    Commission {
        /// The file with the pairing code; `-` is standard input.
        code_file: Option<PathBuf>,
        /// The label the node gets.
        label: Option<String>,
    },
}

/// Runs the command; the exit code is 0 when the service did what was asked and 1
/// otherwise.
pub(crate) fn run(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    action: Action,
    json: bool,
) -> ExitCode {
    let state_dir = match state_dir.map_or_else(|| configured_state_dir(config), Ok) {
        Ok(state_dir) => state_dir,
        Err(message) => return fail(&message),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("cannot start the runtime: {error}")),
    };
    let result = runtime.block_on(async {
        let request = match action {
            Action::Ask(request) => request,
            Action::Commission { code_file, label } => Request::Commission {
                code: pairing_code(code_file.as_deref()).await?,
                label,
            },
        };
        let mut connection = Connection::open(&state_dir).await?;
        let answer = connection.ask(&request, json).await;
        Ok::<_, String>((request, answer))
    });
    // A thread that still reads the terminal must not keep the process.
    runtime.shutdown_background();
    match result {
        Err(message) => fail(&message),
        Ok((request, Ok(answer))) => {
            if json {
                println!("{answer}");
            } else {
                print!("{}", render(&request, &answer));
            }
            ExitCode::SUCCESS
        }
        Ok((_, Err(failure))) => {
            if json {
                println!("{}", serde_json::json!({ "error": failure.to_json() }));
            }
            eprintln!("error: {}", explain(&failure));
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

/// A failure for people: the message, and for a rejected attestation or a failed step what
/// to look at.
fn explain(failure: &Failure) -> String {
    let mut text = failure.message.clone();
    match failure.code {
        ErrorCode::AttestationRejected => text.push_str(
            "\nThe device was not commissioned and is still commissionable. A finding is \
             accepted with `controller.attestation.accept` in the configuration, which is \
             meant for development devices; `matter-rs nodes status` shows the trust roots in \
             use",
        ),
        ErrorCode::CommissioningFailed | ErrorCode::Cancelled | ErrorCode::Timeout => {
            text.push_str("\nThe device was not commissioned and is still commissionable");
        }
        _ => {}
    }
    text
}

/// Reads the pairing code: from the file, from standard input when that is no terminal, and
/// from a prompt without echo otherwise.
async fn pairing_code(file: Option<&Path>) -> Result<Secret<String>, String> {
    let text = match file {
        Some(path) if path != Path::new("-") => read_limited(
            std::fs::File::open(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        Some(_) => read_limited(io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None if !io::stdin().is_terminal() => read_limited(io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None => prompt().await?,
    };
    // The first line: a file written with an editor ends with a line feed.
    let code = text.lines().next().unwrap_or("").trim();
    if code.is_empty() {
        return Err(String::from("the pairing code is empty"));
    }
    check_code(code).map_err(|failure| failure.message)?;
    Ok(Secret::new(String::from(code)))
}

/// Reads a source that holds a pairing code and little else.
fn read_limited(source: impl io::Read) -> io::Result<String> {
    let mut text = String::new();
    source
        .take(4 * MAX_CODE_LEN as u64)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// Asks for the pairing code on the terminal with the echo switched off, and switches it
/// back on however the prompt ends.
async fn prompt() -> Result<String, String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};

    let stdin = io::stdin();
    let saved = tcgetattr(&stdin).map_err(|error| format!("cannot read the terminal: {error}"))?;
    let mut silent = saved.clone();
    silent.local_modes.remove(LocalModes::ECHO);
    silent.local_modes.insert(LocalModes::ECHONL);
    tcsetattr(&stdin, OptionalActions::Flush, &silent)
        .map_err(|error| format!("cannot switch the terminal's echo off: {error}"))?;
    eprint!("Pairing code (manual code or QR text, not shown): ");
    let _ = io::stderr().flush();
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map(|_| line)
    });
    let line = tokio::select! {
        line = read => line,
        _ = tokio::signal::ctrl_c() => {
            let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
            eprintln!();
            std::process::exit(i32::from(EXIT_INTERRUPTED));
        }
    };
    let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
    match line {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(error)) => Err(format!("cannot read the terminal: {error}")),
        Err(error) => Err(format!("cannot read the terminal: {error}")),
    }
}

/// A connection to the control socket.
struct Connection {
    lines: Lines<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Connection {
    async fn open(state_dir: &Path) -> Result<Self, String> {
        let path = path_in(state_dir);
        let directory = state_dir.display();
        let stream = UnixStream::connect(&path)
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => format!(
                    "no matter-rs controller runs on the state directory {directory}: it has no \
                 {SOCKET_NAME}. Start the service with `mode = \"controller\"`, or name its \
                 state directory with `--state-dir`"
                ),
                io::ErrorKind::ConnectionRefused => format!(
                    "no matter-rs controller runs on the state directory {directory}: nobody \
                 answers on its {SOCKET_NAME}, which a service that was killed left behind"
                ),
                io::ErrorKind::PermissionDenied => format!(
                    "{} is for the user of the service and for root: run the command as one of \
                 them",
                    path.display()
                ),
                _ => format!("cannot connect to {}: {error}", path.display()),
            })?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            lines: Lines::new(reader, MAX_LINE),
            writer,
        })
    }

    async fn send(&mut self, request: &Request) -> Result<(), Failure> {
        // The line holds the pairing code of a commissioning: it goes to the socket and
        // nowhere else.
        let mut line = request_line(request);
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| lost(&error))
    }

    async fn reply(&mut self) -> Result<Reply, Failure> {
        match self.lines.next().await {
            Ok(Line::Text(line)) => parse_reply(&line),
            Ok(Line::TooLong) => Err(Failure::new(
                ErrorCode::Internal,
                "the service sent an answer that is too long",
            )),
            Ok(Line::End) => Err(Failure::new(
                ErrorCode::Stopping,
                "the service closed the connection: it is stopping",
            )),
            Err(error) => Err(lost(&error)),
        }
    }

    /// Sends the request and waits for its answer. The steps of a commissioning are shown
    /// on standard error as they happen, and Ctrl-C cancels it.
    async fn ask(&mut self, request: &Request, json: bool) -> Result<Value, Failure> {
        self.send(request).await?;
        if !matches!(request, Request::Commission { .. }) {
            return match self.reply().await? {
                Reply::Ok(value) => Ok(value),
                Reply::Error(failure) => Err(failure),
                Reply::Event(_) => Err(Failure::new(
                    ErrorCode::Internal,
                    "the service sent a line that is no answer",
                )),
            };
        }
        let mut shown = 0;
        let mut cancelled = false;
        loop {
            let reply = tokio::select! {
                reply = self.reply() => reply?,
                _ = tokio::signal::ctrl_c(), if !cancelled => {
                    cancelled = true;
                    eprintln!("cancelling the commissioning ...");
                    self.send(&Request::Cancel(None)).await?;
                    continue;
                }
            };
            match reply {
                Reply::Ok(value) => return Ok(value),
                Reply::Error(failure) => return Err(failure),
                Reply::Event(event) => {
                    if !json {
                        shown = show_progress(&event, shown);
                    }
                }
            }
        }
    }
}

fn lost(error: &io::Error) -> Failure {
    Failure::new(
        ErrorCode::Stopping,
        format!("the connection to the service was lost: {error}"),
    )
}

/// Prints the steps of a commissioning that were not shown yet; returns how many are shown.
fn show_progress(event: &Value, shown: usize) -> usize {
    let steps = event["steps"].as_array().map_or(&[][..], Vec::as_slice);
    if shown == 0 && steps.is_empty() {
        eprintln!(
            "commissioning {} as node {} ...",
            event["id"], event["node"]
        );
    }
    for step in steps.iter().skip(shown) {
        eprintln!("  {}", step.as_str().unwrap_or("?"));
    }
    steps.len().max(shown)
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::from("-"),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Rows as a table with the columns as wide as their widest cell.
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index > 0 {
                text.push_str("  ");
            }
            text.push_str(cell);
            if index + 1 < cells.len() {
                let pad = widths[index].saturating_sub(cell.chars().count());
                text.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
    out
}

fn findings(list: &Value) -> String {
    let mut out = String::new();
    for finding in list.as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&format!(
            "  attestation finding {} ({}): {}\n",
            text(&finding["kind"]),
            if finding["accepted"] == true {
                "accepted by the configuration"
            } else {
                "not accepted"
            },
            text(&finding["detail"]),
        ));
    }
    out
}

/// The answer to a request as text for people.
fn render(request: &Request, answer: &Value) -> String {
    match request {
        Request::State => render_state(answer),
        Request::Nodes => render_nodes(answer),
        Request::Node(_) => render_node(answer),
        Request::Discover { .. } => render_discovered(answer),
        Request::Commission { .. } | Request::Commissioning(_) | Request::Cancel(_) => {
            let mut out = findings(&answer["findings"]);
            out.push_str(&format!(
                "commissioning {}: {}, node {}\n",
                answer["id"],
                text(&answer["state"]),
                answer["node"]
            ));
            out
        }
        Request::Label { .. } => match &answer["label"] {
            Value::Null => format!("node {}: label cleared\n", answer["node"]),
            label => format!("node {}: label set to {label}\n", answer["node"]),
        },
        Request::Remove { .. } => render_removal(answer),
    }
}

fn render_removal(answer: &Value) -> String {
    let node = &answer["node"];
    if answer["removed"] != true {
        return format!(
            "node {node} is being removed: the device has not answered yet. `matter-rs nodes \
             status` shows how the removal ended\n"
        );
    }
    if answer["fabric"] == "removed" {
        return format!("node {node} removed; the device dropped our fabric\n");
    }
    format!(
        "node {node} removed from the controller. The device could not be told ({}): it may \
         still hold our fabric until it is reset\n",
        text(&answer["reason"])
    )
}

fn render_state(state: &Value) -> String {
    let mut out = format!("controller: {}\n", text(&state["state"]));
    if let Some(reason) = state["reason"].as_str() {
        out.push_str(&format!("reason: {reason}\n"));
    }
    let fabric = &state["fabric"];
    if fabric.is_object() {
        out.push_str(&format!(
            "fabric: {} (compressed {}), own node {}\n",
            text(&fabric["fabric_id"]),
            text(&fabric["compressed_fabric_id"]),
            fabric["node_id"]
        ));
    }
    let nodes = &state["nodes"];
    if nodes.is_object() {
        out.push_str(&format!(
            "nodes: {} of at most {}, {} subscribed\n",
            nodes["count"], state["max_nodes"], nodes["subscribed"]
        ));
    } else {
        out.push_str(&format!("nodes: at most {}\n", state["max_nodes"]));
    }
    let commissioning = &state["commissioning"];
    if commissioning.is_object() {
        out.push_str(&format!(
            "last commissioning: {} {}, node {}\n",
            commissioning["id"],
            text(&commissioning["state"]),
            commissioning["node"]
        ));
    }
    let attestation = &state["attestation"];
    let accepted: Vec<String> = attestation["accept"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(text)
        .collect();
    out.push_str(&format!(
        "attestation: accepts {}\n",
        if accepted.is_empty() {
            String::from("no finding")
        } else {
            accepted.join(", ")
        }
    ));
    let trust = &attestation["trust"];
    if trust.is_object() {
        let ledgers: Vec<String> = trust["ledgers"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        out.push_str(&format!(
            "trust roots: {}; ledgers: {}\n",
            trust["roots"],
            if ledgers.is_empty() {
                String::from("none")
            } else {
                ledgers.join(", ")
            }
        ));
        if let Some(message) = trust["last_error"]["message"].as_str() {
            out.push_str(&format!("ledger: last fetch failed: {message}\n"));
        }
    }
    if let Some(message) = state["storage"]["last_error"]["message"].as_str() {
        out.push_str(&format!("storage: last write failed: {message}\n"));
    }
    for record in state["storage"]["unreadable_records"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
    {
        out.push_str(&format!(
            "storage: record {} of node {} cannot be read: {}\n",
            text(&record["record"]),
            record["node"],
            text(&record["problem"])
        ));
    }
    for removal in state["removals"].as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&render_removal(removal));
    }
    out
}

fn render_nodes(answer: &Value) -> String {
    let nodes = answer["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    if nodes.is_empty() {
        return String::from("no nodes; `matter-rs nodes commission` adds a device\n");
    }
    let rows: Vec<Vec<String>> = nodes
        .iter()
        .map(|node| {
            vec![
                text(&node["node"]),
                text(&node["state"]),
                text(&node["freshness"]),
                text(&node["endpoints"]),
                text(&node["attributes"]),
                text(&node["label"]),
            ]
        })
        .collect();
    table(
        &[
            "NODE",
            "STATE",
            "VALUES",
            "ENDPOINTS",
            "ATTRIBUTES",
            "LABEL",
        ],
        &rows,
    )
}

fn render_discovered(answer: &Value) -> String {
    let devices = answer["devices"].as_array().map_or(&[][..], Vec::as_slice);
    if devices.is_empty() {
        return format!(
            "no commissionable device answered within {} seconds\n",
            answer["window_s"]
        );
    }
    let rows: Vec<Vec<String>> = devices
        .iter()
        .map(|device| {
            let addresses: Vec<String> = device["addresses"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .map(text)
                .collect();
            vec![
                text(&device["discriminator"]),
                text(&device["vendor_id"]),
                text(&device["product_id"]),
                text(&device["window"]),
                text(&device["device_name"]),
                addresses.join(","),
            ]
        })
        .collect();
    table(
        &[
            "DISCRIMINATOR",
            "VENDOR",
            "PRODUCT",
            "WINDOW",
            "NAME",
            "ADDRESSES",
        ],
        &rows,
    )
}

fn render_node(node: &Value) -> String {
    let mut out = format!(
        "node {}: {}, values {}\n",
        node["node"],
        text(&node["state"]),
        text(&node["freshness"])
    );
    if let Some(label) = node["label"].as_str() {
        out.push_str(&format!("label: {label}\n"));
    }
    let attributes = |out: &mut String, list: &Value| {
        for attribute in list.as_array().map_or(&[][..], Vec::as_slice) {
            match attribute.get("value") {
                Some(value) => out.push_str(&format!(
                    "    attribute {}: {value}\n",
                    attribute["attribute"]
                )),
                None => out.push_str(&format!(
                    "    attribute {}: (not reported)\n",
                    attribute["attribute"]
                )),
            }
        }
    };
    for endpoint in node["endpoints"].as_array().map_or(&[][..], Vec::as_slice) {
        let kinds: Vec<String> = endpoint["device_types"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|kind| text(&kind["id"]))
            .collect();
        out.push_str(&format!(
            "endpoint {} (device types: {})\n",
            endpoint["endpoint"],
            if kinds.is_empty() {
                String::from("none")
            } else {
                kinds.join(", ")
            }
        ));
        for cluster in endpoint["clusters"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
        {
            out.push_str(&format!("  cluster {}\n", cluster["cluster"]));
            attributes(&mut out, &cluster["attributes"]);
        }
    }
    for group in node["unplaced"].as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&format!(
            "endpoint {} cluster {} (not in the structure yet)\n",
            group["endpoint"], group["cluster"]
        ));
        attributes(&mut out, &group["attributes"]);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::{explain, read_limited, render, table};
    use crate::control::protocol::{ErrorCode, Failure, Request};

    #[test]
    fn a_table_is_as_wide_as_its_cells() {
        assert_eq!(
            table(
                &["NODE", "LABEL"],
                &[
                    vec![String::from("2"), String::from("lamp")],
                    vec![String::from("1234"), String::from("-")],
                    vec![String::from("12345"), String::from("x")],
                ]
            ),
            "NODE   LABEL\n2      lamp\n1234   -\n12345  x\n"
        );
    }

    #[test]
    fn the_list_names_every_node() {
        let answer = json!({"nodes": [
            {"node": 2, "label": "lamp", "state": "subscribed", "freshness": "current",
             "endpoints": 2, "attributes": 40},
            {"node": 3, "label": null, "state": "unreachable", "freshness": "last-known",
             "endpoints": 1, "attributes": 7},
        ], "max_nodes": 128});
        assert_eq!(
            render(&Request::Nodes, &answer),
            "NODE  STATE        VALUES      ENDPOINTS  ATTRIBUTES  LABEL\n\
             2     subscribed   current     2          40          lamp\n\
             3     unreachable  last-known  1          7           -\n"
        );
        assert!(render(&Request::Nodes, &json!({"nodes": []})).starts_with("no nodes"));
    }

    #[test]
    fn a_node_shows_its_values() {
        let answer = json!({
            "node": 2, "label": "lamp", "state": "subscribed", "freshness": "current",
            "endpoints": [{
                "endpoint": 1, "device_types": [{"id": 256, "revision": 1}],
                "clusters": [{"cluster": 6, "attributes": [
                    {"attribute": 0, "value": true, "data_version": 9},
                    {"attribute": 16384},
                ]}],
            }],
        });
        assert_eq!(
            render(&Request::Node(2), &answer),
            "node 2: subscribed, values current\n\
             label: lamp\n\
             endpoint 1 (device types: 256)\n  cluster 6\n    attribute 0: true\n    \
             attribute 16384: (not reported)\n"
        );
    }

    #[test]
    fn a_removal_says_when_the_fabric_may_remain() {
        let request = Request::Remove {
            node: 2,
            wait: Duration::ZERO,
        };
        assert_eq!(
            render(
                &request,
                &json!({"node": 2, "removed": true, "fabric": "removed"})
            ),
            "node 2 removed; the device dropped our fabric\n"
        );
        let remains = render(
            &request,
            &json!({"node": 2, "removed": true, "fabric": "may-remain",
                    "reason": "node 2 cannot be reached"}),
        );
        assert!(
            remains.contains("may still hold our fabric until it is reset"),
            "{remains}"
        );
        assert!(remains.contains("node 2 cannot be reached"), "{remains}");
        let pending = render(
            &request,
            &json!({"node": 2, "removed": false, "state": "removing"}),
        );
        assert!(pending.contains("is being removed"), "{pending}");
    }

    #[test]
    fn a_commissioning_names_its_findings() {
        let answer = json!({
            "id": 1, "state": "succeeded", "node": 2,
            "findings": [{"kind": "unknown-root", "detail": "no such root", "accepted": true}],
        });
        let text = render(&Request::Commissioning(1), &answer);
        assert!(text.contains("unknown-root (accepted by the configuration): no such root"));
        assert!(
            text.ends_with("commissioning 1: succeeded, node 2\n"),
            "{text}"
        );
        let rejected = explain(&Failure::new(
            ErrorCode::AttestationRejected,
            "the attestation of the device was rejected: unknown-root",
        ));
        assert!(rejected.contains("unknown-root"));
        assert!(rejected.contains("still commissionable"));
    }

    #[test]
    fn the_state_says_why_a_controller_is_off() {
        let text = render(
            &Request::State,
            &json!({
                "state": "failed", "reason": "the node registry cannot be loaded",
                "fabric": null, "max_nodes": 128, "nodes": null, "commissioning": null,
                "attestation": {"accept": [], "trust": {"roots": 0, "ledgers": ["mainnet"],
                    "last_error": {"time": 1, "message": "ledger mainnet: no route"}}},
                "storage": {"last_error": null, "unreadable_records": []},
                "removals": [],
            }),
        );
        assert!(
            text.starts_with("controller: failed\nreason: the node registry cannot be loaded\n")
        );
        assert!(text.contains("attestation: accepts no finding\n"));
        assert!(
            text.contains("ledger: last fetch failed: ledger mainnet: no route\n"),
            "{text}"
        );
    }

    #[test]
    fn a_source_of_a_code_is_read_up_to_a_limit() {
        let long = vec![b'1'; 100_000];
        assert_eq!(read_limited(&long[..]).expect("read").len(), 1024);
        assert_eq!(
            read_limited(&b"34970112332\n"[..]).expect("read"),
            "34970112332\n"
        );
    }
}
