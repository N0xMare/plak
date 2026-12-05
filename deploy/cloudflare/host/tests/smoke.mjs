import worker, {
    Home as WorkerHome, Tree as WorkerTree, Line as WorkerLine,
} from "./worker.mjs";
import { objectStub } from "./adapters.mjs";

// These fixture RPCs never ship in the Worker bundle.
function inspectable(Base) {
    return class extends Base {
        row() {
            const row = this.ctx.storage.sql.exec(
                "SELECT app, schema_revision AS revision, generation FROM cloud_admission"
            ).one();
            return {
                app: row.app,
                revision: new DataView(row.revision).getBigUint64(0),
                generation: new DataView(row.generation).getBigUint64(0),
            };
        }

        stageRevision(revision) {
            const bytes = new ArrayBuffer(8);
            new DataView(bytes).setBigUint64(0, revision);
            this.ctx.storage.transactionSync(() => {
                this.ctx.storage.sql.exec("UPDATE cloud_admission SET schema_revision = ?", bytes);
            });
        }
    };
}

export const Home = inspectable(WorkerHome);
export const Tree = inspectable(WorkerTree);
export const Line = inspectable(WorkerLine);

const stream = { src: "tree:test", dst: "line:test" };
const cases = [
    ["HOME", stub => stub.openWire({ principal: "test", exp: 0 })],
    ["TREE", stub => stub.attach({ conn: "test", node: "test", cursor: null })],
    ["LINE", stub => stub.deliver(stream, [])],
];

function check(condition, message) {
    if (!condition) throw new Error(message);
}

async function admitted(env, generation, revision, stageRevision) {
    for (const [name, rpc] of cases) {
        const stub = objectStub(env[name], "smoke");
        const reply = await stub.admission();
        check(reply.kind === "admitted" && reply.generation === generation, name + " admission");
        check(reply.revision === revision, name + " admitted revision");
        check((await rpc(stub)).kind === "unsupported", name + " stub");
        if (name === "HOME") {
            const admin = await stub.admin({ principal: "test", exp: 0 }, { kind: "getSettings" }, null);
            check(admin.kind === "unsupported", "Home admin stub");
        }
        check((await stub.admission()).generation === generation, name + " repeated admission lookup");
        const row = await stub.row();
        check(row.app === name.toLowerCase() && row.generation === generation &&
            row.revision === reply.revision, name + " persisted row");
        if (stageRevision !== undefined) await stub.stageRevision(stageRevision);
    }
}

export const initial = {
    async test(_ctrl, env) {
        check((await worker.fetch(new Request("https://host.invalid"), env)).status === 403,
            "unconfigured ingress must fail closed");
        await admitted(env, 1n, 1n);
    },
};

export const reopen = {
    async test(_ctrl, env) {
        await admitted(env, 2n, 1n, 2n);
    },
};


export const newer = {
    async test(_ctrl, env) {
        for (const [name, rpc] of cases) {
            const stub = objectStub(env[name], "smoke");
            const reply = await stub.admission();
            check(reply.kind === "retry_later" && reply.revision === reply.supportedRevision + 1n,
                name + " newer admission");
            check((await rpc(stub)).kind === "retry_later", name + " newer RPC admission");
            const row = await stub.row();
            check(row.generation === 2n && row.revision === reply.revision, name + " changed newer row");
        }
    },
};
