"""Preserve upstream notices from the exact Cargo inputs to the bundled helpers."""
import argparse
import hashlib
import json
from pathlib import Path
import re
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


NOTICE = re.compile(r"^(?:licen[cs]e|copying|copyright|notice|authors)(?:$|[-_.])", re.I)
HELPERS = ("ruwac", "ruwac-macos-files", "ruwac-macos-rdp")
TARGETS = {"aarch64-apple-darwin", "x86_64-apple-darwin"}


def compiled_packages(log, helper):
    packages = set()
    helper_seen = False
    for line in log.read_text(encoding="utf-8").splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict) and event.get("reason") == "compiler-artifact":
            packages.add(event["package_id"])
            executable = event.get("executable")
            helper_seen |= executable is not None and Path(executable).name == helper
    if not helper_seen:
        raise ValueError(f"No {helper} executable recorded in {log.name}.")
    return packages


def notice_paths(package, root):
    directory = Path(package["manifest_path"]).resolve().parent
    if package["license_file"]:
        license_file = (directory / package["license_file"]).resolve(strict=True)
        allowed = root if directory.is_relative_to(root) else directory
        if not license_file.is_relative_to(allowed) or not license_file.is_file():
            raise ValueError(f"License file outside the source for {package['name']}.")
        label = license_file.relative_to(directory if license_file.is_relative_to(directory) else root).as_posix()
        yield label, license_file
    # Registry packages and checked-in vendor trees can contain a bundled native
    # library with its own license. Workspace crates keep project notices at root.
    if package["source"] is not None or (
        directory.is_relative_to(root) and "vendor" in directory.relative_to(root).parts
    ):
        for path in directory.rglob("*"):
            if NOTICE.match(path.name) and not path.is_symlink() and path.is_file():
                yield path.relative_to(directory).as_posix(), path


def upstream_notices(root, package, directory, entry):
    vcs = json.loads((directory / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
    repository = (package.get("repository") or "").removesuffix(".git")
    if (repository != entry["repository"] or vcs["git"]["sha1"] != entry["revision"]
            or vcs["path_in_vcs"] != entry["crate_path"]):
        raise ValueError(f"Recorded upstream notice source differs for {package['name']}.")
    notices = {}
    for name, file in entry["files"].items():
        path = (root / file["path"]).resolve(strict=True)
        if Path(name).name != name or not path.is_relative_to(root):
            raise ValueError("An upstream notice points outside its recorded source tree.")
        data = path.read_bytes()
        if hashlib.sha256(data).hexdigest() != file["sha256"]:
            raise ValueError(f"Recorded upstream notice bytes differ for {package['name']}.")
        notices[name] = data
    return notices


def add_entry(archive, name, data):
    entry = ZipInfo(name)
    entry.compress_type = ZIP_DEFLATED
    entry.external_attr = 0o100644 << 16
    archive.writestr(entry, data)


def collect(root, records, helpers, output):
    packages = {}
    targets_by_helper = {}
    upstream = json.loads((root / "Distribution/NativeNoticeSources/sources.json").read_text(encoding="utf-8"))
    for helper in HELPERS:
        metadata = json.loads((records / f"{helper}.metadata").read_text(encoding="utf-8"))
        sources = {package["id"]: package for package in metadata["packages"]}
        targets = set()
        for log in sorted(records.glob(f"{helper}.*.jsonl")):
            target = log.name.split(".")[1]
            targets.add(target)
            for identity in compiled_packages(log, helper):
                package = sources[identity]
                entry = packages.setdefault(identity, {"package": package, "uses": set()})
                entry["uses"].add((helper, target))
        previous_targets = next(iter(targets_by_helper.values()), targets)
        if not targets or not targets <= TARGETS or targets != previous_targets:
            raise ValueError(f"Incomplete or inconsistent target records for {helper}.")
        targets_by_helper[helper] = targets

    index = {
        "scope": "Cargo packages compiled by the locked helper builds, including host build inputs",
        "helpers": {name: {"pre_embed_sha256": hashlib.sha256((helpers / name).read_bytes()).hexdigest(),
                           "targets": sorted(targets_by_helper[name])} for name in HELPERS},
        "packages": [],
    }
    with ZipFile(output, "x") as archive:
        for i, identity in enumerate(sorted(packages), start=1):
            package = packages[identity]["package"]
            name, version = package["name"], package["version"]
            if not re.fullmatch(r"[a-zA-Z0-9_-]+", name) or not re.fullmatch(r"[a-zA-Z0-9.+-]+", version):
                raise ValueError("Unexpected Cargo package name or version.")
            directory = Path(package["manifest_path"]).resolve().parent
            source = package["source"]
            if source is None:
                source = directory.relative_to(root).as_posix()
            elif source != "registry+https://github.com/rust-lang/crates.io-index":
                raise ValueError(f"Unrecognized Cargo source for {name}.")
            texts = {label: path.read_bytes() for label, path in notice_paths(package, root)}
            provenance = {}
            upstream_source = upstream.get(f"{name}@{version}") if package["source"] else None
            if not texts and upstream_source:
                texts = upstream_notices(root, package, directory, upstream_source)
                provenance["notice_source"] = {key: upstream_source[key] for key in ("repository", "revision")}
            notices = {}
            for label, data in sorted(texts.items()):
                archive_path = f"notices/{i}-{name}-{version}/{label}"
                add_entry(archive, archive_path, data)
                notices[archive_path] = hashlib.sha256(data).hexdigest()
            index["packages"].append({"name": name, "version": version, "source": source,
                                      "license": package["license"], "notices": notices,
                                      "uses": sorted(packages[identity]["uses"]), **provenance})
        add_entry(archive, "manifest.json", (json.dumps(index, indent=2) + "\n").encode())


def verify_helpers(helpers, notice_zip):
    with ZipFile(notice_zip) as archive:
        index = json.loads(archive.read("manifest.json"))
        for name in HELPERS:
            if hashlib.sha256((helpers / name).read_bytes()).hexdigest() != index["helpers"][name]["pre_embed_sha256"]:
                raise ValueError(f"{name} differs from the helper recorded in the notice archive.")
        entries = {"manifest.json"}
        for package in index["packages"]:
            for path, digest in package["notices"].items():
                if path in entries or hashlib.sha256(archive.read(path)).hexdigest() != digest:
                    raise ValueError("A native helper notice differs from its manifest.")
                entries.add(path)
        if sorted(archive.namelist()) != sorted(entries):
            raise ValueError("The notice archive has unexpected entries.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    create = commands.add_parser("collect")
    create.add_argument("root", type=Path)
    create.add_argument("records", type=Path)
    create.add_argument("helpers", type=Path)
    create.add_argument("output", type=Path)
    verify = commands.add_parser("verify-helpers")
    verify.add_argument("helpers", type=Path)
    verify.add_argument("notice_zip", type=Path)
    args = parser.parse_args()
    if args.command == "collect":
        collect(args.root.resolve(), args.records, args.helpers, args.output)
    else:
        verify_helpers(args.helpers, args.notice_zip)


if __name__ == "__main__":
    main()
