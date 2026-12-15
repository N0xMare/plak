# Prompt renders

Every route and composition gets one Plak base instruction. Lines derived from
the compiled tool surface follow it, then the identity tail and the agreement
paragraphs the node earned. The workspace's `AGENTS.md` files and its skills
listing come last, so the prefix before them stays cache-stable. Providers
differ only in mechanics: the wire protocol, cache keys, the Claude OAuth
identity blocks, and whether `exec` takes raw source or a JSON object.

## Check a prompt change

```text
just nextest -p plakous -E 'test(coding::tests)'
```

The coding matrix test compiles every protocol (Responses, Messages, Chat),
composition (Direct, `code-mode-js`, `code-mode-py`) and role (`mutate`,
`read_only`). It asserts invariants, not golden prose:

- every tool the instructions name is in the compiled surface;
- every parameter a tool description names is in that tool's schema;
- a `read_only` role compiles no mutating tool;
- Code Mode presents exactly `exec` and `wait`, and declares each nested tool
  with the type its output contract gives;
- the base stays at or under 350 approximate tokens and the Direct coding core
  at or under 1,600.

The hosted child prompts are checked by the `hosted::child_prompts::` tests of
`plakd-core`.

## Where to change what the model sees

| What the model sees | Where to change it |
| --- | --- |
| Base instruction and Code Mode lines | `crates/plakous/src/prompt_impl/bases/mod.rs` |
| Assembly order | `crates/plakous/src/prompt_impl/plan.rs` |
| Workspace / `You are {model}` / VCS / agreement paragraphs | `crates/plakous/src/prompt_impl/identity.rs` |
| Skills listing reader line | `crates/plakous/src/prompt_impl/skills/listing.rs` |
| `exec` and `wait` descriptions and nested declarations | `crates/plakous/src/codemode/presentation/` |
| Coding tool descriptions | `crates/plakous/src/packs/files/text.rs` and `crates/plakous/src/packs/process/text.rs` |
| Spawn, mail, wait, submit, merge, discard | `crates/hosting/plakd-core/src/orchestration/tree/text/mod.rs`, with the tool schemas in `crates/hosting/plakd-core/src/orchestration/tree/tool_surface.rs` |
| Child Start / reminder / force | `crates/hosting/plakd-core/src/hosted/child_prompts.rs` |
