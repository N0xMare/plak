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
fn javascript_nested_calls_are_bounded_while_outstanding() {
    let mut cell = js("for (let i = 0; i < 17; i++) tools.echo({});");
    let (completion, _) = run(&mut cell);
    assert!(
        completion
            .error
            .unwrap()
            .contains("16 outstanding nested calls")
    );

    let mut cell = js("for (let i = 0; i < 17; i++) await tools.echo({});");
    assert_eq!(run(&mut cell).0.error, None);
}

#[test]
fn javascript_nested_argument_is_bounded_before_dispatch() {
    let mut cell = js("await tools.echo({v:'x'.repeat(1048576)});");
    let completion = run_to_completion(&mut cell, &mut Vec::new(), |_, _| {
        panic!("oversized input dispatched")
    });
    assert!(completion.error.unwrap().contains("argument exceeds 1 MiB"));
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

/// The bounds of a cell in a hosted line: a small heap, a fuel budget and
/// a 256 KiB output bound.
const HOSTED: Limits = Limits {
    memory_bytes: 16 * 1024 * 1024,
    fuel: Some(20_000_000),
    slice_fuel: 50_000,
    recursion_depth: 400,
    output_bytes: 256 * 1024,
};

/// Drives `cell` as a host does, taking output after every slice; the
/// completion, the bytes taken and the slices run.
fn drive_taking(cell: &mut Cell) -> (Completion, usize, usize) {
    let (mut taken, mut slices) = (0, 0);
    loop {
        let status = cell.run();
        slices += 1;
        for item in cell.take_output() {
            let (OutputItem::Text { text } | OutputItem::Notify { text }) = item else {
                panic!("media output");
            };
            taken += text.len();
        }
        for request in cell.take_requests() {
            cell.resolve(request.call(), Ok(CellValue::Null))
                .expect("answer");
        }
        match status {
            Status::Done(completion) => return (completion, taken, slices),
            Status::Yielded => {
                if let Cell::JavaScript(cell) = cell {
                    cell.resume_yield();
                }
            }
            Status::Running | Status::Waiting => {}
        }
    }
}

#[test]
fn javascript_output_is_bounded_across_slices_not_per_take() {
    // Megabytes of text, a chunk per slice: taking output must not reset
    // the bound, or the host buffers all of it.
    let mut cell = js_with(
        "for (;;) { text('x'.repeat(65536)); for (let i = 0; i < 20000; i++) {} }",
        HOSTED,
    );
    let (completion, taken, slices) = drive_taking(&mut cell);
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell output exceeds 256 KiB"),
        "{completion:?}"
    );
    assert!(taken <= 256 * 1024, "{taken}");
    assert!(slices > 4, "the output spanned {slices} slices");
}

#[test]
fn javascript_output_bound_survives_suspension() {
    let limits = Limits {
        output_bytes: 64 * 1024,
        ..Limits::JAVASCRIPT
    };
    let mut cell = js_with(
        "text('a'.repeat(40000)); await tools.add({ a: 1, b: 2 }); text('b'.repeat(40000));",
        limits,
    );
    let requests = run_until_waiting(&mut cell);
    assert_eq!(cell.take_output().len(), 1);
    let (mut cell, _) = round_trip(cell, limits);
    cell.resolve(requests[0].call(), Ok(CellValue::Int(3)))
        .expect("answer");
    let (completion, output) = run(&mut cell);
    assert!(output.is_empty(), "{}", output.len());
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell output exceeds 64 KiB")
    );

    // The images a cell showed before it suspended count after it resumes.
    let mut cell = js_with(
        "const dot = 'data:image/png;base64,AAAA';\n\
         for (let i = 0; i < 11; i++) image(dot);\n\
         await tools.add({ a: 1, b: 2 });\n\
         for (let i = 0; i < 10; i++) image(dot);",
        limits,
    );
    let requests = run_until_waiting(&mut cell);
    assert_eq!(cell.take_output().len(), 11);
    let (mut cell, _) = round_trip(cell, limits);
    cell.resolve(requests[0].call(), Ok(CellValue::Int(3)))
        .expect("answer");
    let (completion, _) = run(&mut cell);
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell shows more than 20 images")
    );
}

