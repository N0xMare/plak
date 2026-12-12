// The entry of the CLI stage's host (tests/cli.capnp): the self-hosted local
// entry unchanged, with the fake runner's object beside the host's own.
import { FakeRunner as Fixture } from "./runner-harness.mjs";

export * from "./worker-local.mjs";
export { default } from "./worker-local.mjs";

/** How often the started runner wakes its object. */
const KEEP_ALIVE_MS = 10_000;

// workerd evicts an object about 70 seconds after its last event, which
// closes the fake runner's relay socket. A started runner keeps an alarm due
// so it stays paired while the command line idles between turns.
export class FakeRunner extends Fixture {
    async start() {
        const started = await super.start();
        await this.ctx.storage.setAlarm(Date.now() + KEEP_ALIVE_MS);
        return started;
    }

    async alarm() {
        await this.ctx.storage.setAlarm(Date.now() + KEEP_ALIVE_MS);
    }
}
