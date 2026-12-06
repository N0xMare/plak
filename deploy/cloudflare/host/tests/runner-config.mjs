// Fills this run's endpoint keys into the runner test configuration.
// Usage: runner-config.mjs <runner.capnp> <keys JSON>
import { readFileSync, writeFileSync } from "node:fs";

const [path, keys] = process.argv.slice(2);
let config = readFileSync(path, "utf8");
for (const [name, value] of Object.entries(JSON.parse(keys))) {
    if (!/^[A-Za-z0-9_-]+$/.test(value)) throw new Error("unexpected key text");
    config = config.replaceAll("@" + name + "@", value);
}
if (config.includes("@")) throw new Error("unsubstituted runner test key");
writeFileSync(path, config);