#[test]
fn a_python_print_loop_stops_at_the_output_bound_at_once() {
    // No fuel cap: before the bound stopped the cell, this never ended.
    let started = std::time::Instant::now();
    let (session, completion, output) = py(
        python(Limits::PYTHON),
        "while True:\n    print(\"x\" * 100_000)\n",
    );
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell output exceeds 1 MiB")
    );
    assert!(output.len() <= 1024 * 1024, "{}", output.len());
    assert!(output.ends_with("\n[Python output truncated at 1 MiB]\n"));
    // The session runs its next cell with a fresh bound.
    let (_, completion, output) = py(session, "print('again')\n7");
    assert_eq!(
        (completion.value.as_deref(), output.as_str()),
        (Some("7"), "again\n")
    );

    // Under a hosted line's bounds the cell stops within its first slices.
    let mut cell = Cell::Python(Box::new(python(HOSTED)));
    let Cell::Python(session) = &mut cell else {
        unreachable!()
    };
    session
        .start("while True:\n    print(\"x\" * 100_000)\n")
        .expect("start");
    let (completion, taken, slices) = drive_taking(&mut cell);
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell output exceeds 256 KiB")
    );
    assert!(taken <= 256 * 1024, "{taken}");
    assert!(slices <= 2, "{slices}");
}

#[test]
fn python_output_bound_survives_suspension() {
    let limits = Limits {
        output_bytes: 64 * 1024,
        ..Limits::PYTHON
    };
    let mut session = python(limits);
    session
        .start("print('a' * 40000)\ncall_tool('tool_add', {'a': 1, 'b': 2})\nprint('b' * 40000)\n")
        .expect("start");
    let mut cell = Cell::Python(Box::new(session));
    let requests = run_until_waiting(&mut cell);
    assert_eq!(cell.take_output().len(), 1);
    let (mut cell, _) = round_trip(cell, limits);
    cell.resolve(requests[0].call(), Ok(CellValue::Int(3)))
        .expect("answer");
    let (_, output) = run(&mut cell);
    assert!(output.len() < 64 * 1024 - 40_000, "{}", output.len());
    assert!(output.ends_with("\n[Python output truncated at 64 KiB]\n"));
}

/// Runs a Python cell to its end; its completion and output items.
fn py_items(source: &str) -> (Completion, Vec<OutputItem>) {
    let mut session = python(Limits::PYTHON);
    session.start(source).expect("start");
    let mut cell = Cell::Python(Box::new(session));
    let mut output = Vec::new();
    let completion = run_to_completion(&mut cell, &mut output, host);
    (completion, output)
}

#[test]
fn python_image_takes_the_javascript_helpers_values() {
    let (completion, output) = py_items(
        "print('before')\n\
         shown = image('data:image/png;base64,AAAA')\n\
         image({'image_url': 'DATA:image/png;base64,BBBB', 'detail': 'LOW'})\n\
         image({'image_url': 'data:image/png;base64,CCCC', 'detail': 'low'}, detail='original')\n\
         image({'type': 'image', 'data': 'DDDD', 'mimeType': 'image/webp',\n\
                '_meta': {'codex/imageDetail': 'auto'}})\n\
         image({'type': 'image', 'data': 'EEEE', 'mime_type': 'image/gif'}, None)\n\
         image(value={'type': 'image', 'data': 'data:image/jpeg;base64,FFFF'})\n\
         image({'type': 'image', 'data': 'GGGG'})\n\
         print('after', shown)\n",
    );
    assert_eq!(completion.error, None);
    let image = |url: &str, detail: &str| OutputItem::Image {
        url: url.to_owned(),
        detail: Some(detail.to_owned()),
    };
    assert_eq!(
        output,
        [
            OutputItem::Text {
                text: "before\n".into()
            },
            image("data:image/png;base64,AAAA", "high"),
            image("DATA:image/png;base64,BBBB", "low"),
            image("data:image/png;base64,CCCC", "original"),
            image("data:image/webp;base64,DDDD", "auto"),
            image("data:image/gif;base64,EEEE", "high"),
            image("data:image/jpeg;base64,FFFF", "high"),
            image("data:application/octet-stream;base64,GGGG", "high"),
            OutputItem::Text {
                text: "after None\n".into()
            },
        ]
    );
}

