//! Opt-in minimization of a finished foreground command's output.
//!
//! Only known high-noise developer commands qualify, and only lines a rule
//! recognises as progress or passing-test noise are dropped: anything that
//! mentions an error, warning, failure or panic is always kept. A page is
//! minimized only when its complete text was spilled to an issued output
//! file first, so the model can always read what was dropped.

use std::fmt::Write as _;

use super::{JoinedProcessSessions, ProcessExecutionResult, output::push_output_file, text};

/// Smallest saving worth a spill file and a notice.
const MIN_SAVED_BYTES: usize = 512;

/// Consecutive identical lines kept before the rest of the run collapses.
const REPEAT_KEEP: usize = 2;

/// The command families with their own noise rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Noise {
    Cargo,
    Pytest,
    GitStatus,
    GitDiffStat,
    JavaScript,
}

impl Noise {
    const fn label(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Pytest => "pytest",
            Self::GitStatus => "git status",
            Self::GitDiffStat => "git diff --stat",
            Self::JavaScript => "test runner",
        }
    }
}

/// The noise family of a shell command, when one of its `;`/`&&`/`||`
/// segments runs a known noisy command. A pipe means the command already
/// shapes its own output, so it is left alone.
pub(crate) fn classify(command: &str) -> Option<Noise> {
    if command.replace("||", "").contains('|') {
        return None;
    }
    command
        .split(['\n', ';', '&', '|'])
        .find_map(|segment| classify_words(segment.split_whitespace()))
}

fn classify_words<'a>(words: impl Iterator<Item = &'a str>) -> Option<Noise> {
    let mut words = words
        .skip_while(|word| {
            is_assignment(word) || matches!(*word, "time" | "env" | "command" | "exec")
        })
        .filter(|word| !word.starts_with('+'));
    let program = words.next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    match program {
        "cargo" => words
            .find(|word| !word.starts_with('-'))
            .filter(|sub| {
                matches!(
                    *sub,
                    "build" | "check" | "test" | "clippy" | "nextest" | "b" | "c" | "t"
                )
            })
            .map(|_| Noise::Cargo),
        "pytest" | "py.test" => Some(Noise::Pytest),
        "python" | "python3" => {
            (words.next() == Some("-m") && words.next() == Some("pytest")).then_some(Noise::Pytest)
        }
        "git" => {
            let rest = words.collect::<Vec<_>>();
            match rest.first() {
                Some(&"status") => Some(Noise::GitStatus),
                Some(&"diff") if rest.contains(&"--stat") => Some(Noise::GitDiffStat),
                _ => None,
            }
        }
        "vitest" | "jest" | "eslint" => Some(Noise::JavaScript),
        "npx" | "bunx" => words
            .next()
            .filter(|tool| matches!(*tool, "vitest" | "jest" | "eslint"))
            .map(|_| Noise::JavaScript),
        "npm" | "pnpm" | "yarn" | "bun" => {
            let script = words.find(|word| !word.starts_with('-'))?;
            let script = if script == "run" {
                words.next()?
            } else {
                script
            };
            matches!(script, "test" | "t" | "lint" | "vitest" | "jest" | "eslint")
                .then_some(Noise::JavaScript)
        }
        _ => None,
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
    })
}

/// `output` with `kind`'s noise removed, and the count of lines it dropped;
/// `None` when the saving is too small to be worth a spill.
pub(crate) fn minimize(kind: Noise, output: &str) -> Option<(String, usize)> {
    let mut kept = String::with_capacity(output.len() / 2);
    let mut dropped = 0_usize;
    let mut previous: Option<&str> = None;
    let mut repeats = 0_usize;
    let mut blank = false;
    for raw in output.split_inclusive('\n') {
        let ending = if raw.ends_with('\n') { "\n" } else { "" };
        // A progress bar redraws itself with `\r`: keep the final frame, plus
        // any earlier `\r`-delimited segment carrying an error/warning/panic.
        let trimmed = raw.trim_end_matches(['\n', '\r']);
        let mut segments = trimmed.split('\r');
        let last = segments.next_back().unwrap_or(trimmed);
        for earlier in segments {
            if is_signal(earlier) {
                push_repeats(&mut kept, repeats);
                repeats = 0;
                previous = None;
                blank = false;
                kept.push_str(earlier);
                kept.push('\n');
            }
        }
        let line = last;
        let is_blank = line.trim().is_empty();
        if (!is_signal(line) && is_noise(kind, line)) || (is_blank && blank) {
            dropped += 1;
            continue;
        }
        if previous == Some(line) && !is_blank {
            repeats += 1;
            if repeats > REPEAT_KEEP {
                dropped += 1;
                continue;
            }
        } else {
            push_repeats(&mut kept, repeats);
            repeats = 1;
        }
        previous = Some(line);
        blank = is_blank;
        if kind == Noise::GitDiffStat {
            kept.push_str(strip_stat_graph(line));
        } else {
            kept.push_str(line);
        }
        kept.push_str(ending);
    }
    push_repeats(&mut kept, repeats);
    (output.len().saturating_sub(kept.len()) >= MIN_SAVED_BYTES).then_some((kept, dropped))
}

