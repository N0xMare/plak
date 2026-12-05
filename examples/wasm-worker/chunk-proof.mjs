const require = (condition, message) => {
    if (!condition) throw new Error(message);
};

function write(sql, statement, ...bindings) {
    for (const _ of sql.exec(statement, ...bindings).raw()) { /* drain */ }
}

export async function checkChunks(sql, run) {
    const {locator} = await run("chunk-seed");
    const {kind, codec, digest, byte_len: total} = sql.exec(
        "SELECT kind,codec,digest,byte_len FROM runtime_objects ORDER BY byte_len DESC LIMIT 1"
    ).one();
    const address = [kind, codec, digest];
    const object = "kind=? AND codec=? AND digest=?";
    const {count, size, maximum} = sql.exec(
        "SELECT count(*) AS count,sum(length(bytes)) AS size,max(length(bytes)) AS maximum " +
        "FROM runtime_object_chunks WHERE " + object, ...address
    ).one();
    require(total > 8 * 1024 * 1024 && total === size && count > 1 && maximum < 2_000_000,
        "large object did not publish as bounded chunks");
    const read = async expected => require((await run("chunk-read", locator)).quiescent === expected,
        "chunk integrity did not match the retained bytes");
    await read(true);

    const first = object + " AND position=0";
    const {bytes} = sql.exec("SELECT bytes FROM runtime_object_chunks WHERE " + first, ...address).one();
    write(sql, "DELETE FROM runtime_object_chunks WHERE " + first, ...address);
    try {
        await read(false);
    } finally {
        write(sql, "INSERT INTO runtime_object_chunks VALUES(?,?,?,0,?)", ...address, bytes);
    }
    write(sql, "UPDATE runtime_object_chunks SET bytes=zeroblob(length(bytes)) WHERE " + first, ...address);
    try {
        await read(false);
    } finally {
        write(sql, "UPDATE runtime_object_chunks SET bytes=? WHERE " + first, bytes, ...address);
    }
    write(sql, "INSERT INTO runtime_object_chunks VALUES(?,?,?,?,zeroblob(1))", ...address, count);
    try {
        await read(false);
    } finally {
        write(sql, "DELETE FROM runtime_object_chunks WHERE " + object + " AND position=?", ...address, count);
    }

    // An unowned address is never accepted as a published object. Enough
    // orphan rows to cross a reclaim batch must leave the live data untouched.
    for (let position = 0; position < 17; position++) {
        write(sql, "INSERT INTO runtime_object_chunks VALUES(?,?,zeroblob(32),?,zeroblob(3))",
            kind, codec, position);
    }
    const accounted = () => sql.exec("SELECT object_bytes AS bytes FROM store_meta").one().bytes;
    const retainedBytes = accounted();
    const reclaimed = await run("chunk-reclaim");
    require(reclaimed.objects === 0 && reclaimed.bytes === 51, "orphan reclaim miscounted chunks");
    require(sql.exec("SELECT count(*) AS n FROM runtime_object_chunks WHERE digest=zeroblob(32)").one().n === 0,
        "orphan reclaim did not drain the queue");
    require(accounted() === retainedBytes, "orphan reclaim changed logical object usage");
    await read(true);
    return {chunkCount: count, objectBytes: total, orphanBytes: reclaimed.bytes};
}

export function fillOrdinaryBudget(sql, statement, bindings, threshold) {
    if (threshold === undefined || !statement.startsWith("INSERT INTO session_feed")) return false;
    const record = JSON.parse(new TextDecoder().decode(bindings[5])).record;
    if (!record.facts.some(({operation_advanced: op}) =>
        op?.state === "dispatched" && op.kind.provider_attempt)) return false;
    // Inject the accounted pressure only after ordinary admission of the
    // attempt. The next real commit must settle from the separate reserve.
    write(sql, "UPDATE store_meta SET object_bytes=? WHERE id=1", threshold);
    return true;
}
