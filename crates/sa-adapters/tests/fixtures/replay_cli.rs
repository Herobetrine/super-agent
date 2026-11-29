//! Stdio peer used by the replay integration tests. It never runs tools.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    net::TcpStream,
    process::ExitCode,
};

fn subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|actual| subset(value, actual))),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len() && expected.iter().zip(actual).all(|(e, a)| subset(e, a))
        }
        _ => expected == actual,
    }
}

fn read_frame(input: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    ensure!(input.read_line(&mut line)? != 0, "received EOF");
    serde_json::from_str(&line).with_context(|| format!("received invalid JSON {line:?}"))
}

fn send(output: &mut impl Write, frame: &Value) -> Result<()> {
    writeln!(output, "{frame}")?;
    output.flush()?;
    Ok(())
}

// Adapter::run also performs local CLI discovery. These replies serve only those
// invocations and never run against the turn transcript.
fn probe(
    args: &[String],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<&'static str>> {
    let kind = if args == ["--version"] {
        writeln!(output, "codex-cli {}", env::var("SA_REPLAY_CODEX_VERSION").unwrap_or_else(|_| "0.172.0".into()))?;
        "codex-version"
    } else if args == ["debug", "models"] {
        send(output, &json!({"models":[
            {"slug":"codex-fixture","service_tiers":[{"id":"priority"}]},
            {"slug":"codex-plain"}
        ]}))?;
        "codex-models"
    } else if args.last().is_some_and(|arg| arg == "models")
        && args.first().is_some_and(|arg| arg == "--settings")
    {
        writeln!(output, "gemini-fixture\tFixture Gemini")?;
        output.flush()?;
        "agy-models"
    } else if args.windows(2).any(|pair| pair == ["-p", "/effort"]) {
        send(output, &json!({"command":{"data":{"adjustable":true,"available":["low","high"],"current":"low"}}}))?;
        "agy-effort"
    } else if args.ends_with(&["auth".into(), "status".into()]) {
        send(output, &json!({"loggedIn":true,"apiProvider":"firstParty"}))?;
        "claude-auth"
    } else if args.iter().any(|arg| arg == "--no-session-persistence") {
        let frame = read_frame(input)?;
        let expected = json!({"type":"control_request","request_id":"catalog","request":{"subtype":"initialize"}});
        ensure!(
            subset(&expected, &frame),
            "expected {expected}, received {frame}"
        );
        send(
            output,
            &json!({"type":"control_response","response":{"request_id":"catalog","subtype":"success",
                "response":{"models":[
                    {"value":"claude-fixture","displayName":"Fixture Claude","supportedEffortLevels":["high","xhigh"]},
                    {"value":"claude-plain","supportedEffortLevels":["high"]}
                ]}}}),
        )?;
        "claude-initialize"
    } else {
        return Ok(None);
    };
    Ok(Some(kind))
}

fn match_frame(
    input: &mut impl BufRead,
    expected: &Value,
    own_id: Option<&Value>,
) -> Result<Value> {
    let actual = read_frame(input)?;
    ensure!(
        subset(expected, &actual) && own_id.is_none_or(|id| actual.get("id") == Some(id)),
        "received {actual}"
    );
    Ok(actual)
}

