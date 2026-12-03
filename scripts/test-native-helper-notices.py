"""Regression cases for collecting the exact native helper build inputs."""
import hashlib
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from zipfile import ZipFile


COLLECTOR = runpy.run_path(str(Path(__file__).resolve().parents[1] / "Distribution/native-helper-notices.py"))
collect = COLLECTOR["collect"]
HELPERS = COLLECTOR["HELPERS"]


class NativeHelperNoticesTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        home = Path(temporary.name)
        self.root, self.records = home / "repo", home / "records"
        self.root.mkdir()
        self.records.mkdir()
        self.upstream = self.root / "Distribution/NativeNoticeSources"
        self.upstream.mkdir(parents=True)
        (self.upstream / "sources.json").write_text("{}")
        self.output = home / "notices.zip"
        registry = home / "generated-registry"
        self.vendor = self.root / "NativeRDP/vendor/generated"
        dependency = self.vendor / "nested-library"
        dependency.mkdir(parents=True)
        self.notice = dependency / "LICENSE.txt"
        self.notice.write_bytes(b"Generated license with exact bytes\r\n")
        self.vendor.joinpath("NOTICE").write_text("Generated attribution.")
        self.registry = registry / "declared-file"
        self.registry.mkdir(parents=True)
        self.registry.joinpath("terms.custom").write_text("Generated declared license.")
        registry_source = "registry+https://github.com/rust-lang/crates.io-index"
        self.shared = [
            self.package("vendored", self.vendor),
            self.package("declared", self.registry, registry_source, "terms.custom"),
            self.package("only-dev", registry / "unused", registry_source),
        ]
        for helper in HELPERS:
            self.records.joinpath(helper).write_text(helper)
            current = self.package(helper, self.root / helper)
            documents = {"packages": [current, *self.shared]}
            self.records.joinpath(f"{helper}.metadata").write_text(json.dumps(documents))
            for target in sorted(COLLECTOR["TARGETS"]):
                artifacts = [
                    {"reason": "compiler-artifact", "package_id": helper, "executable": f"/generated/{helper}"},
                    {"reason": "compiler-artifact", "package_id": "declared", "executable": None, "fresh": True},
                ]
                if helper == "ruwac-macos-rdp" and target == "aarch64-apple-darwin":
                    artifacts.append({"reason": "compiler-artifact", "package_id": "vendored", "executable": None})
                self.records.joinpath(f"{helper}.{target}.jsonl").write_text(
                    "Generated build chatter\n" + "\n".join(map(json.dumps, artifacts))
                )

    @staticmethod
    def package(name, directory, source=None, license_file=None):
        return {"id": name, "name": name, "version": "1.1.3", "source": source, "license": "MIT",
                "license_file": license_file, "manifest_path": str(directory / "Cargo.toml")}

    def make_archive(self, output=None):
        collect(self.root, self.records, self.records, output or self.output)

    def test_archives_actual_build_inputs_and_preserves_notice_bytes(self):
        self.make_archive()
        second = self.output.with_name("second.zip")
        self.make_archive(second)
        self.assertEqual(self.output.read_bytes(), second.read_bytes())
        with ZipFile(self.output) as archive:
            inventory = json.loads(archive.read("manifest.json"))
            self.assertNotIn(str(self.root), json.dumps(inventory))
            packages = {package["name"]: package for package in inventory["packages"]}
            self.assertNotIn("only-dev", packages)
            self.assertEqual(packages["vendored"]["uses"], [["ruwac-macos-rdp", "aarch64-apple-darwin"]])
            self.assertEqual(len(packages["declared"]["uses"]), 6)
            self.assertEqual(inventory["helpers"]["ruwac"]["pre_embed_sha256"],
                             hashlib.sha256(b"ruwac").hexdigest())
            entries = packages["vendored"]["notices"]
            self.assertEqual(len(entries), 2)
            for path, digest in entries.items():
                self.assertEqual(hashlib.sha256(archive.read(path)).hexdigest(), digest)
            self.assertEqual(archive.read(next(path for path in entries if path.endswith(self.notice.name))),
                             self.notice.read_bytes())

    def test_rejects_missing_architecture_and_incomplete_build_output(self):
        log = self.records / "ruwac-macos-files.x86_64-apple-darwin.jsonl"
        log.unlink()
        with self.assertRaisesRegex(ValueError, "Inconsistent|inconsistent"):
            self.make_archive()
        log.write_text(json.dumps({"reason": "compiler-artifact", "package_id": "declared"}))
        with self.assertRaisesRegex(ValueError, "No ruwac-macos-files executable"):
            self.make_archive()

    def test_rejects_notices_from_different_helper_bytes(self):
        self.make_archive()
        verify = COLLECTOR["verify_helpers"]
        verify(self.records, self.output)
        self.records.joinpath("ruwac").write_text("different helper build")
        with self.assertRaisesRegex(ValueError, "ruwac differs from"):
            verify(self.records, self.output)

    def test_rejects_an_unlisted_notice(self):
        self.make_archive()
        with ZipFile(self.output, "a") as archive:
            archive.writestr("notices/unlisted.txt", "generated extra notice")
        with self.assertRaisesRegex(ValueError, "unexpected entries"):
            COLLECTOR["verify_helpers"](self.records, self.output)

    def test_uses_recorded_source_only_for_the_exact_registry_revision(self):
        repository = "https://example.test/generated-source"
        revision = "a" * 40
        license_file = self.upstream / "LICENSE"
        license_file.write_text("Generated upstream notice.")
        (self.upstream / "sources.json").write_text(json.dumps({"declared@1.1.3": {
            "repository": repository, "revision": revision, "crate_path": "crate",
            "files": {"LICENSE": {"path": license_file.relative_to(self.root).as_posix(),
                                  "sha256": hashlib.sha256(license_file.read_bytes()).hexdigest()}},
        }}))
        self.registry.joinpath("terms.custom").unlink()
        vcs = self.registry / ".cargo_vcs_info.json"
        vcs.write_text(json.dumps({"git": {"sha1": revision}, "path_in_vcs": "crate"}))
        for file in self.records.glob("*.metadata"):
            metadata = json.loads(file.read_text())
            for package in metadata["packages"]:
                if package["name"] == "declared":
                    package.update(repository=repository + ".git", license_file=None)
            file.write_text(json.dumps(metadata))
        self.make_archive()
        with ZipFile(self.output) as archive:
            inventory = json.loads(archive.read("manifest.json"))
            package = next(p for p in inventory["packages"] if p["name"] == "declared")
            self.assertEqual(package["notice_source"], {"repository": repository, "revision": revision})
            self.assertEqual(archive.read(next(iter(package["notices"]))), license_file.read_bytes())
        vcs.write_text(json.dumps({"git": {"sha1": "b" * 40}, "path_in_vcs": "crate"}))
        with self.assertRaisesRegex(ValueError, "upstream notice source differs"):
            self.make_archive(self.output.with_name("wrong-source.zip"))
        vcs.write_text(json.dumps({"git": {"sha1": revision}, "path_in_vcs": "crate"}))
        license_file.write_text("Tampered generated notice.")
        with self.assertRaisesRegex(ValueError, "upstream notice bytes differ"):
            self.make_archive(self.output.with_name("wrong-bytes.zip"))

    def test_refuses_a_registry_license_outside_its_package(self):
        metadata = self.records / "ruwac.metadata"
        document = json.loads(metadata.read_text())
        self.registry.parent.joinpath("terms.custom").write_text("Generated unrelated file.")
        for package in document["packages"]:
            if package["name"] == "declared":
                package["license_file"] = "../terms.custom"
        # Each helper supplies the same package metadata in real Cargo output.
        for path in self.records.glob("*.metadata"):
            doc = json.loads(path.read_text())
            doc["packages"][1:] = document["packages"][1:]
            path.write_text(json.dumps(doc))
        with self.assertRaisesRegex(ValueError, "License file outside the source"):
            self.make_archive()


if __name__ == "__main__":
    unittest.main()
