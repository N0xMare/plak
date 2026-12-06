import assert from "node:assert/strict";

// Each phase runs against fresh object instances with only durable SQL retained.
export async function checkLine(phase) {
    const {locator, genesis} = await phase(async (run, counts) => {
        const imported = await run("source", "import");
        if (counts) assert.equal((await counts()).requests, 1);
        return imported;
    });
    assert.notEqual(locator, genesis);
    const exported = await phase(async (run) => {
        assert.deepEqual(await run("source", "accepted-import"), {genesis});
        assert.deepEqual(await run("source", "export-stale", genesis), {refused: true});
        const history = await run("source", "export", locator);
        assert.deepEqual(history.history.named, {imported: {value: 42}});
        assert.ok(history.history.segments.length > 0);
        const prune = await run("source", "prune", locator);
        assert.ok(prune.removed > 0);
        assert.equal(prune.prunes.length, 1);
        return {history, horizons: prune.prunes};
    });
    const {history, seed} = exported.history;
    const archiveInput = {locator, revision: 0};
    const archive = await phase(async (run) => {
        assert.deepEqual(await run("source", "export", locator), exported.history);
        assert.deepEqual(await run("source", "prune", locator), {removed: 0, prunes: exported.horizons});
        const reclaimed = await run("source", "reclaim");
        assert.ok(reclaimed.objects > 0 && reclaimed.bytes > 0);
        assert.deepEqual(await run("source", "export", locator), exported.history);
        // The trusted caller records the seed before the destination gets history.
        assert.deepEqual(await run("target", "reserve", null, seed), {reserved: true});
        return run("source", "archive", archiveInput);
    });
    assert.equal(archive.after, archive.before + 1);
    const deleteInput = {locator, revision: archive.after};
    const {seeded, deleted} = await phase(async (run) => {
        assert.deepEqual(await run("source", "archive", archiveInput), archive);
        assert.deepEqual(await run("target", "seed", {...history, locator: genesis}), {refused: true});
        assert.deepEqual(await run("target", "seed", {...history, named: {imported: {value: 43}}}), {refused: true});
        assert.deepEqual(await run("target", "wrong-operation", history), {refused: true});
        assert.deepEqual(await run("target", "validate-replay", history), {refused: true});
        assert.deepEqual(await run("target", "unseeded", history), {refused: true});
        return {
            seeded: await run("target", "seed", history),
            deleted: await run("source", "delete", deleteInput),
        };
    });
    assert.equal(seeded.created, 1);
    assert.notEqual(seeded.locator, locator);
    assert.ok(deleted.removed > 0);
    await phase(async (run, counts) => {
        assert.deepEqual(await run("target", "seed", history), seeded);
        assert.deepEqual(await run("source", "recover-delete", deleteInput), deleted);
        assert.deepEqual(await run("source", "delete", deleteInput), deleted);
        const reclaimed = await run("source", "reclaim");
        assert.ok(reclaimed.objects > 0 && reclaimed.bytes > 0);
        if (counts) assert.equal((await counts()).requests, 0);
    });
}
