#!/usr/bin/env python3
"""Render, provision and deploy the hosted Worker from an owner-private env file.

The env file holds deployment identifiers (account, Access audiences, VPC
service, hostname) and paths to secret files; this checkout holds none of
them. Commands:

    deploy.py render  ENV_FILE OUT_TOML        # write the Wrangler config
    deploy.py secrets ENV_FILE OUT_TOML [--env preview]
    deploy.py deploy  ENV_FILE OUT_TOML [--env preview] [--bundle DIR] [--prebuilt]

`deploy` builds the bundle, checks the rendered config and runs `wrangler
deploy`. `deploy.py deploy` uploads no Worker secrets, so run `deploy.py secrets`
after creating or rotating `GATEWAY_KEY`, `ACCESS_ADMIN_CLIENT_ID` or `RUNNER_EDGE_KEY`.
Durable Object code updates stay deferred (the platform default):
running objects keep the old build until they restart. This tool has no
immediate-update option; that is an incident action taken by hand.

Env file keys (KEY=VALUE, `#` comments). Production keys start `PLAK_HOST_`;
the optional preview environment uses the same names with `PLAK_PREVIEW_`:

    NAME                 Worker script name (required)
    WORKERS_DEV          true to serve on workers.dev, else false
    ROUTE                optional hostname, e.g. host.example.com
    ROUTE_ZONE           optional zone name for a Workers Route (<ROUTE>/*)
                         under the zone's wildcard cert instead of a
                         per-hostname Custom Domain (avoids CT log entries)
    ACCESS_ISSUER        https://<team>.cloudflareaccess.com
    ACCESS_BROWSER_AUD   browser Access application audience
    ACCESS_ADMIN_AUD     admin Access application audience
    WEB_ORIGIN           https origin the browser uses
    GATEWAY_SERVICE_ID   Workers VPC service of the credential gateway
    ASSETS_DIR           optional absolute path to an operator web build
    RUNNER_LINK_SCRIPT   optional runner-link Worker script name
    HOME_ID              optional hosted home UUID for paired edge runners
    RUNNERS              optional JSON object of proven edge runner pairings
    GATEWAY_KEY_FILE     file holding the gateway caller key (secret)
    ADMIN_CLIENT_ID_FILE file holding the owner's admin service-token client ID
    RUNNER_EDGE_KEY_FILE optional file holding the hosted runner edge key (secret)
    LINE_TOOLS           optional one-line JSON: MCP servers and external
                         agents per settings template (README); its bearer
                         secrets are Worker secrets put by hand
    CODE_MODE_HEAP_MIB   optional one-line JSON: heap bounds in MiB of Code Mode
                         cells, such as {"javascript": 16, "python": 32}
    LINE_WARM_MS         optional milliseconds a settled root agent keeps its
                         session in memory for the next turn: 600000 when
                         unset, at most 840000, 0 releases it at once
    HOME_TEST_HOOKS      preview only: `enabled` allows staged runner pins
    ACCESS_BROWSER_SERVICE_CLIENT_ID  optional Access service-token client ID
                         admitted as the browser principal service:<id>,
                         for the `plak` CLI and other scripted wire clients

`CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN` come from the process
environment, as Wrangler reads them.
"""

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

if __package__:
    from .bundle import verify
else:
    from bundle import verify

HOST = Path(__file__).resolve().parent
COMPATIBILITY_DATE = "2026-11-29"
PREFIXES = {"production": "PLAK_HOST_", "preview": "PLAK_PREVIEW_"}
VARS = (
    "ACCESS_ISSUER",
    "ACCESS_BROWSER_AUD",
    "ACCESS_ADMIN_AUD",
    "WEB_ORIGIN",
    "HOME_ID",
    "RUNNERS",
    "HOME_TEST_HOOKS",
    "ACCESS_BROWSER_SERVICE_CLIENT_ID",
    "LINE_TOOLS",
    "CODE_MODE_HEAP_MIB",
    "LINE_WARM_MS",
)
SECRETS = {
    "GATEWAY_KEY": "GATEWAY_KEY_FILE",
    "ACCESS_ADMIN_CLIENT_ID": "ADMIN_CLIENT_ID_FILE",
    "RUNNER_EDGE_KEY": "RUNNER_EDGE_KEY_FILE",
}