/// Names how many more times the last kept line repeated, on its own line.
fn push_repeats(kept: &mut String, repeats: usize) {
    if repeats <= REPEAT_KEEP {
        return;
    }
    if !kept.is_empty() && !kept.ends_with('\n') {
        kept.push('\n');
    }
    let _ = writeln!(
        kept,
        "[previous line repeated {} more times]",
        repeats - REPEAT_KEEP
    );
}

/// A line no rule may drop. A zero failure count, as in a passing
/// summary, is not a failure.
fn is_signal(line: &str) -> bool {
    let lower = line.to_ascii_lowercase().replace(" 0 failed", "");
    ["error", "warning", "fail", "panic"]
        .iter()
        .any(|word| lower.contains(word))
}

fn is_noise(kind: Noise, line: &str) -> bool {
    let trimmed = line.trim();
    match kind {
        Noise::Cargo => cargo_noise(trimmed),
        Noise::Pytest => pytest_noise(trimmed),
        Noise::GitStatus => {
            trimmed.starts_with("(use \"git ")
                || trimmed.starts_with("(commit or discard")
                || trimmed.starts_with("(create/copy files and use \"git add\"")
        }
        Noise::GitDiffStat => false,
        Noise::JavaScript => js_noise(trimmed),
    }
}

fn cargo_noise(line: &str) -> bool {
    const STATUS: [&str; 16] = [
        "Compiling ",
        "Checking ",
        "Downloading ",
        "Downloaded ",
        "Fresh ",
        "Updating ",
        "Locking ",
        "Adding ",
        "Blocking ",
        "Documenting ",
        "Packaging ",
        "Verifying ",
        "Archiving ",
        "Unpacking ",
        "Installing ",
        "Building [",
    ];
    STATUS.iter().any(|status| line.starts_with(status))
        // libtest
        || (line.starts_with("test ") && (line.ends_with(" ... ok") || line.ends_with(" ... ignored")))
        || line == "running 0 tests"
        || (line.starts_with("test result: ok. 0 passed;"))
        // nextest
        || line.starts_with("PASS [")
        || line.starts_with("START ")
        || line.starts_with("SKIP [")
}

fn pytest_noise(line: &str) -> bool {
    // `-v`: `path::test PASSED [ 10%]`.
    if ["PASSED", "SKIPPED", "XFAIL", "XPASS"]
        .iter()
        .any(|status| line.split_whitespace().nth(1) == Some(status))
    {
        return true;
    }
    // Default and `-q`: `tests/test_a.py ..s.x [ 45%]` or `....  [ 45%]`.
    let Some(body) = line
        .strip_suffix("%]")
        .and_then(|rest| rest.rsplit_once('['))
        .map(|(body, _)| body.trim_end())
    else {
        return false;
    };
    let marks = body.rsplit_once(' ').map_or(body, |(_, marks)| marks);
    !marks.is_empty()
        && marks
            .chars()
            .all(|mark| matches!(mark, '.' | 's' | 'x' | 'X'))
}

fn js_noise(line: &str) -> bool {
    // vitest and node:test checkmarks, jest's per-file pass header.
    line.starts_with('✓')
        || line.starts_with('✔')
        || line.starts_with('√')
        || line.starts_with("PASS ")
}

/// ` src/a.rs | 12 ++++----` keeps its count and drops the histogram.
fn strip_stat_graph(line: &str) -> &str {
    let Some((head, tail)) = line.rsplit_once(" | ") else {
        return line;
    };
    let Some((count, graph)) = tail.trim_end().rsplit_once(' ') else {
        return line;
    };
    let count_digits = count.trim_start();
    if !count_digits.is_empty()
        && count_digits.bytes().all(|byte| byte.is_ascii_digit())
        && !graph.is_empty()
        && graph.bytes().all(|byte| byte == b'+' || byte == b'-')
    {
        &line[..head.len() + " | ".len() + count.len()]
    } else {
        line
    }
}

