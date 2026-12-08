# Prompt render and pin tests, and native request captures. Runs from the
# repository root.
set shell := ["bash", "-eu", "-o", "pipefail", "-c"]
set working-directory := '../..'

# The prompt modules own their renders and sha256 pin tables in code: the
# facade's `prompt_impl` and the hosted child prompts. Each package runs
# separately with `--no-tests=fail`, so a filter that matches nothing fails.
[doc("run the facade and hosted child prompt render tests; fails when a filter matches none")]
render:
    just --justfile "{{justfile()}}" nextest run -p plakous --lib --no-tests=fail -E 'test(/^prompt_impl::/)'
    just --justfile "{{justfile()}}" nextest run -p plakd-core --lib --no-tests=fail -E 'test(/^hosted::child_prompts::/)'

# A drifted pin fails and names its id and new digest for re-pinning.
[doc("check every prompt pin table; a drifted pin fails with its new digest")]
pins:
    just --justfile "{{justfile()}}" nextest run -p plakous --lib --no-tests=fail -E 'test(/^prompt_impl::pins::/)'
    just --justfile "{{justfile()}}" nextest run -p plakd-core --lib --no-tests=fail -E 'test(=hosted::child_prompts::tests::child_prompt_pins_match_unchanged_text)'

# Capture native request shapes into target/prompt-captures/native/.
# Local mock responses; not live provider qualification.
[doc("capture native request shapes with local mock responses")]
native-compare *ARGS:
    tools/prompts/native_compare_prompts.py {{ARGS}}
