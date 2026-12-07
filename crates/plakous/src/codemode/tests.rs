#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "engine regressions"
)]

use std::fmt::Write as _;

use serde_json::{Value, json};

use super::*;

fn settings(limits: Limits) -> Settings {
    Settings {
        limits,
        clock: Some(Arc::new(|| 1_700_000_000_000.0)),
        random_seed: 7,
    }
}

fn js_tools() -> Vec<JavaScriptTool> {
    ["add", "echo"]
        .into_iter()
        .map(|name| JavaScriptTool {
            name: name.into(),
            tool: format!("tool_{name}"),
            kind: JavaScriptToolKind::Function,
            description: format!("{name} tool"),
            input_schema: json!({"type": "object"}),
        })
        .collect()
}

fn js(source: &str) -> Cell {
    js_with(source, Limits::JAVASCRIPT)
}

fn js_with(source: &str, limits: Limits) -> Cell {
    let setup = JavaScriptSetup {
        tools: js_tools(),
        stored: [("kept".to_owned(), json!({"n": 41}))].into(),
        input: json!({"who": "plak"}),
    };
    Cell::JavaScript(Box::new(
        JavaScriptCell::start(source, &setup, settings(limits)).expect("cell"),
    ))
}

/// The test tools: `tool_add` sums `a` and `b`, `tool_echo` returns its
/// input, anything else fails.
fn host(tool: &str, input: &Value) -> Result<CellValue, String> {
    match tool {
        "tool_add" | "add" => Ok(CellValue::Int(
            input["a"].as_i64().unwrap_or(0) + input["b"].as_i64().unwrap_or(0),
        )),
        "tool_echo" | "echo" => Ok(CellValue::from(input.clone())),
        _ => Err(format!("no tool {tool}")),
    }
}

fn run(cell: &mut Cell) -> (Completion, String) {
    let mut output = Vec::new();
    let completion = run_to_completion(cell, &mut output, host);
    let text = output
        .into_iter()
        .map(|item| match item {
            OutputItem::Text { text } | OutputItem::Notify { text } => text,
            OutputItem::Image { url, .. } | OutputItem::Audio { url } => url,
        })
        .collect::<Vec<_>>()
        .join("|");
    (completion, text)
}

/// Runs until the cell waits; its open requests.
fn run_until_waiting(cell: &mut Cell) -> Vec<Request> {
    let mut requests = Vec::new();
    loop {
        let status = cell.run();
        requests.extend(cell.take_requests());
        match status {
            Status::Running => {}
            Status::Waiting => return requests,
            other => panic!("cell did not wait: {other:?}"),
        }
    }
}

/// Suspends a waiting cell to bytes, drops it and restores it from them.
fn round_trip(mut cell: Cell, limits: Limits) -> (Cell, Vec<Request>) {
    let suspended = cell.suspend().expect("suspend");
    let bytes = suspended.to_bytes();
    drop(cell);
    let suspended = SuspendedCell::from_bytes(&bytes).expect("envelope");
    let pending = suspended.pending_requests();
    (
        Cell::restore(&suspended, &settings(limits)).expect("restore"),
        pending,
    )
}

