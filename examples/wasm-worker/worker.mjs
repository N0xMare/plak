import init, { run_durable, run_proof } from "./plakous_wasm_worker.js";
import wasm from "./plakous_wasm_worker_bg.wasm";
import { sqlHost } from "./sql.mjs";

export default {
    async fetch(request, env) {
        const url = new URL(request.url);
        if (env.OFFLINE_PROOF !== "enabled") {
            return new Response(null, { status: 404 });
        }
        if (url.pathname === "/durable" && env.SESSIONS) {
            const name = url.searchParams.get("stage") === "stale" ? "stale" : "session";
            return env.SESSIONS.get(env.SESSIONS.idFromName(name)).fetch(request);
        }
        if (url.pathname !== "/proof") {
            return new Response(null, { status: 404 });
        }
        try {
            await init({module_or_path: wasm});
            return new Response(await run_proof(), { headers: { "content-type": "application/json" } });
        } catch (error) {
            return new Response(String(error), { status: typeof error === "string" ? 500 : 503 });
        }
    },
};

export class DurableSessionProof {
    constructor(state) {
        this.storage = state.storage;
    }

    async fetch(request) {
        await init({module_or_path: wasm});
        const query = new URL(request.url).searchParams;
        const stage = query.get("stage");
        const {sql} = this.storage;
        let injectedCheckpointFailures = 0;
        const {host, metrics} = sqlHost(this.storage, statement => {
            if (stage === "rollback" && statement.startsWith("INSERT INTO checkpoints")) {
                injectedCheckpointFailures++;
                throw new Error("injected checkpoint write failure");
            }
        }, stage === "create");
        try {
            const result = JSON.parse(await run_durable(host, stage, query.get("locator") ?? undefined));
            if (stage === "rollback") {
                if (injectedCheckpointFailures === 0) throw new Error("checkpoint rollback cut was not reached");
                for (const table of ["sessions", "branches", "runtime_objects", "checkpoints", "create_receipts", "session_feed"]) {
                    if (sql.exec("SELECT count(*) AS count FROM " + table).one().count !== 0) {
                        throw new Error("rollback published rows in " + table);
                    }
                }
            }
            if (stage === "stale" && sql.exec("SELECT count(*) AS count FROM branches WHERE active_owner IS NOT NULL").one().count !== 1) {
                throw new Error("stale release changed the active lease");
            }
            if (stage === "create" && [...sql.exec(`
                SELECT 1 FROM commit_receipts c
                JOIN session_feed f ON f.session_id=c.session_id AND f.checkpoint_id=c.checkpoint_id
                GROUP BY c.checkpoint_id HAVING count(*)>1 LIMIT 1
            `)].length !== 0) {
                throw new Error("receipt recovery duplicated a checkpoint's feed publication");
            }
            return Response.json({...result, ...metrics, injectedCheckpointFailures, bytes: sql.databaseSize});
        } catch (error) {
            return new Response(String(error), {status: 500});
        }
    }
}