/// Minimizes a joined foreground result whose complete page can be spilled
/// first; anything else is returned unchanged.
pub(crate) async fn minimize_result(
    mut result: ProcessExecutionResult,
    kind: Noise,
) -> ProcessExecutionResult {
    if !result.joined
        || result.first_promotion
        || result.truncated
        || result
            .sessions
            .job_output_file(JoinedProcessSessions::job_number(result.session_id))
            .is_some()
    {
        return result;
    }
    let Some((mut minimized, dropped)) = minimize(kind, &result.projection.output) else {
        return result;
    };
    let total = result.projection.output.split_inclusive('\n').count();
    let Some(file) = spill(result.sessions.clone(), result.projection.output.clone()).await else {
        return result;
    };
    if dropped > 0 {
        if !minimized.is_empty() && !minimized.ends_with('\n') {
            minimized.push('\n');
        }
        minimized.push_str(
            &text::PROCESS_OUTPUT_MINIMIZED
                .replace("{tool}", kind.label())
                .replace("{dropped}", &dropped.to_string())
                .replace("{total}", &total.to_string()),
        );
    }
    push_output_file(&mut minimized, &file);
    result.projection.output = minimized;
    result
}

/// Spilling walks the jobs root, so it runs on the blocking pool.
#[cfg(not(target_arch = "wasm32"))]
async fn spill(
    sessions: JoinedProcessSessions,
    output: String,
) -> Option<plakous_tools::JobOutputFile> {
    tokio::task::spawn_blocking(move || sessions.spill_output(output.as_bytes()))
        .await
        .ok()
        .flatten()
}

