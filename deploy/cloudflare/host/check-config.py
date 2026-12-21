#!/usr/bin/env python3
"""Check the hosted Worker's Wrangler TOML before packaging or deploying."""

import argparse
import sys
import tomllib
from pathlib import Path


def check_assets(config: dict) -> None:
    if "assets" not in config:
        return
    assets = config["assets"]
    if not isinstance(assets, dict) or assets.get("run_worker_first") is not True:
        raise ValueError("every assets block requires run_worker_first = true")
    # The web client routes /s/<session> itself; a reload must get index.html.
    if assets.get("not_found_handling") != "single-page-application":
        raise ValueError(
            'every assets block requires not_found_handling = "single-page-application"'
        )


PREVIEW_ONLY = ("HOME_TEST_HOOKS",)
# The self-hosted local host's bindings (local/plak-local.capnp). No Cloudflare
# environment may name them, even though its entry ignores them.
LOCAL_ONLY = ("PLAK_LOCAL_MODE", "LOCAL_PRINCIPAL", "LOCAL_ADMIN_TOKEN", "LOCAL_BROWSER_TOKEN")


def check_vars(config: dict, preview: bool = False) -> None:
    strategy = config.get("durable_objects", {}).get("code_update_strategy", {})
    if (
        strategy.get("mode", "deferred") != "deferred"
        or not 0 < strategy.get("max_delay", 300) <= 86400
    ):
        raise ValueError("Durable Object updates must stay deferred with a positive delay")
    # Harness controls exist only in the offline test entry; a deployment
    # never names them.
    variables = config.get("vars", {})
    if "LINE_TEST_HOOKS" in variables:
        raise ValueError("LINE_TEST_HOOKS is a test-only setting")
    for name in LOCAL_ONLY:
        if name in variables:
            raise ValueError(f"{name} is a self-hosted local setting, never a Cloudflare one")
    for name in PREVIEW_ONLY:
        if name in variables and not preview:
            raise ValueError(f"{name} is allowed only in the preview environment")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    try:
        config = tomllib.loads(args.config.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        sys.exit("cannot read Wrangler TOML configuration")
    try:
        check_assets(config)
        check_vars(config)
        for name, environment in config.get("env", {}).items():
            if (
                name == "preview"
                and config.get("name")
                and environment.get("name", "").lower() == config["name"].lower()
            ):
                raise ValueError("preview and production require distinct Worker names")
            check_assets(environment)
            check_vars(environment, preview=name == "preview")
    except (AttributeError, TypeError):
        sys.exit("invalid Wrangler environment configuration")
    except ValueError as error:
        sys.exit(str(error))


if __name__ == "__main__":
    main()
