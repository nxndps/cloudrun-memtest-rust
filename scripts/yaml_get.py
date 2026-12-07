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
            if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
                value = value[1:-1]
            while stack and stack[-1][0] >= indent:
                stack.pop()
            parent = stack[-1][1]
            if value == "":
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
    if len(argv) != 3:
        raise SystemExit(f"usage: {argv[0]} FILE dotted.key")
    readme = str(Path(argv[1]).resolve().parent / "README.md")
    print(lookup(load(argv[1]), argv[2], readme))


if __name__ == "__main__":
    main(sys.argv)