fn replay(
    script: &str,
    rpc: bool,
    args: &[String],
    input: &mut impl BufRead,
    output: &mut impl Write,
    receipt: &mut impl Write,
) -> Result<u8> {
    let codex = !rpc && args.iter().any(|arg| arg == "app-server");
    let mut experimental_api = false;
    let mut requests = Vec::new();
    let mut input_uuids = std::collections::HashMap::new();
    let mut peer_id = None;
    let mut next_peer_id = 9000;
    for (index, line) in script.lines().enumerate() {
        let line_number = index + 1;
        let step = serde_json::from_str::<Value>(line)
            .with_context(|| format!("invalid transcript JSON on line {line_number}"))?;
        let fields = step.as_object().context("step must be an object")?;
        let to = fields.get("to");
        let mut actions = fields.iter().filter(|(key, _)| *key != "to");
        let (action, value) = actions.next().context("step has no action")?;
        ensure!(
            actions.next().is_none(),
            "line {line_number} must have one action"
        );
        ensure!(
            to.is_none() || matches!(action.as_str(), "respond" | "respond_error"),
            "line {line_number}: to is only valid for a response"
        );
        let mut execute = || -> Result<Option<u8>> {
            match action.as_str() {
                "expect" => {
                    let mut expected = value.clone();
                    let absent = expected.as_object_mut().and_then(|fields| fields.shift_remove("absent"));
                    let notification = expected
                        .as_object_mut()
                        .and_then(|fields| fields.shift_remove("notification"))
                        .is_some_and(|flag| flag == true);
                    let actual =
                        match_frame(input, expected.get("record").unwrap_or(&expected), None)?;
                    if let Some(name) = expected["capture_uuid"].as_str() {
                        let id = actual["uuid"].as_str().context("missing input UUID")?;
                        uuid::Uuid::parse_str(id).context("invalid input UUID")?;
                        input_uuids.insert(name.to_owned(), actual["uuid"].clone());
                    }
                    ensure!(
                        !notification || actual.get("id").is_none(),
                        "expected notification without id, received {actual}"
                    );
                    if let Some(absent) = absent {
                        let pointers = match &absent {
                            Value::Array(pointers) => pointers.as_slice(),
                            pointer => std::slice::from_ref(pointer),
                        };
                        for pointer in pointers {
                            let pointer =
                                pointer.as_str().context("absent requires a JSON pointer")?;
                            ensure!(
                                actual.pointer(pointer).is_none(),
                                "expected {pointer} to be absent, received {actual}"
                            );
                        }
                    }
                    writeln!(receipt, "{line_number}")?;
                    if let Some(id) = actual.get("id").filter(|id| !id.is_null()) {
                        let method = actual["method"].as_str();
                        if codex {
                            match method {
                                Some("initialize") => {
                                    experimental_api =
                                        actual["params"]["capabilities"]["experimentalApi"] == true;
                                }
                                Some("thread/start" | "thread/resume" | "turn/start")
                                    if !experimental_api
                                        && actual["params"]["approvalPolicy"]
                                            .get("granular")
                                            .is_some() =>
                                {
                                    send(output, &json!({"id":id,"error":{
                                        "code":-32600,
                                        "message":"askForApproval.granular requires experimentalApi capability"
                                    }}))?;
                                    return Ok(Some(0));
                                }
                                _ => {}
                            }
                        }
                        requests.push((method.map(str::to_owned), id.clone()));
                    }
                }
                "expect_args" => {
                    let pair: [String; 2] = serde_json::from_value(value["pair"].clone())?;
                    let present = value["present"].as_bool().context("missing argument expectation")?;
                    ensure!(args.windows(2).any(|args| args == pair.as_slice()) == present,
                        "unexpected presence of argument pair {pair:?}");
                    writeln!(receipt, "{line_number}")?;
                }
                "respond" | "respond_error" => {
                    let method = to
                        .map(|value| value.as_str().context("to must name a method"))
                        .transpose()?;
                    let index = requests
                        .iter()
                        .rposition(|(captured, _)| {
                            method.is_none() || captured.as_deref() == method
                        })
                        .with_context(|| match method {
                            Some(method) => format!("no pending request for {method}"),
                            None => "no preceding request id".into(),
                        })?;
                    let (_, id) = requests.remove(index);
                    let key = if action == "respond" {
                        "result"
                    } else {
                        "error"
                    };
                    let mut frame = json!({"id":id});
                    frame[key] = value.clone();
                    if rpc {
                        frame["jsonrpc"] = json!("2.0");
                    }
                    send(output, &frame)?;
                }
                "emit" => {
                    let mut frame = value.clone();
                    let resolve = |id: &mut Value| -> Result<()> {
                        if let Some(name) = id.as_str().and_then(|s| s.strip_prefix('$')) {
                            *id = input_uuids.get(name).context("unknown captured input UUID")?.clone();
                        }
                        Ok(())
                    };
                    if let Some(id) = frame.get_mut("user_message_uuid") {
                        resolve(id)?;
                    }
                    if let Some(ids) = frame.get_mut("user_message_uuids").and_then(Value::as_array_mut) {
                        for id in ids {
                            resolve(id)?;
                        }
                    }
                    send(output, &frame)?;
                }
                "request" => {
                    ensure!(
                        peer_id.is_none(),
                        "previous peer request has no expected response"
                    );
                    let mut frame = value.clone();
                    ensure!(
                        frame["method"].is_string(),
                        "request method must be a string"
                    );
                    let id = json!(next_peer_id);
                    next_peer_id += 1;
                    frame["id"] = id.clone();
                    peer_id = Some(id);
                    if rpc {
                        frame["jsonrpc"] = json!("2.0");
                    }
                    send(output, &frame)?;
                }
                "expect_response" => {
                    let id = peer_id.take().context("no preceding peer request")?;
                    match_frame(input, value, Some(&id))?;
                    writeln!(receipt, "{line_number}")?;
                }
                "emit_raw" => {
                    output.write_all(value.as_str().context("raw text required")?.as_bytes())?;
                    output.flush()?;
                }
                "stderr" => eprintln!("{}", value.as_str().context("stderr text required")?),
                "wait_for_close" => {
                    ensure!(value == true, "wait_for_close requires true");
                    let mut extra = String::new();
                    ensure!(
                        input.read_line(&mut extra)? == 0,
                        "received extra output {extra:?}"
                    );
                }
                "exit" => {
                    let code = value.as_u64().and_then(|code| u8::try_from(code).ok());
                    return Ok(Some(code.context("invalid exit code")?));
                }
                _ => bail!("unknown action {action}"),
            }
            Ok(None)
        };
        if let Some(code) =
            execute().with_context(|| format!("line {line_number}: expected {step}"))?
        {
            return Ok(code);
        }
    }
    Ok(0)
}