def read_env(path: Path) -> dict[str, str]:
    values = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, separator, value = line.partition("=")
        if not separator or not key.isidentifier():
            sys.exit(f"{path}:{number}: expected KEY=VALUE")
        values[key.strip()] = value.strip()
    return values


def settings(values: dict[str, str], environment: str) -> dict[str, str] | None:
    prefix = PREFIXES[environment]
    found = {key[len(prefix) :]: value for key, value in values.items() if key.startswith(prefix)}
    if not found:
        return None
    if not found.get("NAME"):
        sys.exit(f"{prefix}NAME is required")
    if found.get("HOME_TEST_HOOKS", "enabled") != "enabled":
        sys.exit("HOME_TEST_HOOKS must be enabled or omitted")
    if environment == "production" and "HOME_TEST_HOOKS" in found:
        sys.exit(f"{prefix}HOME_TEST_HOOKS is allowed only in the preview environment")
    return found


def check_ingress(found: dict[str, str], environment: str) -> None:
    prefix = PREFIXES[environment]
    if not re.fullmatch(
        r"https://[a-z0-9-]+\.cloudflareaccess\.com", found.get("ACCESS_ISSUER", "")
    ):
        sys.exit(f"invalid {prefix}ACCESS_ISSUER")
    if not re.fullmatch(r"https://[a-z0-9.-]+(?::[0-9]+)?", found.get("WEB_ORIGIN", "")):
        sys.exit(f"invalid {prefix}WEB_ORIGIN")
    audiences = {found.get("ACCESS_BROWSER_AUD"), found.get("ACCESS_ADMIN_AUD")}
    if len(audiences) != 2 or not all(audiences):
        sys.exit(f"{prefix} requires distinct browser and admin Access audiences")


def quote(value: str) -> str:
    return json.dumps(value)


def block(found: dict[str, str], table: str) -> list[str]:
    """One environment's keys. `table` is "" for the top level."""
    dot = table + "." if table else ""
    lines = [
        f"workers_dev = {'true' if found.get('WORKERS_DEV', 'false') == 'true' else 'false'}",
        "preview_urls = false",
    ]
    if found.get("ROUTE"):
        if found.get("ROUTE_ZONE"):
            pattern = found["ROUTE"].rstrip("/") + "/*"
            lines.append(
                f"routes = [{{ pattern = {quote(pattern)}, zone_name = {quote(found['ROUTE_ZONE'])} }}]"
            )
        else:
            lines.append(
                f"routes = [{{ pattern = {quote(found['ROUTE'])}, custom_domain = true }}]"
            )
    elif found.get("ROUTE_ZONE"):
        sys.exit("ROUTE_ZONE requires ROUTE")
    lines += ["", f"[{dot}vars]"]
    lines += [f"{name} = {quote(found[name])}" for name in VARS if found.get(name)]
    if found.get("ASSETS_DIR"):
        directory = Path(found["ASSETS_DIR"])
        if not directory.is_absolute():
            sys.exit("ASSETS_DIR must be absolute")
        lines += [
            "",
            f"[{dot}assets]",
            f"directory = {quote(str(directory))}",
            'binding = "ASSETS"',
            "run_worker_first = true",
            'not_found_handling = "single-page-application"',
        ]
    # Workers Logs keep every console line and exception. Invocation logs stay
    # off: their request URLs and headers carry upload tickets and the
    # Access identity's email.
    lines += [
        "",
        f"[{dot}observability]",
        "enabled = true",
        "head_sampling_rate = 1",
        "",
        f"[{dot}observability.logs]",
        "enabled = true",
        "invocation_logs = false",
    ]
    for binding, name in (("HOME", "Home"), ("TREE", "Tree"), ("LINE", "Line")):
        lines += [
            "",
            f"[[{dot}durable_objects.bindings]]",
            f'name = "{binding}"',
            f'class_name = "{name}"',
        ]
    if found.get("RUNNER_LINK_SCRIPT"):
        lines += [
            "",
            f"[[{dot}durable_objects.bindings]]",
            'name = "RUNNER_LINK"',
            'class_name = "RunnerLink"',
            f"script_name = {quote(found['RUNNER_LINK_SCRIPT'])}",
        ]
    lines += [
        "",
        f"[[{dot}migrations]]",
        'tag = "v1"',
        'new_sqlite_classes = ["Home", "Tree", "Line"]',
    ]
    if found.get("GATEWAY_SERVICE_ID"):
        lines += [
            "",
            f"[[{dot}vpc_services]]",
            'binding = "GATEWAY"',
            f"service_id = {quote(found['GATEWAY_SERVICE_ID'])}",
        ]
    return lines


