"""Select disjoint install shards and verify complete exact-tree evidence."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess

from nextest_layout import install_catalog, union

SHARDS = ("restart", "retirement", "indexed")
FAMILIES = {
    "restart": ("restart", "predecessor", "runner-startup", "wire-restart-switch"),
    "retirement": ("ledger-retirement", "image-residency"),
}
TARGET = "x86_64-unknown-linux-musl"
PIN_PATH = "bin/plakd/install-predecessor"
CUT_PIN_PATH = "bin/plakd/store-cut-source"
IMAGE_ID = r"[0-9a-f]{40}:[0-9a-f]{64}"
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
PASS = re.compile(r"^\s*PASS\s+\[\s*[\d.]+s\]\s+(.+)$", re.M)
SUMMARY = re.compile(r"^\s*Summary\s+\[\s*[\d.]+s\]\s+(\d+) tests? run: (\d+) passed(.*)$", re.M)


def selector(shard, catalog):
    if shard not in SHARDS:
        raise ValueError(f"unknown install shard: {shard}")
    selected = []
    for name in SHARDS:
        excluded = f"not ({union(selected)})" if selected else "all()"
        if name not in FAMILIES:
            return excluded
        filters = [catalog[family]["filter"] for family in FAMILIES[name]]
        if name == shard:
            return f"({union(filters)}) & ({excluded})"
        selected.extend(filters)


def inventory(text):
    (encoded,) = re.findall(r"^== install inventory: (.+)$", text, re.M)
    suites = json.loads(encoded)["rust-suites"]
    tests = set()
    for suite in suites.values():
        for name, case in suite.get("testcases", {}).items():
            if case["filter-match"]["status"] == "matches" and case["ignored"] is False:
                tests.add(f"{suite['binary-id']} {name}")
    if not tests:
        raise ValueError("install inventory has no runnable tests")
    return tests


def read_log(path, commit, tree, group, shard=""):
    raw = path.read_bytes()
    text = ANSI.sub("", raw.decode("utf-8"))
    partition = "" if group == "install-restart-smoke" else shard
    stamp = f"FANOUT START {commit} {tree} {group} {partition}"
    if (
        not text.startswith(stamp + "\n")
        or text.splitlines()[-1] != "FANOUT EXIT 0"
        or not re.search(rf"^FANOUT SUPPLEMENT {group} \d+ 0$", text, re.M)
        or f"FANOUT TARGET {TARGET}\n" not in text
        or "== ok: steps gate passed ==\n" not in text
        or re.search(r"^== (?:skipped:|failed groups:)", text, re.M)
    ):
        raise ValueError(f"{path}: missing exact passing gate")
    tests = PASS.findall(text)
    summaries = SUMMARY.findall(text)
    if len(summaries) != 1 or summaries[0][:2] != (str(len(tests)),) * 2 or not tests:
        raise ValueError(f"{path}: missing complete passing nextest summary")
    if len(set(tests)) != len(tests):
        raise ValueError(f"{path}: duplicate passing test")
    if re.search(r"\b(?:failed|timed out|flaky)\b", summaries[0][2]):
        raise ValueError(f"{path}: unclean nextest result")
    row = {"sha256": hashlib.sha256(raw).hexdigest(), "tests": len(tests)}
    if shard:
        ((predecessor, store_cut),) = re.findall(
            rf"^== install shard: {shard} predecessor=({IMAGE_ID}) store-cut=({IMAGE_ID}) ==$",
            text,
            re.M,
        )
        if re.findall(r"^== group: (tests-\w+) ==$", text, re.M) != ["tests-install"]:
            raise ValueError(f"{path}: did not run the install profile")
        row["predecessor"] = predecessor
        row["store_cut_source"] = store_cut
    else:
        if (
            re.findall(r"^== group: ([\w-]+) ==$", text, re.M)
            != ["builds", "rustdoc", "test-build", "tooling", "tests-parallel"]
            or "batch test scope:" in text
        ):
            raise ValueError(f"{path}: missing full-scope install preparation")
        return row, inventory(text)
    return row, set(tests)


def verify(commit, tree, predecessor, store_cut, preflight, logs):
    if set(logs) != set(SHARDS):
        raise ValueError("install evidence needs each shard exactly once")
    preparation, expected = read_log(preflight, commit, tree, "install-preflight")
    seen, images, cut_images, rows = set(), set(), set(), {}
    for shard in SHARDS:
        row, tests = read_log(logs[shard], commit, tree, "install", shard)
        if seen & tests:
            raise ValueError(f"{shard}: overlaps a prior install shard")
        seen.update(tests)
        images.add(row.pop("predecessor"))
        cut_images.add(row.pop("store_cut_source"))
        rows[shard] = row
    if len(images) != 1 or not next(iter(images)).startswith(predecessor + ":"):
        raise ValueError("install shards did not share the pinned predecessor images")
    if len(cut_images) != 1 or not next(iter(cut_images)).startswith(store_cut + ":"):
        raise ValueError("install shards did not share the pinned store-cut source images")
    if seen != expected:
        raise ValueError(
            f"install inventory mismatch: missing={sorted(expected - seen)[:8]}, "
            f"unexpected={sorted(seen - expected)[:8]}"
        )
    return dict(
        kind="merged-install",
        commit=commit,
        tree=tree,
        target=TARGET,
        predecessor=images.pop(),
        store_cut_source=cut_images.pop(),
        preparation=preparation,
        shards=rows,
        tests=len(seen),
    )


def git(*argv):
    return subprocess.check_output(["git", *argv], text=True).strip()


def pinned_predecessor(commit):
    # Read the tracked target, not the bytes of the .config symlink.
    return revision_pin(commit, PIN_PATH)


def revision_pin(commit, path):
    pin = git("show", f"{commit}:{path}")
    if not re.fullmatch(r"[0-9a-f]{40}", pin):
        raise ValueError(f"invalid image revision pin: {path}")
    return pin


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    choose = commands.add_parser("filter")
    choose.add_argument("shard", choices=SHARDS)
    image = commands.add_parser("predecessor")
    image.add_argument("manifest", type=Path)
    merge = commands.add_parser("verify")
    merge.add_argument("commit")
    merge.add_argument("preflight", type=Path)
    merge.add_argument("logs", nargs="+", metavar="SHARD=LOG")
    smoke = commands.add_parser("smoke")
    smoke.add_argument("commit")
    smoke.add_argument("log", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "filter":
            print(selector(args.shard, install_catalog()))
        elif args.command == "predecessor":
            data = args.manifest.read_bytes()
            print(f"{json.loads(data)['revision']}:{hashlib.sha256(data).hexdigest()}")
        else:
            commit = git("rev-parse", "--verify", "--end-of-options", f"{args.commit}^{{commit}}")
            tree = git("rev-parse", f"{commit}^{{tree}}")
            pin = pinned_predecessor(commit)
            cut_pin = revision_pin(commit, CUT_PIN_PATH)
            if args.command == "smoke":
                row, _ = read_log(args.log, commit, tree, "install-restart-smoke", "restart")
                if not row["predecessor"].startswith(pin + ":"):
                    raise ValueError("install smoke did not use the pinned predecessor")
                if not row["store_cut_source"].startswith(cut_pin + ":"):
                    raise ValueError("install smoke did not use the pinned store-cut source")
                return
            logs = {}
            for entry in args.logs:
                name, path = entry.split("=", 1)
                if name in logs:
                    raise ValueError(f"duplicate shard: {name}")
                logs[name] = Path(path)
            print(json.dumps(verify(commit, tree, pin, cut_pin, args.preflight, logs), indent=2))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
