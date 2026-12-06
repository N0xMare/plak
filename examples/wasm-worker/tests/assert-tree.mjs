import assert from "node:assert/strict";

export function assertTree(proof) {
    assert.deepEqual(proof.seeded, {
        revision: "9007199254740993", activation: "1", fence: "1",
        cursor: "9007199254740999", epoch: "0", epoch_tuple: "initial",
        mail: "fixture café", disposition: "queued", large_command_bytes: null,
        line: "01234567-89ab-cdef-0123-456789abcdef",
        placement: {runner_id: "runner-a", workspace: {root: "/checkout", cwd: "/checkout/subdir"}},
    });
    assert.deepEqual(proof.rolledBack, proof.seeded);
    assert.deepEqual(proof.alongside, proof.seeded);
    assert.deepEqual(proof.committed, {
        ...proof.seeded,
        revision: "9007199254740995", epoch: "1", epoch_tuple: "next", disposition: "steered", large_command_bytes: 3_000_000,
    });
    assert.equal(proof.stale, true);
    assert.equal(proof.injected, 1);
    assert.ok(proof.rollbacks >= 5);
    assert.deepEqual(proof.wide, {
        ...proof.committed, activation: "9007199254740994", fence: "9007199254740994",
    });
}