def render(values: dict[str, str], bundle: Path) -> str:
    production = settings(values, "production")
    if production is None:
        sys.exit("the env file names no PLAK_HOST_ settings")
    lines = [
        "# Rendered by deploy/cloudflare/host/deploy.py; do not commit.",
        f"name = {quote(production['NAME'])}",
        f"main = {quote(str(bundle / 'worker.mjs'))}",
        f'compatibility_date = "{COMPATIBILITY_DATE}"',
        # `fetch_url` takes its destination from model input: a same-zone URL
        # must enter through Cloudflare's front door, never reach the zone's
        # origin behind its Access and security settings (spec 04 section 2.8).
        'compatibility_flags = ["global_fetch_strictly_public"]',
    ]
    lines += block(production, "")
    preview = settings(values, "preview")
    if preview is not None:
        if preview["NAME"].lower() == production["NAME"].lower():
            sys.exit("preview and production require distinct Worker names")
        lines += ["", "[env.preview]", f"name = {quote(preview['NAME'])}"]
        lines += block(preview, "env.preview")
    return "\n".join(lines) + "\n"


def wrangler(*arguments: str, stdin: str | None = None) -> None:
    command = ["npx", "-y", "wrangler@4.176.0", *arguments]
    result = subprocess.run(command, input=stdin, text=True, check=False)
    if result.returncode != 0:
        sys.exit(f"wrangler {arguments[0]} failed ({result.returncode})")


def environment_args(environment: str) -> list[str]:
    return ["--env", "preview"] if environment == "preview" else []


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=("render", "secrets", "deploy"))
    parser.add_argument("env_file", type=Path)
    parser.add_argument("config", type=Path, help="rendered Wrangler TOML, outside the checkout")
    parser.add_argument("--env", choices=("production", "preview"), default="production")
    parser.add_argument("--bundle", type=Path, default=HOST / "target" / "worker")
    parser.add_argument("--prebuilt", action="store_true", help="deploy --bundle as built")
    args = parser.parse_args()
    if args.config.resolve().is_relative_to(HOST.parents[2]):
        sys.exit("write the rendered config outside the checkout")
    values = read_env(args.env_file)
    bundle = args.bundle.absolute()
    if args.config.resolve().is_relative_to(bundle.resolve()):
        sys.exit("write the rendered config outside the bundle")
    args.config.write_text(render(values, bundle), encoding="utf-8")
    os.chmod(args.config, 0o600)
    found = settings(values, args.env)
    if found is None:
        sys.exit(f"the env file has no {args.env} settings")
    if args.command == "render":
        return
    check_ingress(found, args.env)
    if args.command == "secrets":
        secrets = {}
        for secret, key in SECRETS.items():
            if key not in found:
                continue
            try:
                value = Path(found[key]).read_text(encoding="utf-8").strip()
            except (OSError, UnicodeError):
                sys.exit(f"cannot read {key}")
            if not value:
                sys.exit(f"empty {key}")
            secrets[secret] = value
        if secrets:
            wrangler(
                "secret",
                "bulk",
                "--config",
                str(args.config),
                *environment_args(args.env),
                stdin=json.dumps(secrets),
            )
        return
    env = dict(os.environ, PLAK_CLOUDFLARE_CONFIG=str(args.config))
    # A deployed module is release-flavored, which build.sh sizes for upload.
    env["PLAK_HOSTED_FLAVOR"] = "release"
    env.pop("PLAK_CLOUDFLARE_FEATURES", None)
    if args.prebuilt:
        if subprocess.run(
            [sys.executable, str(HOST / "check-config.py"), str(args.config)], check=False
        ).returncode:
            sys.exit("rendered config refused")
    elif (
        subprocess.run(["sh", str(HOST / "build.sh"), str(bundle)], env=env, check=False).returncode
        != 0
    ):
        sys.exit("bundle build failed")
    verify(bundle, release=True)
    wrangler("deploy", "--config", str(args.config), *environment_args(args.env))


if __name__ == "__main__":
    main()