#[test]
fn javascript_runs_typescript_and_async_tool_calls() {
    let mut cell = js(r#"
        interface Pair { a: number; b: number }
        const pair: Pair = { a: 2, b: 3 };
        const sum = await tools.add(pair) as number;
        const [x, y] = await Promise.all([tools.add({ a: sum, b: 1 }), tools.echo({ v: input.who })]);
        text(`sum=${sum} x=${x} y=${y.v}`);
        text(load("kept").n + 1);
        store("next", { sum });
        text(typeof Date.now());
    "#);
    let (completion, output) = run(&mut cell);
    assert_eq!(completion.error, None);
    assert_eq!(output, "sum=5 x=6 y=plak|42|number");
    assert_eq!(
        completion.stored,
        [("next".to_owned(), json!({"sum": 5}))].into()
    );
}

#[test]
fn javascript_tool_failures_and_exceptions_reach_the_cell_and_host() {
    let mut cell = js(r#"
        try { await tools.missing({}); } catch (error) { text(`caught ${error}`); }
        await call_tool("tool_add", { a: 1, b: 1 }).then((v) => text(v));
        store("before", 1);
        throw new TypeError("boom");
    "#);
    let (completion, output) = run(&mut cell);
    assert_eq!(output, "caught no tool missing|2");
    let error = completion.error.expect("error");
    assert!(error.starts_with("TypeError: boom"), "{error}");
    assert_eq!(completion.stored, [("before".to_owned(), json!(1))].into());
}

#[test]
fn javascript_syntax_errors_fail_the_cell() {
    let (completion, _) = run(&mut js("const = ;"));
    assert!(
        completion
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("SyntaxError")),
        "{completion:?}"
    );
}

#[test]
fn javascript_fuel_and_memory_limits_stop_the_cell() {
    let fuel = Limits {
        fuel: Some(2_000_000),
        ..Limits::JAVASCRIPT
    };
    let (completion, _) = run(&mut js_with("while (true) {}", fuel));
    assert_eq!(completion.stop, Some(StopReason::Fuel));

    let memory = Limits {
        memory_bytes: 8 * 1024 * 1024,
        ..Limits::JAVASCRIPT
    };
    let (completion, _) = run(&mut js_with(
        "const parts = []; while (true) parts.push('x'.repeat(65536) + parts.length);",
        memory,
    ));
    assert_eq!(completion.stop, Some(StopReason::Memory), "{completion:?}");
}

#[test]
fn javascript_builtins_are_frozen_and_exit_ends_quietly() {
    let (completion, output) = run(&mut js(r#"
        try { Array.prototype.evil = 1; } catch (error) { text(error.name); }
        text(Object.isFrozen(Array.prototype));
        exit();
        text("unreachable");
    "#));
    assert_eq!(completion.error, None);
    assert_eq!(output, "TypeError|true");
}

#[test]
fn javascript_timers_and_yield_control_run_through_the_host() {
    let mut cell = js(r#"
        setTimeout(() => text("timer"), 5);
        const cleared = setTimeout(() => text("cleared"), 1);
        clearTimeout(cleared);
        await new Promise((resolve) => setTimeout(resolve, 1));
        await yield_control();
        notify("ping");
        text("after");
    "#);
    let (completion, output) = run(&mut cell);
    assert_eq!(completion.error, None);
    assert_eq!(output, "timer|ping|after");
}

#[test]
fn javascript_cell_suspends_to_bytes_and_completes_after_restore() {
    let mut cell = js(r#"
        const first = await tools.add({ a: 20, b: 1 });
        const results = await Promise.all([tools.add({ a: first, b: 1 }), tools.echo({ k: "v" })]);
        text(`${first} ${results[0]} ${results[1].k}`);
        store("total", results[0]);
    "#);
    let requests = run_until_waiting(&mut cell);
    let [Request::Tool { call, tool, input }] = requests.as_slice() else {
        panic!("{requests:?}");
    };
    assert_eq!(
        (tool.as_str(), input),
        ("tool_add", &json!({"a": 20, "b": 1}))
    );
    let (mut cell, pending) = round_trip(cell, Limits::JAVASCRIPT);
    assert_eq!(pending, requests);
    cell.resolve(*call, Ok(CellValue::Int(21))).expect("answer");

    // The second stop has two calls in flight; suspend it again.
    let requests = run_until_waiting(&mut cell);
    assert_eq!(requests.len(), 2);
    let (mut cell, pending) = round_trip(cell, Limits::JAVASCRIPT);
    assert_eq!(pending, requests);
    assert_eq!(
        cell.resolve(999, Ok(CellValue::Null)),
        Err(Error::UnknownRequest(999))
    );
    for request in pending.iter().rev() {
        let Request::Tool { call, tool, input } = request else {
            panic!("{request:?}");
        };
        cell.resolve(*call, host(tool, input)).expect("answer");
    }
    let (completion, output) = run(&mut cell);
    assert_eq!(completion.error, None);
    assert_eq!(output, "21 22 v");
    assert_eq!(completion.stored, [("total".to_owned(), json!(22))].into());
}

#[test]
fn a_running_cell_does_not_suspend() {
    let mut cell = js("await tools.add({ a: 1, b: 2 });");
    let requests = run_until_waiting(&mut cell);
    let [Request::Tool { call, .. }] = requests.as_slice() else {
        panic!("one call");
    };
    cell.resolve(*call, Ok(CellValue::Int(3))).expect("answer");
    assert!(matches!(cell.suspend(), Err(Error::Busy(_))));
}

fn python_bootstrap() -> PythonBootstrap {
    let mut source = String::new();
    let mut bindings = Vec::new();
    for (index, name) in ["add", "echo"].into_iter().enumerate() {
        let private = format!("_plakous_host_{index}");
        writeln!(
            source,
            "async def {name}(*args, **kwargs):\n    return await {private}(*args, **kwargs)"
        )
        .expect("write");
        bindings.push(PythonBinding {
            function: private,
            tool: format!("tool_{name}"),
            input: PythonInput::Dictionary,
        });
    }
    PythonBootstrap { source, bindings }
}

fn python(limits: Limits) -> PythonSession {
    PythonSession::new(Some(python_bootstrap()), settings(limits)).expect("session")
}

fn py(session: PythonSession, source: &str) -> (PythonSession, Completion, String) {
    let mut cell = Cell::Python(Box::new(session));
    let Cell::Python(session) = &mut cell else {
        unreachable!()
    };
    session.start(source).expect("start");
    let (completion, output) = run(&mut cell);
    let Cell::Python(session) = cell else {
        unreachable!()
    };
    (*session, completion, output)
}

#[test]
fn python_runs_stdlib_tools_and_gather_with_persistent_globals() {
    let (session, completion, output) = py(
        python(Limits::PYTHON),
        r#"
import asyncio, json, re
total = await add(a=2, b=3)
pair = await asyncio.gather(add({"a": total, "b": 1}), echo(v="x"))
words = re.findall(r"[a-z]+", "Plak runs 2 engines")
print(json.dumps({"total": total, "pair": pair, "words": words}, sort_keys=True))
total * 10
"#,
    );
    assert_eq!(completion.error, None);
    assert_eq!(
        output,
        "{\"pair\": [6, {\"v\": \"x\"}], \"total\": 5, \"words\": [\"lak\", \"runs\", \"engines\"]}\n"
    );
    assert_eq!(completion.value.as_deref(), Some("50"));
    let (_, completion, _) = py(session, "total + 1");
    assert_eq!(completion.value.as_deref(), Some("6"));
}

#[test]
fn python_tool_failures_raise_tool_error_and_exceptions_fail_the_cell() {
    let (session, completion, output) = py(
        python(Limits::PYTHON),
        r#"
try:
    call_tool("missing", {})
except ToolError as error:
    print("caught", error)
call_tool("tool_add", {"a": 1, "b": 2})
"#,
    );
    assert_eq!(output, "caught no tool missing\n");
    assert_eq!(completion.value.as_deref(), Some("3"));
    let (session, completion, _) = py(session, "1 / 0");
    let error = completion.error.expect("error");
    assert!(error.contains("ZeroDivisionError"), "{error}");
    let (_, completion, _) = py(session, "def (:");
    assert!(completion.error.is_some_and(|e| e.contains("SyntaxError")));
}

#[test]
fn python_fuel_and_memory_limits_bound_the_cell() {
    let fuel = Limits {
        fuel: Some(50_000),
        ..Limits::PYTHON
    };
    let (session, completion, _) = py(python(fuel), "while True:\n    pass\n");
    assert_eq!(completion.stop, Some(StopReason::Fuel));
    // The interpreter survives a stopped cell.
    let (_, completion, _) = py(session, "21 * 2");
    assert_eq!(completion.value.as_deref(), Some("42"));

    let memory = Limits {
        memory_bytes: 16 * 1024 * 1024,
        ..Limits::PYTHON
    };
    let (_, completion, _) = py(
        python(memory),
        "parts = []\nwhile True:\n    parts.append('x' * 65536 + str(len(parts)))\n",
    );
    let error = completion.error.expect("error");
    assert!(error.contains("MemoryError"), "{error}");
}

#[test]
fn python_sync_call_suspends_to_bytes_and_completes_after_restore() {
    let mut session = python(Limits::PYTHON);
    session
        .start("seen = call_tool('tool_add', {'a': 40, 'b': 2})\nprint('got', seen)\nseen")
        .expect("start");
    let mut cell = Cell::Python(Box::new(session));
    let requests = run_until_waiting(&mut cell);
    let [Request::Tool { call, tool, input }] = requests.as_slice() else {
        panic!("{requests:?}");
    };
    assert_eq!(
        (tool.as_str(), input),
        ("tool_add", &json!({"a": 40, "b": 2}))
    );
    let (mut cell, pending) = round_trip(cell, Limits::PYTHON);
    assert_eq!(pending, requests);
    cell.resolve(*call, Ok(CellValue::Int(42))).expect("answer");
    let (completion, output) = run(&mut cell);
    assert_eq!(output, "got 42\n");
    assert_eq!(completion.value.as_deref(), Some("42"));
}

#[test]
fn python_gather_suspends_to_bytes_and_takes_answers_in_any_order() {
    let mut session = python(Limits::PYTHON);
    session
        .start(
            "import asyncio\nr = await asyncio.gather(add(a=1, b=2), echo(k='v'), add(a=5, b=5))\nr",
        )
        .expect("start");
    let mut cell = Cell::Python(Box::new(session));
    let requests = run_until_waiting(&mut cell);
    assert_eq!(requests.len(), 3);
    let (mut cell, pending) = round_trip(cell, Limits::PYTHON);
    assert_eq!(pending, requests);
    // A partial answer leaves the cell waiting on the rest, still durable.
    let Request::Tool { call, tool, input } = &pending[2] else {
        panic!()
    };
    cell.resolve(*call, host(tool, input)).expect("answer");
    assert_eq!(run_until_waiting(&mut cell), Vec::new());
    let (mut cell, rest) = round_trip(cell, Limits::PYTHON);
    assert_eq!(rest, pending[..2]);
    for request in rest {
        let Request::Tool { call, tool, input } = request else {
            panic!()
        };
        cell.resolve(call, host(&tool, &input)).expect("answer");
    }
    let (completion, _) = run(&mut cell);
    assert_eq!(completion.value.as_deref(), Some("[3, {'k': 'v'}, 10]"));
}

#[test]
fn python_globals_carry_across_sessions_as_state() {
    let (mut session, completion, _) = py(
        python(Limits::PYTHON),
        "data = {'a': [1, 2.5, None], 'b': (True, b'x')}\nlater = 'kept'",
    );
    assert_eq!(completion.error, None);
    let state = session.export_globals(1 << 20).expect("export");
    assert!(state.starts_with(b"MMSTATE"));
    let mut fresh = python(Limits::PYTHON);
    fresh.import_globals(&state).expect("import");
    let (_, completion, _) = py(fresh, "(data, later)");
    assert_eq!(
        completion.value.as_deref(),
        Some("({'a': [1, 2.5, None], 'b': (True, b'x')}, 'kept')")
    );
}

#[test]
fn suspended_bytes_of_one_engine_do_not_restore_as_another() {
    let mut cell = js("await tools.add({ a: 1, b: 2 });");
    run_until_waiting(&mut cell);
    let mut bytes = cell.suspend().expect("suspend").to_bytes();
    bytes[9] = 2;
    let suspended = SuspendedCell::from_bytes(&bytes).expect("envelope");
    assert!(matches!(
        Cell::restore(&suspended, &settings(Limits::PYTHON)),
        Err(Error::Snapshot(_))
    ));
    assert!(SuspendedCell::from_bytes(b"garbage").is_err());
}
