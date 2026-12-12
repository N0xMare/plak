# Provenance: `codex-prompt` vendor snapshot

This directory is a reviewed, license-preserving copy of part of the base
instruction text the OpenAI Codex CLI sends its models. It exists so that the
Plakous Codex recommended profiles can carry Codex's own wording, byte for
byte, instead of a paraphrase: a frontier model tuned against these
instructions behaves measurably worse under a short substitute.

It is data, not a crate. Nothing here is compiled as a package; the facade's
prompt module reads the files with `include_str!` and pins their digests.

## Upstream identity

| Fact | Value |
| --- | --- |
| Repository | `https://github.com/openai/codex` |
| Revision | `b1a547b1f73ce86205d9222ac19cff334b3b7a2e` |
| Package version | `0.153.3` |
| License | Apache-2.0 (`LICENSE`, with upstream `NOTICE`) |

The earlier base and the vendored protocol crate pin the same revision. The
GPT-6 and GPT-6.3 bases and the model-visible Code Mode description are
refreshed separately.

## Files copied

| This package | Upstream path | Lines copied | Bytes | sha256 of the whole upstream file | sha256 of the vendored file |
| --- | --- | --- | --- | --- | --- |
| `prompt/01-identity.md` | `codex-rs/core/templates/model_instructions/gpt-5.2-codex_instructions_template.md` | 1-1 | 133 | `492a212d8a23be8b03c488177d8986f4db4ee54a34b2e8a60779e5e5c89a1b63` | `cbed1057f7d16e4d4865df0bee21f9bee892e65a4ed5a5202d5203b78458928a` |
| `prompt/02-technical-communication.md` | `codex-rs/core/gpt_5_2_prompt.md` | 13-15 | 404 | `415333a461404a790c981fb00a7b9dc73b1906d3f87133dc8afe7ed77e92bd67` | `9cfa98bb59a0cd783883f288f2d4abc7081266e5019ea8ec5ab5af5a6e59d610` |
| `prompt/03-working-with-the-user.md` | `codex-rs/core/templates/model_instructions/gpt-5.2-codex_instructions_template.md` | 5-36 | 3180 | `492a212d8a23be8b03c488177d8986f4db4ee54a34b2e8a60779e5e5c89a1b63` | `2f6714fe9712b63280d0835880662b1272674c84b304b6a705d627a6ba90c311` |
| `prompt/04-autonomy-and-persistence.md` | `codex-rs/core/gpt_5_2_prompt.md` | 29-32 | 795 | `415333a461404a790c981fb00a7b9dc73b1906d3f87133dc8afe7ed77e92bd67` | `5abf7c0ad0c8b34130c4ca8b292a130406bf463f268b9c080d4c1f7c2241fa3e` |
| `prompt/05-general-and-editing-constraints.md` | `codex-rs/core/templates/model_instructions/gpt-5.2-codex_instructions_template.md` | 38-55 | 2148 | `492a212d8a23be8b03c488177d8986f4db4ee54a34b2e8a60779e5e5c89a1b63` | `ab6934a2bbfae3990ef72aa7b888d4f387e3d760aa9f454d2f583ea8a31ce4c5` |

Each file is one contiguous upstream line range, copied with no edit inside
it: the copy keeps upstream's headings, its curly quotes, its non-breaking
hyphens and its trailing blank lines. The file names are this package's, and
the numeric prefix is the order the sections are joined in. 6660 bytes in
total, about 1665 tokens at the renderer's bytes/4 approximation.

The vendored digest is `sha256sum` of the file as it sits here. It is what a
re-vendor is checked against when the upstream checkout is not at hand: a
whole-file upstream digest cannot be reproduced from an excerpt, the vendored
digest can.

## Sections dropped, and why

| Upstream section | Where | Why it is not here |
| --- | --- | --- |
| `{{ personality }}` expansion (`templates/personalities/*.md`) | template line 3 | Persona prose — values, tone, escalation. Plakous ships no personality selector; the one paragraph that is about technical communication is copied instead, from `gpt_5_2_prompt.md`. |
| `## AGENTS.md spec` | `gpt_5_2_prompt.md` 17-27 | Plakous discovers and enrols instruction files itself (`prompts::instructions`) and states the rule in its own working agreements. |
| `## Responsiveness`, `## Planning`, `### Examples`, `## Task execution`, `## Validating your work`, `## Ambition vs. precision` | `gpt_5_2_prompt.md` 34-159 | Preamble-message and plan-narration mechanics tied to the Codex CLI's own channels and its `update_plan` cadence. Roughly 9 KB, and the footprint budget does not have room for them. |
| `## Plan tool` | template 57-63 | Plakous's plan tool owns its own description (spec 02 §6.3); a second, differently worded cadence would contradict it. |
| `## Special user requests` | template 64-68 | Names Codex CLI review affordances Plakous does not present. |
| `## Frontend tasks` | template 69-80 | Visual-design guidance with no bearing on the measured failure, and 1.1 KB of budget. |
| `# Tool Guidelines`, `## Shell commands`, `## apply_patch`, `## update_plan` | `gpt_5_2_prompt.md` 244-end | Tool descriptions. In Plakous the pack that owns a capability owns the text that explains it, and the Code Mode `exec`/`wait` descriptions already come from the same upstream revision. |

