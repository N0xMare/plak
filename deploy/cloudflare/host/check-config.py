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
        for environment in config.get("env", {}).values():
            check_assets(environment)
    except (AttributeError, TypeError):
        sys.exit("invalid Wrangler environment configuration")
    except ValueError as error:
        sys.exit(str(error))


if __name__ == "__main__":
    main()
