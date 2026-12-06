import { DurableProof, gateway_version, initSync, run_gateway_proof, run_proof } from "./plakous_wasm_worker.js";
import wasm from "./plakous_wasm_worker_bg.wasm";
import { sqlHost } from "./sql.mjs";
import { checkChunks, fillOrdinaryBudget } from "./chunk-proof.mjs";
import { installGatewayBinding } from "./gateway.mjs";

let gatewayInstalled = false;

export default {
    async fetch(request, env) {
        const url = new URL(request.url);
        if (env.OFFLINE_PROOF !== "enabled") {
            return new Response(null, { status: 404 });
        }
        if (url.pathname === "/durable" && env.SESSIONS) {
            const stage = url.searchParams.get("stage");
            const name = stage?.startsWith("line-") ? "line:" + url.searchParams.get("line") :
                stage === "recover" ? "interrupt" :
                stage === "create" || stage === "reopen" ? "session" : stage;
            return env.SESSIONS.get(env.SESSIONS.idFromName(name)).fetch(request);
        }
        const path = url.pathname;
        if (!["/proof", "/gateway-proof"].includes(path)) {
            return new Response(null, { status: 404 });
        }
        try {
            initSync({module: wasm});
            if (path === "/gateway-proof") {
                if (!gatewayInstalled) {
                    installGatewayBinding(env.GATEWAY);
                    gatewayInstalled = true;
                }
                const key = "offline-gateway-fixture";
                const version = await gateway_version(key);
                await run_gateway_proof(key);
                return Response.json({ version, relayed: true });
            }
            return new Response(await run_proof(), { headers: { "content-type": "application/json" } });
        } catch (error) {
            return new Response(String(error), { status: typeof error === "string" ? 500 : 503 });
        }
    },
};

export class DurableSessionProof {
    constructor(state) {
        this.storage = state.storage;
        this.state = state;
        this.injectedCheckpointFailures = 0;
        const {host, metrics} = sqlHost(this.storage, (statement, bindings) => {
            if (this.stage === "rollback" && statement.startsWith("INSERT INTO checkpoints")) {
                this.injectedCheckpointFailures++;
                throw new Error("injected checkpoint write failure");
            }
            if (this.stage === "settlement" && fillOrdinaryBudget(
                this.storage.sql, statement, bindings, this.threshold
            )) {
                this.threshold = undefined;
                this.saturated = true;
            }
        }, () => this.stage === "create");
        this.metrics = metrics;
        this.host = host;
    }

    async fetch(request) {
        const query = new URL(request.url).searchParams;
        const stage = query.get("stage");
        const {sql} = this.storage;
        if (this.stage !== undefined) return new Response(null, {status: 409});
        this.stage = stage;
        try {
            this.ready ??= this.state.blockConcurrencyWhile(async () => {
                initSync({module: wasm});
                return new DurableProof(this.host, query.get("seed") ?? undefined);
            }).catch(error => {
                this.ready = undefined;
                throw error;
            });
            const proof = await this.ready;
            if (stage?.startsWith("line-")) {
                const report = JSON.parse(await proof.run_line(stage.slice(5), await request.text()));
                return Response.json(report);
            }
            const run = async (stage, locator) => JSON.parse(await proof.run(stage, locator));
            if (stage === "chunks") {
                return Response.json(await checkChunks(sql, run));
            }
            if (stage === "settlement") {
                this.threshold = (await run("limits")).ordinary;
            }
            const result = await run(stage, query.get("locator") ?? undefined);
            if (stage === "settlement" && !this.saturated) throw new Error("settlement pressure cut was not reached");
            if (stage === "rollback") {
                if (this.injectedCheckpointFailures === 0) throw new Error("checkpoint rollback cut was not reached");
                for (const table of ["sessions", "branches", "runtime_objects", "runtime_object_chunks", "checkpoints", "create_receipts", "session_feed"]) {
                    if (sql.exec("SELECT count(*) AS count FROM " + table).one().count !== 0) {
                        throw new Error("rollback published rows in " + table);
                    }
                }
            }
            if (stage === "interrupt" && sql.exec("SELECT count(*) AS count FROM branches WHERE active_owner IS NOT NULL").one().count !== 1) {
                throw new Error("interruption did not leave an unreleased lease");
            }
            if (stage === "interrupt" || stage === "recover") {
                result.fence = sql.exec("SELECT hex(last_fence) AS fence FROM branches").one().fence;
            }
            if (stage === "create" && [...sql.exec(`
                SELECT 1 FROM commit_receipts c
                JOIN session_feed f ON f.session_id=c.session_id AND f.checkpoint_id=c.checkpoint_id
                GROUP BY c.checkpoint_id HAVING count(*)>1 LIMIT 1
            `)].length !== 0) {
                throw new Error("receipt recovery duplicated a checkpoint's feed publication");
            }
            return Response.json({...result, ...this.metrics,
                injectedCheckpointFailures: this.injectedCheckpointFailures, bytes: sql.databaseSize});
        } catch (error) {
            return new Response(String(error), {status: 500});
        } finally {
            this.stage = undefined;
        }
    }
}
