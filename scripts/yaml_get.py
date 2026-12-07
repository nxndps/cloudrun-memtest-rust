#!/usr/bin/env python3
"""Read one dotted key from a small nested YAML file. No third-party parser."""

import sys
from pathlib import Path


def load(path):
    root = {}
    stack = [(-1, root)]
    with open(path, encoding="utf-8") as handle:
        for raw in handle:
            if not raw.strip() or raw.lstrip().startswith("#"):
                continue
            indent = len(raw) - len(raw.lstrip(" "))
            line = raw.strip()
            if ":" not in line:
                raise SystemExit(f"unsupported YAML line: {line}")
            key, _, value = line.partition(":")
            value = value.strip()
            quoted = False
            if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
                value = value[1:-1]
                quoted = True
            while stack and stack[-1][0] >= indent:
                stack.pop()
            parent = stack[-1][1]
            # A bare `key:` starts a nested map. A quoted empty string is a value.
            if value == "" and not quoted:
                child = {}
                parent[key] = child
                stack.append((indent, child))
            else:
                parent[key] = value
    return root


def lookup(data, dotted, readme="README.md"):
    node = data
    for part in dotted.split("."):
        if not isinstance(node, dict) or part not in node:
            raise SystemExit(f"missing key: {dotted}. See {readme} for the config YAML.")
        node = node[part]
    if isinstance(node, dict):
        raise SystemExit(f"key is a mapping: {dotted}. See {readme} for the config YAML.")
    return node


def main(argv):
    optional = False
    args = argv[1:]
    if args and args[0] == "--optional":
        optional = True
        args = args[1:]
    if len(args) != 2:
        raise SystemExit(f"usage: {argv[0]} [--optional] FILE dotted.key")
    readme = str(Path(args[0]).resolve().parent / "README.md")
    try:
        print(lookup(load(args[0]), args[1], readme))
    except SystemExit as exc:
        message = exc.code if isinstance(exc.code, str) else ""
        if optional and message.startswith("missing key:"):
            raise SystemExit(2) from None
        raise


if __name__ == "__main__":
    main(sys.argv)
