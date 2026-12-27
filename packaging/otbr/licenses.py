#!/usr/bin/env python3
"""Checks the licences of everything the packaged agent is compiled from and collects the texts.

Usage: licenses.py --components components.toml --root BUILD --files LIST --out DIR

LIST names one source or header file per line, relative to BUILD (compile.sh writes it from the
build system's own dependency records). The check fails, and nothing is written, when
  - a file belongs to no component,
  - a file's SPDX tag asks for a licence that is not permitted, or a file without a tag mentions
    the GPL or an advertising clause,
  - a component's own licence is not permitted, or
  - a licence text is missing or is not the one with the recorded hash.
Otherwise DIR gets `copyright`, with every text and every copyright line, and `licenses/` with the
single texts, one directory per component.
"""

import argparse
import hashlib
import re
import sys
import tomllib
from pathlib import Path

TAG = re.compile(rb"SPDX-License-Identifier:[ \t]*([^\r\n]*)")
UNTAGGED = re.compile(
    rb"GNU\s+(?:Lesser\s+|Library\s+|Affero\s+)?General\s+Public"
    rb"|All\s+advertising\s+materials",
    re.IGNORECASE,
)
COPYRIGHT = re.compile(r"^[\s/*#;-]*((?:SPDX-FileCopyrightText:|Copyright\b).*?\d{4}.*?)[\s*/]*$")


def permitted(expression, allowed):
    """Whether an SPDX expression can be satisfied with the allowed licences only."""
    tokens = re.findall(r"[()]|[^\s()]+", expression)
    position = 0

    def peek():
        return tokens[position].upper() if position < len(tokens) else None

    def take():
        nonlocal position
        if position >= len(tokens):
            raise ValueError("ends early")
        position += 1
        return tokens[position - 1]

    def term():
        token = take()
        if token == "(":
            value = either()
            if take() != ")":
                raise ValueError("no closing bracket")
            return value
        if token == ")" or token.upper() in ("AND", "OR", "WITH"):
            raise ValueError(f"unexpected {token}")
        if peek() == "WITH":
            take()
            token = f"{token} WITH {take()}"
        return token in allowed

    def both():
        value = term()
        while peek() == "AND":
            take()
            value = term() and value
        return value

    def either():
        value = both()
        while peek() == "OR":
            take()
            value = both() or value
        return value

    try:
        value = either()
        return value and position == len(tokens)
    except ValueError:
        return False


def owner(path, components):
    """The component with the longest matching path, or None.

    A directory for third-party code inside a component is somebody else's: it has to be listed
    itself and is not covered by the component around it.
    """
    best, length = None, -1
    for component in components:
        for prefix in component["paths"]:
            if (path == prefix or path.startswith(prefix + "/")) and len(prefix) > length:
                best, length = component, len(prefix)
    if best and {"third_party", "3rdparty"} & set(path[length:].split("/")):
        return None
    return best


def check(config, root, files):
    """Returns the problems found and the copyright lines of each component."""
    problems = []
    components = config["component"]
    allowed = set(config["allowed"])
    headers = allowed | set(config["allowed_headers"])
    notices = {component["name"]: set() for component in components}

    for component in components:
        name = component["name"]
        if not permitted(component["license"], headers if component.get("headers_only") else allowed):
            problems.append(f"{name}: licence not permitted: {component['license']}")
        if not component["texts"] and not component.get("headers_only"):
            problems.append(f"{name}: no licence text recorded")
        for text, sha256 in component["texts"].items():
            file = root / text
            if not file.is_file():
                problems.append(f"{name}: licence text missing: {text}")
            elif hashlib.sha256(file.read_bytes()).hexdigest() != sha256:
                problems.append(f"{name}: licence text changed: {text}")

    for path in files:
        component = owner(path, components)
        if component is None:
            problems.append(f"{path}: belongs to no known component")
            continue
        file = root / path
        if not file.is_file():
            problems.append(f"{path}: no such file")
            continue
        content = file.read_bytes()
        only_headers = component.get("headers_only")
        if only_headers and file.suffix != ".h":
            problems.append(f"{path}: {component['name']} may only provide headers")
        tags = [tag.decode("utf-8", "replace") for tag in TAG.findall(content)]
        for tag in tags:
            expression = tag.split("*/")[0].strip()
            if not permitted(expression, headers if only_headers else allowed):
                problems.append(f"{path}: licence not permitted: {expression}")
        if not tags and UNTAGGED.search(content):
            problems.append(f"{path}: mentions the GPL or an advertising clause, without a tag")
        for line in content.decode("utf-8", "replace").splitlines():
            if not only_headers and (match := COPYRIGHT.match(line)):
                notices[component["name"]].add(match.group(1))
    return problems, notices


def write(config, root, notices, out):
    """Writes the licence texts for the package."""
    parts = [
        "The program matter-rs-otbr-agent in this package is OpenThread's otbr-agent, built by the\n"
        "matter-rs project (https://github.com/boesec/matter-rs). It is linked statically from the\n"
        "parts below. The packaging itself is part of matter-rs, under the Apache License 2.0; its\n"
        "text is in the section mbedtls.\n"
        "On Debian systems the texts are also in the directory licenses/ next to this file, one\n"
        "directory per part.\n"
    ]
    for component in config["component"]:
        if component.get("headers_only"):
            continue
        name = component["name"]
        section = [f"{'=' * 78}\nPart: {name}\nSource: {component['source']}\n"
                   f"License: {component['license']}\n"]
        if notices[name]:
            section.append("Copyright lines of its files:\n"
                           + "".join(f"  {line}\n" for line in sorted(notices[name])))
        for text in component["texts"]:
            content = (root / text).read_text(encoding="utf-8")
            file = out / "licenses" / name / Path(text).name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(content, encoding="utf-8")
            section.append(f"{'-' * 78}\nText: licenses/{name}/{file.name}\n\n{content.rstrip()}\n")
        parts.append("\n".join(section))
    (out / "copyright").write_text("\n".join(parts), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    for option in ("--components", "--root", "--files", "--out"):
        parser.add_argument(option, required=True, type=Path)
    arguments = parser.parse_args()

    config = tomllib.loads(arguments.components.read_text(encoding="utf-8"))
    files = arguments.files.read_text(encoding="utf-8").split("\n")
    files = [file for file in files if file]
    if not files:
        sys.exit(f"{arguments.files}: names no files")
    problems, notices = check(config, arguments.root, files)
    if problems:
        print("Licence check failed. A new or changed licence is the project owner's decision:",
              file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        sys.exit(1)
    write(config, arguments.root, notices, arguments.out)
    for component in config["component"]:
        print(f"{component['name']}: {component['license']}")
    print(f"Licence check passed: {len(files)} files, {len(config['component'])} components")


if __name__ == "__main__":
    main()
