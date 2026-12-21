"""Deny diagnostics without overriding Cargo's target or rustflags resolution."""

import json
import os
import re
import subprocess
import sys


def cargo_diagnostic_env(env: dict[str, str] | None = None) -> dict[str, str]:
    """Ensure Cargo never colors or suppresses stderr build-script warnings."""
    merged = dict(os.environ if env is None else env)
    merged["CARGO_TERM_COLOR"] = "never"
    merged["CARGO_TERM_QUIET"] = "false"
    return merged


def compiler_diagnostics(stdout: str, stderr: str = "") -> list[str]:
    """Return the rendered rustc warnings and errors in Cargo's JSON messages."""
    # Cargo prints build-script warnings on stderr, outside the JSON stream.
    rendered = [
        line
        for line in stderr.splitlines(keepends=True)
        if line.startswith("warning:")
        and not re.match(r"warning: `[^`]+` .*generated \d+ warnings?\b", line)
    ]
    for line in stdout.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if not isinstance(message, dict) or message.get("reason") != "compiler-message":
            continue
        diagnostic = message.get("message") or {}
        if diagnostic.get("level") in {"warning", "error"} and not macos_unwind_size_note(
            diagnostic
        ):
            rendered.append(diagnostic.get("rendered") or diagnostic.get("message") or "")
    return rendered


def macos_unwind_size_note(diagnostic: dict[str, object]) -> bool:
    """Whether this warning carries only Apple ld's compact-unwind size note.

    rustc forwards the linker's whole stderr through the `linker_messages`
    lint, which `-D warnings` does not deny. The note reports an unwind-table
    encoding limit of a large debug binary, not a defect in the code; a
    warning holding any other linker line still fails.
    """
    code = diagnostic.get("code")
    lint = code.get("code") if isinstance(code, dict) else None
    if diagnostic.get("level") != "warning" or lint != "linker_messages":
        return False
    text = str(diagnostic.get("message") or "").removeprefix("linker stderr: ")
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    return bool(lines) and all(
        "__eh_frame section too large" in line and "compact unwind" in line for line in lines
    )


if __name__ == "__main__":
    result = subprocess.run(
        sys.argv[1:],
        text=True,
        capture_output=True,
        env=cargo_diagnostic_env(),
    )
    sys.stderr.write(result.stderr)
    diagnostics = compiler_diagnostics(result.stdout, result.stderr)
    for message in diagnostics:
        if message not in result.stderr:
            print(message, file=sys.stderr)
    raise SystemExit(result.returncode or int(bool(diagnostics)))