There is no `Using skills` section, no channel (`commentary` / `final`)
mechanics and no `Visualizations` section at this revision; nothing had to be
excised from inside a copied range to leave them out.

## Where the copy is not the truth

`05-general-and-editing-constraints.md` and `04-autonomy-and-persistence.md`
were written for a harness with a sandbox and an approval flow. Plakous has
neither, on any platform. The copied text is
not edited to say so. Instead the Plakous environment block, assembled after
the base in `prompts::plan::PromptPlan`, states the truth in Plakous's own
words (`identity::PLAK_PRODUCT_EXECUTION_POLICY`).

## Updating

Re-copy the same ranges from the new revision, recompute both digest columns
with `sha256sum`, update the table above, re-pin
`bases::codex_vendor::CODEX_VENDOR_PROMPT_PINS`, and regenerate the rendered
prompt goldens with
`PLAK_UPDATE_GOLDENS=1 cargo test -p plakd-core --lib hosted::agent::rendered_`. Any
movement in those pins is a change to model-visible wording and needs its own
review.

## GPT-6 family snapshot

The GPT-6 parity base is separately pinned to tag `rust-v0.173.0`
(annotated tag object `1920a2494b8717bb64337a9b49a3fac4af586109`), peeled
commit `fcff6f6317b59220fa4a928b10c8f75cc706960d` of `openai/codex`.
Source: `codex-rs/models-manager/models.json`, entry `slug == "gpt-6.2-sol"`,
`model_messages.instructions_template`. Apache-2.0; the LICENSE and NOTICE
in this directory apply. This does not move the Code Mode protocol pin.

The decoded UTF-8 source snapshot preserves every byte, including trailing
spaces and the final newline.

| File | Bytes | sha256 |
| --- | ---: | --- |
| `gpt6/direct.md` | 10752 | `1c5e9a6291e9308c616174fa0c57b573098d10c65ce8b47a21d780722276042a` |
| `gpt6/instructions-template.md` | 25959 | `aa47d2dee261594c4944241b646088730d74d87afa4da8d2da0554540a5e7623` |
| `gpt6/native-ptc.md` | 11171 | `3a0cb16910cd8598d415447655cd8875297b5e72482903c3fc8cdc0b24598b72` |

`native-ptc.md` is the approved Code Mode base; `direct.md` is its Direct
delta. Both trim upstream line-end spaces. The full source snapshot is not
sent to the model. Line numbers below refer to that snapshot.

### Selected ranges and recorded edits

Keep L1–L12, L25–L30, L32–L41, L43–L46, L53, L55–L61, L65–L67,
L70–L72, L75–L77, L92–L93, L96–L98, L101–L102, L104–L109, L112–L113,
L116, L118, L122, L127–L131, L141, L143–L147, L149–L152. Trim line-end
spaces and join retained paragraphs. Omitted material includes frontend,
visualizations, skills, Apps, Plugins, the remaining writing-style rules
(L13–L23), the compaction-context paragraph (L114), and wording about
unavailable approval and input mechanisms. The Coding Style list keeps
L96–L98 and L101–L102 and re-letters them (a) through (e).

- L39: remove the claim that earlier commentary is collapsed.
- L57: replace the skill reference with project instruction files.
- After L61: explain confirmation by its source, retaining the AGENTS.md
  example but not the automatic approval-review language of L63.
- After L109: say to finish independent work and ask in the final message
  with assumptions, instead of naming asynchronous question tools.
- L120–L126: describe terminal Markdown and standalone backticked files
  with optional 1-based lines instead of clickable links.
- L144–L145: condense the parallelism guidance into one bullet. Direct
  uses independent tool calls; Code Mode uses one exec with awaited calls.
