"""Record upstream release evidence and enforce the offline pre-tag check."""

import argparse
import json
import re
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, date, datetime, timedelta
from email.utils import parsedate_to_datetime
from pathlib import Path
from urllib.parse import quote
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "tools/dev/upstream-references.json"
SNAPSHOT = ROOT / "tools/release/upstream-snapshot.json"
OUTPUT = ROOT / "target/upstream-currency"
REVIEW_GRACE = timedelta(days=7)
VERSION = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
GROK_ARTIFACTS = "https://storage.googleapis.com/grok-build-public-artifacts/cli"


def load(path):
    return json.loads(path.read_text())


def instant(value):
    parsed = datetime.fromisoformat(value)
    if parsed.tzinfo is None:
        raise ValueError(f"timestamp has no offset: {value}")
    return parsed.astimezone(UTC)


def version_key(value):
    if not re.fullmatch(VERSION, value):
        raise ValueError(f"not a stable version: {value}")
    return tuple(map(int, value.split(".")))


def release(version, published):
    version_key(version)
    return {"version": version, "published_at": instant(published).isoformat()}


def request(url, method="GET"):
    return urlopen(
        Request(url, method=method, headers={"User-Agent": "plakous-upstream-currency"}),
        timeout=20,
    )


def get_json(url):
    with request(url) as response:
        return json.load(response)


def npm_releases(doc):
    latest = version_key(doc["dist-tags"]["latest"])
    return [
        release(version, doc["time"][version])
        for version in doc["versions"]
        if re.fullmatch(VERSION, version) and version_key(version) <= latest
    ]


def github_releases(doc, prefix):
    rows = []
    for item in doc:
        tag = item["tag_name"]
        if item["draft"] or item["prerelease"] or not tag.startswith(prefix):
            continue
        version = tag.removeprefix(prefix)
        if re.fullmatch(VERSION, version):
            rows.append(release(version, item["published_at"]))
    return rows


def newest(rows, cutoff):
    eligible = (row for row in rows if instant(row["published_at"]) <= cutoff)
    return max(eligible, key=lambda row: version_key(row["version"]), default=None)


def compact(rows, observed):
    anchor = newest(rows, observed - REVIEW_GRACE)
    return sorted(
        [
            row
            for row in rows
            if row == anchor or observed - REVIEW_GRACE < instant(row["published_at"]) <= observed
        ],
        key=lambda row: version_key(row["version"]),
        reverse=True,
    )


def fetch(ref, observed):
    source = ref["source"]
    pinned = ref["version"]
    if source["kind"] == "npm":
        rows = npm_releases(
            get_json(f"https://registry.npmjs.org/{quote(source['package'], safe='@')}")
        )
        pinned_row = next((row for row in rows if row["version"] == pinned), None)
    elif source["kind"] == "github":
        base = f"https://api.github.com/repos/{source['repo']}/releases"
        prefix = source["tag_prefix"]
        rows = []
        # The releases API includes prereleases. Walk back to a stable anchor
        # at or before the cutoff instead of treating /latest as history.
        for page in range(1, 11):
            doc = get_json(f"{base}?per_page=50&page={page}")
            rows.extend(github_releases(doc, prefix))
            if len(doc) < 50 or newest(rows, observed - REVIEW_GRACE):
                break
        pinned_row = next((row for row in rows if row["version"] == pinned), None)
        if pinned_row is None:
            doc = get_json(f"{base}/tags/{prefix}{pinned}")
            pinned_row = github_releases([doc], prefix)[0]
    elif source["kind"] == "grok-channel":
        # The public artifact service exposes only the current stable pointer,
        # not channel history. Its modification time dates promotion to stable.
        with request(source["stable_url"]) as response:
            stable = response.read().decode().strip()
            promoted = parsedate_to_datetime(response.headers["Last-Modified"])
        rows = [release(stable, promoted.isoformat())]
        with request(f"{GROK_ARTIFACTS}/grok-{pinned}-linux-x86_64", method="HEAD") as response:
            artifact = parsedate_to_datetime(response.headers["Last-Modified"])
        pinned_row = release(pinned, artifact.isoformat())
    else:
        raise ValueError(f"unknown release source: {source['kind']}")
    latest = newest(rows, observed)
    if latest is None or pinned_row is None:
        raise ValueError("missing stable release or pinned version metadata")
    return latest, pinned_row, compact(rows, observed)


def binding_value(binding):
    path, selector = binding["file"], binding["selector"]
    if path.endswith(".json"):
        return load(ROOT / path)[selector]
    if path.endswith(".toml"):
        value = tomllib.loads((ROOT / path).read_text())
        for key in selector.split("."):
            value = value[key]
        return value
    body = (ROOT / path).read_text()
    if selector.startswith("const "):
        name = re.escape(selector.removeprefix("const "))
        match = re.search(rf'\bconst {name}: [^=\n]+?\s*=\s*(?:"([^"]+)"|([\d_]+))\s*;', body)
        if match:
            return match[1] if match[1] is not None else int(match[2].replace("_", ""))
    else:
        suffix = binding["suffix"]
        matching = [
            line
            for line in body.splitlines()
            if line.startswith(selector) and line.endswith(suffix)
        ]
        if len(matching) == 1:
            return matching[0].removeprefix(selector).removesuffix(suffix)
    raise ValueError(f"cannot read binding {path}: {selector}")


