#!/usr/bin/env python3
"""Validate the tracked Mac publication inventory and inherited receipts."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import subprocess

ROOT_FILES = {".gitignore", "AGENTS.md", "CONTRIBUTING.md", "README.md", "CHANGELOG.md",
              "Package.resolved", "project.yml"}
DIRECTORIES = {"App", "Casks", "Distribution", "NativeEngine", "NativeFiles", "NativeRDP", "Tests",
               "engineering", "scripts"}
GITHUB_FILES = {".github/workflows/source-release.yml", ".github/workflows/verification.yml",
                ".github/workflows/published-install-verification.yml"}
BLOCKED = {"target", "__pycache__", "DerivedData", "AGENTS.md", "CLAUDE.md", "SKILL.md"}


def allowed(name):
    relative = Path(name)
    if name in ROOT_FILES or name in GITHUB_FILES:
        return True
    return (len(relative.parts) > 1 and relative.parts[0] in DIRECTORIES
            and not any(part.startswith(".") or part in BLOCKED for part in relative.parts)
            and relative.suffix.lower() not in {".key", ".pem", ".p8", ".p12", ".mobileprovision", ".log", ".zip", ".dmg"})


def files(root):
    return sorted(p.relative_to(root) for name in DIRECTORIES
                  for p in (root / name).rglob("*") if p.is_file() and allowed(p.relative_to(root).as_posix())) + [
        Path(name) for name in sorted(ROOT_FILES | GITHUB_FILES) if (root / name).is_file()
    ]


def read_engineering_json(path):
    def unique_fields(pairs):
        record = dict(pairs)
        if len(record) != len(pairs):
            raise ValueError(f"{path.name} contains a duplicate JSON key")
        return record

    return json.loads(path.read_text(), object_pairs_hook=unique_fields)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--tracked", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    root = args.root.resolve()
    names = [str(p) for p in files(root)]
    if args.tracked:
        output = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"])
        names = output.decode().rstrip("\0").split("\0")
        if not all(allowed(name) for name in names):
            raise SystemExit("Tracked source contains a path outside the public inventory")
    privacy = runpy.run_path(str(root / "scripts/privacy-check.py"))
    privacy["verify"](root, names, privacy["private_terms"](root))
    try:
        metadata = read_engineering_json(root / "engineering/upstream.json")
        contracts = read_engineering_json(root / "engineering/features.json")
    except ValueError as error:
        raise SystemExit(str(error)) from None
    for name, record in metadata["fixtures"].items():
        if name not in names or hashlib.sha256((root / name).read_bytes()).hexdigest() != record["sha256"]:
            raise SystemExit("Inherited fixture content disagrees with its recorded public revision")
    if contracts["revision"] != metadata["contract_revision"]:
        raise SystemExit("Engineering contract revisions disagree")
    ids = [item["id"] for item in contracts["features"]]
    if len(ids) != len(set(ids)):
        raise SystemExit("Duplicate feature identifier")
    for feature in contracts["features"]:
        for name in feature.get("tests", ()):
            if name not in names:
                raise SystemExit(f"Missing test reference for {feature['id']}")
    print(f"Verified {len(names)} public paths and {len(ids)} feature records")


if __name__ == "__main__":
    main()
