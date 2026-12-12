// The entry of the CLI stage's host (tests/cli.capnp): the self-hosted local
// entry unchanged, with the fake runner's object beside the host's own.
export * from "./worker-local.mjs";
export { default } from "./worker-local.mjs";
export { FakeRunner } from "./runner-harness.mjs";