def binding_errors(manifest):
    for name, ref in manifest.items():
        if not ref["provenance"].strip() or not ref["bindings"]:
            yield f"{name}: upstream reference has no provenance or code bindings"
        for binding in ref["bindings"]:
            expected = binding.get("value", ref["version"])
            if binding_value(binding) != expected:
                yield f"{name}: {binding['selector']} disagrees with the manifest"


def verify(manifest, snapshot, tag_at):
    observed = instant(snapshot["observed_at"])
    cutoff = tag_at - REVIEW_GRACE
    if not cutoff <= observed <= tag_at:
        return ["snapshot does not cover the release cutoff; rerun just upstream check"]
    if set(manifest) != set(snapshot["verticals"]):
        return ["snapshot does not cover exactly the enrolled verticals"]
    errors = []
    for name, ref in manifest.items():
        evidence = snapshot["verticals"][name]
        if ref["source"] != evidence["source"]:
            errors.append(f"{name}: snapshot source disagrees with the manifest")
            continue
        rows = evidence["releases"]
        if any(instant(row["published_at"]) > observed for row in rows):
            errors.append(f"{name}: snapshot contains a release after it was observed")
            continue
        required = newest(rows, cutoff)
        if required is None:
            # A channel without history can still prove the stronger condition:
            # the review covers the current stable release, not just the cutoff.
            required = newest(rows, observed) if ref["source"]["kind"] == "grok-channel" else None
            if required is None:
                errors.append(f"{name}: snapshot cannot establish a stable release at the cutoff")
                continue
        required_version = required["version"]
        reviewed_at = date.fromisoformat(ref["reviewed_at"])
        published = instant(required["published_at"]).date()
        pinned = next((row for row in rows if row["version"] == ref["version"]), None)
        if (
            pinned is not None
            and version_key(ref["version"]) >= version_key(required_version)
            and instant(pinned["published_at"]).date() <= reviewed_at <= tag_at.date()
        ):
            continue
        decision = ref.get("decision", {})
        if (
            decision.get("version") == required_version
            and decision.get("retained_version") == ref["version"]
            and decision.get("reason", "").strip()
            and published <= date.fromisoformat(decision["reviewed_at"]) <= tag_at.date()
        ):
            continue
        errors.append(f"{name}: review {required_version} or record an explicit decision")
    return errors


def check(manifest, compare, baseline):
    observed = datetime.now(UTC)
    evidence = {}
    latest_versions = {}
    with ThreadPoolExecutor() as pool:
        jobs = {name: pool.submit(fetch, ref, observed) for name, ref in manifest.items()}
        for name, job in jobs.items():
            latest, pinned, rows = job.result()
            status = "current" if latest["version"] == pinned["version"] else "drift"
            dates = (
                "artifact" if manifest[name]["source"]["kind"] == "grok-channel" else "published"
            )
            print(
                f"{name}: {status}: {pinned['version']} ({dates} {pinned['published_at'][:10]})"
                f" -> {latest['version']} (stable {latest['published_at'][:10]})",
                flush=True,
            )
            latest_versions[name] = latest["version"]
            evidence[name] = {"source": manifest[name]["source"], "releases": rows}
    OUTPUT.mkdir(parents=True, exist_ok=True)
    snapshot = OUTPUT / SNAPSHOT.name
    snapshot.write_text(
        json.dumps({"observed_at": observed.isoformat(), "verticals": evidence}, indent=2) + "\n"
    )
    print(f"snapshot: {snapshot.relative_to(ROOT)}")
    if compare:
        from upstream_capture import compare_captures

        return compare_captures(manifest, latest_versions, baseline)
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    lookup = sub.add_parser("check")
    lookup.add_argument("--compare", action="store_true")
    lookup.add_argument(
        "--baseline", type=Path, help="reuse a directory of pinned synthetic native captures"
    )
    gate = sub.add_parser("verify")
    gate.add_argument("--tag-at", type=instant, help="check against the recorded tag time, not now")
    args = parser.parse_args()
    try:
        manifest = load(MANIFEST)
        if args.command == "check":
            return check(manifest, args.compare, args.baseline)
        errors = [
            *binding_errors(manifest),
            *verify(manifest, load(SNAPSHOT), args.tag_at or datetime.now(UTC)),
        ]
        for error in errors:
            print(f"upstream currency: {error}", file=sys.stderr)
        return int(bool(errors))
    except (OSError, ValueError, KeyError, IndexError) as error:
        print(f"upstream currency: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