- L150: remove `$CODEX_HOME`. Direct omits L151's JavaScript escaping bullet.

Append two authored editing/worktree bullets: use apply_patch except for generated
or multi-file replacements, preserve others' edits, prefer non-interactive git.
The authored Tools suffix names exec/wait and the compiled nested catalog on
Code Mode; on Direct it retains the first and last sentences of the existing
Direct tool paragraph (the apply_patch rule is already in the editing bullet).
The assembler omits the editing bullet when apply_patch is absent.

The environment tail still corrects sandbox and approval assumptions. The
Codex-family working agreements omit the no-narration and generic
parallelism sentences; the bases own that guidance. The Codex wake paragraph
omits "Never sleep-poll"; the wait paragraph is unchanged. Identity, topology,
assignment and enrolled project instructions remain separately owned.

Re-vendor by decoding that exact JSON member, checking the source digest,
reviewing the recorded edits, then updating the source/base pins in
`src/bases/codex.rs` and the rendered prompt pins. GPT-5.6 models retain the
earlier base, and the legacy variant retains its control base.

## GPT-6.3 snapshot

Models in the 6.3 family (version token `6.3` after `gpt-`), and models
outside every reviewed family, use a base derived from tag
`rust-v0.177.3` of `openai/codex`; `src/bases/codex.rs`
`codex_prompt_base` owns that choice and the reviewed model set. Source:
`codex-rs/models-manager/models.json`, entry `slug == "gpt-6.3-astra"`,
`model_messages.instructions_template`: 18,141 characters. A signed-in
0.177.1 client received the same digest on 2026-12-11. Apache-2.0; the
LICENSE and NOTICE in this directory apply. This does not move the Code Mode
protocol pin or the GPT-6 snapshot, which other `gpt-6` ids keep.

The decoded UTF-8 source snapshot preserves every byte, including line-end
spaces and the missing final newline.

| File | Bytes | sha256 |
| --- | ---: | --- |
| `gpt6.3/instructions-template.md` | 18161 | `6e6fec53f844610a8e2283eb363f6796ac96ae04a6ac9cdbaab04edc1b968655` |
| `gpt6.3/instructions.md` | 14837 | `be4dbbea68e4cabf224eddfa77e1bef4706859e0f3bea83211e170d1aef89f12` |

`instructions.md` is the base for both compositions. The source has no
composition-specific text, so there is no Direct or Code Mode variant: the
existing Plakous tool paragraph follows it after one blank line, the Direct
paragraph or the Code Mode paragraph with the compiled nested catalog, each
without its opening identity sentence, as on the earlier parity base. The
assembler drops that paragraph's apply_patch sentences when apply_patch is
absent. The full source snapshot is not sent to the model. Line numbers below
refer to it.

### Rule, kept ranges and removals

The derivation removes only what is specific to the Codex CLI or app and
that Plakous does not have by design. Everything else, including the writing
style rules, line-end spaces and headings, is as OpenAI wrote it, and no
authored guidance is added. The file adds a final newline, which the base
trims.

Keep L1–L22, L24–L30, L32–L54, L56–L82, L84–L90, L92–L94, L96–L100,
L103–L110, L112–L126, L128, L130 and L139–L141 unchanged. Remove L101–L102
and L131–L138 and L142–L145. Edit L23, L31, L55, L83, L91, L95, L111, L127
and L129 as follows:

- L23: remove "When the user asks you to wait or monitor through completion
  or if it's needed for a longer horizon task, you can sleep for as long as
  is required (even if longer than 60s) between checks." The sentences
  before it and "You don’t need to send updates while nothing has changed."
  stay. Plakous wakes the agent when its background commands finish and
  tells every model "Never sleep-poll", so the sentence describes a way of
  waiting Plakous replaces by design.
- L31: remove ", since they are collapsed when the final answer is shown to
  the user". No Plakous client collapses commentary.
- L55: remove "In PowerShell, aliases take precedence over functions."
  Plakous supports Linux and macOS only.
- L83: remove "memory" and "approval auto-review block" from the examples,
  joining the two that remain as "a SKILL.md or AGENTS.md", and remove the
  sentence about auto-review rejections. Plakous has no memory feature and
  no automatic approval review.
- L91: replace the paragraph on `send_message_to_user_async` and
  `request_user_input_async`, including its multiple-choice, waiting and
  timeout guidance for those tools, with the GPT-6 derivation's sentence:
  there is no mid-turn question tool, so finish independent work and ask in
  the final message, stating assumptions. Plakous presents neither tool.