#[test]
fn python_image_refusals_raise_what_the_javascript_helper_throws() {
    let cases = [
        (
            "'https://example.com/a.png'",
            "ValueError",
            "Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead",
        ),
        (
            "'file:///a.png'",
            "ValueError",
            "Tool call failed: invalid image output. Pass a base64 data URI instead",
        ),
        (
            "'no scheme'",
            "ValueError",
            "Tool call failed: invalid image output. Pass a base64 data URI instead",
        ),
        (
            "''",
            "TypeError",
            "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block",
        ),
        (
            "[1]",
            "TypeError",
            "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block",
        ),
        (
            "{'image_url': 3}",
            "TypeError",
            "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block",
        ),
        (
            "{'type': 'audio', 'data': 'AAAA'}",
            "TypeError",
            "image only accepts MCP image blocks, got \"audio\"",
        ),
        (
            "{'type': 'image', 'data': ''}",
            "TypeError",
            "image expected MCP image data",
        ),
        (
            "'data:image/png;base64,AAAA', 'medium'",
            "ValueError",
            "image detail must be one of: auto, low, high, original",
        ),
        (
            "'data:image/png;base64,AAAA', 2",
            "TypeError",
            "image detail must be a string when provided",
        ),
        (
            "{'image_url': 'data:image/png;base64,AAAA', 'detail': 2}",
            "TypeError",
            "image detail must be a string when provided",
        ),
    ];
    for (arguments, class, message) in cases {
        let (completion, output) = py_items(&format!(
            "try:\n    image({arguments})\nexcept Exception as error:\n    print(type(error).__name__, str(error))\n"
        ));
        assert_eq!(completion.error, None, "{arguments}");
        assert_eq!(
            output,
            [OutputItem::Text {
                text: format!("{class} {message}\n")
            }],
            "{arguments}"
        );
    }
}

#[test]
fn python_images_are_bounded_apart_from_text_and_across_suspension() {
    // The images a cell showed before it suspended count after it resumes.
    let limits = Limits {
        output_bytes: 64 * 1024,
        ..Limits::PYTHON
    };
    let mut session = python(limits);
    session
        .start(
            "dot = 'data:image/png;base64,AAAA'\n\
             for _ in range(11):\n    image(dot)\n\
             call_tool('tool_add', {'a': 1, 'b': 2})\n\
             for _ in range(10):\n    image(dot)\n",
        )
        .expect("start");
    let mut cell = Cell::Python(Box::new(session));
    run_until_waiting(&mut cell);
    assert_eq!(cell.take_output().len(), 11);
    let (mut cell, requests) = round_trip(cell, limits);
    cell.resolve(requests[0].call(), Ok(CellValue::Int(3)))
        .expect("answer");
    let (completion, _) = run(&mut cell);
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell shows more than 20 images")
    );

    // An image's bytes do not count against the printed-output bound, and
    // images past their own bound end the cell, uncatchable.
    let big = "'data:image/png;base64,' + 'A' * 600_000";
    let (completion, output) = py_items(&format!(
        "print('x' * 1000)\nimage({big})\ntry:\n    image({big})\nexcept Exception:\n    print('caught')\n"
    ));
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell images exceed the 1 MiB tool result")
    );
    assert_eq!(output.len(), 2);
    // An argument past the host-call bound ends the cell the same way.
    let (completion, _) = py_items("image('data:image/png;base64,' + 'A' * 2_000_000)\n");
    assert_eq!(
        completion.error.as_deref(),
        Some("resource limit: cell images exceed the 1 MiB tool result")
    );
}

#[test]
fn resetting_a_failed_bootstrap_clears_poison_and_completion() {
    let mut session = PythonSession::new(
        Some(PythonBootstrap {
            source: "def (:".into(),
            bindings: Vec::new(),
        }),
        settings(Limits::PYTHON),
    )
    .expect("session");
    session.start("1").expect("start");
    assert!(session.is_poisoned());
    session.reset(None).expect("reset");
    assert!(!session.is_poisoned());
    assert!(matches!(session.run(), Status::Done(done) if done.error.is_none()));
    assert_eq!(py(session, "6 * 7").1.value.as_deref(), Some("42"));
}
