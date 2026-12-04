# Same-key predecessor reopen fixture

This store was written by the predecessor commit pinned in `manifest.json`
(`source_commit`), at the current runtime schema and epoch. Its nineteen
synthetic sessions are the release-binding producer's cases: native Direct
roots and leaves for each provider; OpenAI API Direct, native Code Mode,
js-ptc and py-ptc roots and leaves; and production native Code Mode, Claude
js-ptc and py-ptc, and Codex js-ptc and py-ptc roots. The predecessor's own
builders created and released them; no row was edited afterwards. Nothing
dispatched a model or a tool, and the store holds no credentials or user data.

`predecessor_sealed_sessions_reopen_exactly` opens every case with this build,
as a same-key production restart would, and requires the recorded selected and
effective configuration and plan. The Codex cases pin the process schemas that
build presented, so they exercise exact reconstruction of sealed Codex
projections. Production cases use the immutable never-invoked worker at
`/tmp/plakous-binding-fixture-v1/never-invoked-worker`; the test is Linux-only.

Regenerate only for a new predecessor, never to make a failing reopen pass.
From a detached worktree of the predecessor commit, with its own target
directory, copy in this checkout's `tools/dev/fixtures/previous_release.rs`
(as `current_bindings.py` does) and
`crates/hosting/plakd-core/src/hosted/agent/tests/production_predecessor.rs`,
run the ignored `generate_previous_release_bindings` test with
`PLAK_BINDING_FIXTURE_OUTPUT` and `PLAK_BINDING_SOURCE_COMMIT` set, then copy
the store here with an SQLite backup whose connections are explicitly closed,
record its SHA-256 in the manifest, and update the commit pin in the test.