fn open_receipt() -> Result<fs::File> {
    let path = env::var_os("SA_REPLAY_RECEIPT").context("missing receipt path")?;
    Ok(OpenOptions::new().create(true).append(true).open(path)?)
}

fn run() -> Result<u8> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    if let Some(kind) = probe(&args, &mut input, &mut output)? {
        writeln!(open_receipt()?, "probe:{kind}")?;
        return Ok(0);
    }
    let rpc = args.first().is_some_and(|arg| arg == "acp");
    if !rpc && !args.iter().any(|arg| arg == "app-server") {
        for flag in ["--input-format", "--output-format"] {
            ensure!(
                args.windows(2)
                    .any(|pair| pair[0] == flag && pair[1] == "stream-json"),
                "expected {flag} stream-json, received arguments {args:?}"
            );
        }
        ensure!(
            args.iter().any(|arg| arg == "--include-partial-messages"),
            "expected --include-partial-messages, received arguments {args:?}"
        );
    }
    let script =
        fs::read_to_string(env::var_os("SA_REPLAY_SCRIPT").context("missing script path")?)?;
    let mut receipt = open_receipt()?;
    // For cancellation, keep this socket open for the lifetime of the peer.
    let _lifetime = env::var("SA_REPLAY_LIFETIME")
        .ok()
        .map(TcpStream::connect)
        .transpose()?;
    replay(&script, rpc, &args, &mut input, &mut output, &mut receipt)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let diagnostic = format!("replay mismatch: {error:#}");
            if let Ok(mut receipt) = open_receipt() {
                let _ = writeln!(receipt, "{diagnostic}");
            }
            eprintln!("{diagnostic}");
            ExitCode::from(97)
        }
    }
}