- L95: change "you will still see all prior user requests" to "you will
  still see the most recent user requests". A Codex native successor keeps
  user messages newest-first within a 64,000-token budget, and the semantic
  fallback keeps the latest request and its steering verbatim and summarizes
  older ones (spec 01 §§10.1, 10.4).
- L101: remove the paragraph on using and preferring interactive
  visualizations. Plakous clients render no visualizations. The heading,
  L103 (tables and lists) and L105 (code-driven animation) stay.
- L111: remove "The location may be an absolute filesystem path, a short
  aliased path, or a non-filesystem reference that must be read using its
  indicated tool or provider." The Codex listing always gives `rN` aliased
  paths, never an absolute or non-filesystem location; the aliases sentence
  stays.
- L127: remove the environment-owned and orchestrator (`skills.list`,
  `skills.read`) mechanisms, keeping "filesystem skills should be read from
  the filesystem". Plakous lists only local filesystem skills.
- L129: remove the sentence on orchestrator resources and `skill://`
  identifiers.
- L131–L138, L143, L145: remove "Plugins and Apps", `ALL_TOOLS`,
  `list_mcp_resources`, browser and computer-use preference, and plugin and
  app tags. Plakous has no plugins, apps or connectors.

L141, with its "Decision Boundary" heading, stays where OpenAI put it and is
now the last section, directly before the tool paragraph. It applies to MCP
tools. Its heading is a second-level heading after "Using skills", because
the first-level heading above it was removed.

Plakous's separately owned blocks follow: the tool paragraph, the
environment tail, the working agreements, identity, topology, assignment,
enrolled project instructions and the skills listing. Two of them differ
under this base, and only under it:

- The working agreements keep "You may call independent presented tools
  together." The Codex-family set drops it because the earlier bases carry
  parallel-call guidance; this one carries none. The no-narration sentence
  stays omitted, since this base owns commentary.
- The Codex skills listing omits its "### How to use skills" block and
  keeps the roots table and the entries. This base carries Codex's own usage
  rules (L107–L129), which the block contradicted, and Codex renders the
  catalog the same way for this model: its `models.json` row sets
  `include_skills_usage_instructions: false`, and
  `codex-rs/ext/skills/src/render.rs` and `fragments.rs` at `rust-v0.177.3`
  then leave out the how-to. L109 names the "## Skills" and "### Available
  skills" headings the listing keeps, and L111 tells the model to expand an
  `rN` alias through the catalog's mapping, which the roots table still
  gives.

Re-vendor by decoding that exact JSON member, checking the source digest,
re-running the removals above, then updating the source, base and rendered
pins in `src/bases/codex/tests.rs`.

## Skills catalog

The Codex skills listing (`prompts::skills`, spec 02 §6.1) carries two string
constants from `codex-rs/ext/skills/src/catalog_prompt.rs` at the Code Mode
protocol revision `b1a547b1f73ce86205d9222ac19cff334b3b7a2e` (whole-file
sha256 `ba8bb4b4369301af0ad75c8762f01b3067a91942790c08e3bdeda55f13a7ebaa`),
byte for byte and unchanged at `rust-v0.163.0`. They are the host-filesystem
variants: Plakous lists only local skills, which Codex reads through its
shell, so the source-locator and `skills.read` variants would name tools that
are not presented.

| File | Upstream constant | Bytes | sha256 of the vendored file |
| --- | --- | ---: | --- |
| `skills/intro-host-aliases.txt` | `SKILLS_INTRO_WITH_HOST_ALIASES` | 261 | `1e24ced81a2ad9e9b1ae49124c2a7dbafce3d4bbdac215eab60e310811af0140` |
| `skills/how-to-use-host-aliases.txt` | `SKILLS_HOW_TO_USE_WITH_HOST_ALIASES` | 2531 | `a542ff08e01add3661080ddc80c5a0239cbfb15d4dceb85c73d800b5ed9e0547` |

The surrounding shape follows `catalog_prompt::render_available_skills_body`
and `fragments::AvailableSkillsInstructions` at that revision:
`<skills_instructions>`, `## Skills`, the intro, `### Skill roots` with one
`` - `rN` = `<root>` `` line per root, `### Available skills` with
`- <name>: <description> (file: rN/<name>/SKILL.md)` lines, `### How to use
skills` and the how-to. Plakous always uses the aliased form (one alias per
skill root) rather than choosing it by cost. These files are reference
snapshots: fresh sessions use a compact how-to with the same alias format,
and under the GPT-6.3 base no how-to at all (see "GPT-6.3 snapshot").