/// A wasm32 host's only process service is a runner's, which binds no jobs
/// root here, so nothing is spilled and nothing is minimized.
#[cfg(target_arch = "wasm32")]
fn spill(
    _sessions: JoinedProcessSessions,
    _output: String,
) -> std::future::Ready<Option<plakous_tools::JobOutputFile>> {
    std::future::ready(None)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    use std::fmt::Write as _;

    use super::{Noise, classify, minimize};

    /// `count` copies of `line`, each newline-terminated.
    fn lines(line: &str, count: usize) -> String {
        format!("{line}\n").repeat(count)
    }

    #[test]
    fn only_unpiped_noisy_commands_qualify() {
        for (command, expected) in [
            ("cargo test", Some(Noise::Cargo)),
            (
                "cd crates/x && RUST_LOG=debug cargo +nightly clippy --all-targets",
                Some(Noise::Cargo),
            ),
            ("false || cargo check 2>&1", Some(Noise::Cargo)),
            ("cargo --locked nextest run -p a", Some(Noise::Cargo)),
            ("/usr/bin/cargo build", Some(Noise::Cargo)),
            ("cargo run --bin tool", None),
            ("cargo fmt", None),
            ("cargo test 2>&1 | tail -40", None),
            ("python3 -m pytest -q tests", Some(Noise::Pytest)),
            ("pytest -x", Some(Noise::Pytest)),
            ("python3 script.py", None),
            ("git status --short", Some(Noise::GitStatus)),
            ("git diff --stat HEAD~1", Some(Noise::GitDiffStat)),
            ("git diff HEAD~1", None),
            ("git log", None),
            ("npm test", Some(Noise::JavaScript)),
            ("pnpm run lint", Some(Noise::JavaScript)),
            ("npx vitest run", Some(Noise::JavaScript)),
            ("npm run build", None),
            ("echo cargo test", None),
        ] {
            assert_eq!(classify(command), expected, "{command}");
        }
    }

    #[test]
    fn cargo_keeps_diagnostics_failures_and_summaries() {
        let input = format!(
            "{}   Compiling error-chain v0.12.4\n{}warning: unused variable: `x`\n --> src/lib.rs:3:9\n\n\n\nerror[E0308]: mismatched types\n{}test parse::fails ... FAILED\ntest slow ... ignored\n\nfailures:\n    parse::fails\n\ntest result: FAILED. 40 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\nrunning 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n    Finished `test` profile [unoptimized] target(s) in 3.2s",
            lines("   Compiling serde v1.0.200", 20),
            lines("    Checking tokio v1.40.0", 20),
            lines("test parse::works ... ok", 40),
        );
        let (output, dropped) = minimize(Noise::Cargo, &input).expect("saves bytes");
        assert_eq!(
            output,
            "   Compiling error-chain v0.12.4\nwarning: unused variable: `x`\n --> src/lib.rs:3:9\n\nerror[E0308]: mismatched types\ntest parse::fails ... FAILED\n\nfailures:\n    parse::fails\n\ntest result: FAILED. 40 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n    Finished `test` profile [unoptimized] target(s) in 3.2s"
        );
        // 40 status lines, two extra blank lines, 41 passing or ignored
        // tests, and the empty test binary's two lines.
        assert_eq!(dropped, 40 + 2 + 41 + 2);
    }

    #[test]
    fn pytest_drops_clean_progress_rows_only() {
        let input = format!(
            "{}tests/test_b.py ..F.s [ 60%]\n{}FAILED tests/test_b.py::test_three - assert 1 == 2\n===== 1 failed, 61 passed, 1 skipped in 0.52s =====\n",
            lines("tests/test_a.py ........s.x [ 40%]", 15),
            lines("tests/test_c.py::test_ok PASSED      [ 80%]", 10),
        );
        let (output, dropped) = minimize(Noise::Pytest, &input).expect("saves bytes");
        assert_eq!(
            output,
            "tests/test_b.py ..F.s [ 60%]\nFAILED tests/test_b.py::test_three - assert 1 == 2\n===== 1 failed, 61 passed, 1 skipped in 0.52s =====\n"
        );
        assert_eq!(dropped, 25);
    }

    #[test]
    fn git_status_hints_and_diff_stat_graphs_go() {
        let status = format!(
            "On branch main\nChanges not staged for commit:\n{}\tmodified:   src/a.rs\n",
            lines(
                "  (use \"git add <file>...\" to update what will be committed)",
                12
            ),
        );
        let (output, _) = minimize(Noise::GitStatus, &status).expect("saves bytes");
        assert_eq!(
            output,
            "On branch main\nChanges not staged for commit:\n\tmodified:   src/a.rs\n"
        );

        let graph = "+".repeat(30) + &"-".repeat(30);
        let stat = format!(
            " src/a.rs | 12 {graph}\n src/long/b.rs |  3 {graph}\n img.png  | Bin 0 -> 12 bytes\n{}",
            lines(&format!(" src/c.rs | 40 {graph}"), 8),
        );
        let (output, dropped) = minimize(Noise::GitDiffStat, &stat).expect("saves bytes");
        assert_eq!(
            output,
            " src/a.rs | 12\n src/long/b.rs |  3\n img.png  | Bin 0 -> 12 bytes\n src/c.rs | 40\n src/c.rs | 40\n[previous line repeated 6 more times]\n"
        );
        assert_eq!(dropped, 6);
    }

    #[test]
    fn javascript_passes_go_and_failures_stay() {
        let input = format!(
            "{} ❯ src/b.test.ts (2 tests | 1 failed)\n   × adds  4ms\n{} FAIL  src/c.test.js\n Test Files  1 failed | 30 passed (31)\n",
            lines(" ✓ src/a.test.ts (3 tests) 12ms", 15),
            lines(" PASS  src/d.test.js", 15),
        );
        let (output, dropped) = minimize(Noise::JavaScript, &input).expect("saves bytes");
        assert_eq!(
            output,
            " ❯ src/b.test.ts (2 tests | 1 failed)\n   × adds  4ms\n FAIL  src/c.test.js\n Test Files  1 failed | 30 passed (31)\n"
        );
        assert_eq!(dropped, 30);
    }

    #[test]
    fn progress_redraws_keep_their_last_frame() {
        let mut frames = String::new();
        for done in 0..200 {
            let _ = write!(frames, "    Building [====>    ] {done}/200: crate\r");
        }
        let input = format!("{frames}    Finished `dev` profile in 9s\n");
        let (output, dropped) = minimize(Noise::Cargo, &input).expect("saves bytes");
        assert_eq!(output, "    Finished `dev` profile in 9s\n");
        assert_eq!(dropped, 0);
    }

    #[test]
    fn progress_redraws_preserve_earlier_signal_segments() {
        let mut frames = String::new();
        for done in 0..100 {
            let _ = write!(frames, "    Building [====>    ] {done}/100: crate\r");
        }
        let input =
            format!("error[E0308]: mismatched types\r{frames}    Finished `dev` profile in 9s\n");
        let (output, dropped) = minimize(Noise::Cargo, &input).expect("saves bytes");
        assert!(
            output.contains("error[E0308]: mismatched types\n"),
            "{output}"
        );
        assert!(
            output.contains("Finished `dev` profile in 9s\n"),
            "{output}"
        );
        assert_eq!(dropped, 0);
    }

    #[test]
    fn a_small_saving_leaves_the_page_alone() {
        let input = format!("{}error: boom\n", lines("   Compiling a v0.1.0", 3));
        assert_eq!(minimize(Noise::Cargo, &input), None);
    }
}
