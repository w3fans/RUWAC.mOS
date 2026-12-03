#!/usr/bin/env python3
"""Exercise install integrity with generated archives and app trees."""
import hashlib
import importlib.util
import json
from pathlib import Path
import plistlib
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile, ZipInfo


spec = importlib.util.spec_from_file_location(
    "verify_install", Path(__file__).resolve().parents[1] / "Distribution" / "verify-install.py",
)
install = importlib.util.module_from_spec(spec)
spec.loader.exec_module(install)


class InstallVerificationTests(unittest.TestCase):
    regular = stat.S_IFREG | 0o644
    version = "1.2.3"
    executables = (install.MAIN, *install.HELPERS)

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        plist = plistlib.dumps({
            "CFBundleIdentifier": install.IDENTIFIER,
            "CFBundleExecutable": "RUWAC",
            "CFBundleShortVersionString": self.version,
            "CFBundleVersion": "2",
        })
        self.entries = [(install.PLIST, plist, self.regular)]
        self.entries.extend((name, name.encode(), stat.S_IFREG | 0o755) for name in self.executables)

    def archive(self, entries):
        path = self.root / f"RUWAC-macOS-{self.version}.zip"
        with ZipFile(path, "w") as archive:
            for name, data, mode in entries:
                entry = ZipInfo(f"{install.BUNDLE}/{name}")
                entry.create_system = 3
                entry.external_attr = mode << 16
                archive.writestr(entry, data)
        return path, hashlib.sha256(path.read_bytes()).hexdigest()

    def test_annotated_local_tag_matches_its_published_commit(self):
        project = self.root / "project"
        project.mkdir()
        remote = self.root / "fixture.git"
        tag = "v1.2.3m2"

        def git(*args):
            return subprocess.check_output(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@localhost",
                                            "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false",
                                            "-C", str(project), *args], text=True).strip()

        git("init", "--quiet")
        settings = ('    MARKETING_VERSION: "1.2.3"\n    RUWAC_PORT_REVISION: "2"\n'
                    '    CURRENT_PROJECT_VERSION: "42"\n    PRODUCT_BUNDLE_IDENTIFIER: com.pzb.ruwac.mac\n')
        (project / "project.yml").write_text(settings)
        (project / "engineering").mkdir()
        (project / "engineering/upstream.json").write_text('{"product_version":"1.2.3"}')
        git("add", "project.yml", "engineering/upstream.json")
        git("commit", "-qm", "Generated allocation")
        sha = git("rev-parse", "HEAD")
        git("tag", "-a", tag, "-m", "Generated tag")
        git("init", "--bare", "--quiet", str(remote))
        with patch.object(install, "DISTRIBUTION", project / "Distribution"), patch.object(
            install, "GITHUB", str(remote.with_suffix(""))
        ):
            def check(build):
                return install.verify_release_ref("1.2.3m2", sha, "1.2.3", build)
            self.assertEqual(check(42), {"tag": tag, "commit": sha, "public": False})
            git("push", "--quiet", str(remote), "refs/tags/" + tag)
            self.assertTrue(check(42)["public"])

    def test_rehearsal_distinguishes_native_intel_from_rosetta(self):
        for architecture in ("arm64", "x86_64"):
            with self.subTest(architecture=architecture), patch.object(install.platform, "machine", return_value=architecture):
                calls = []

                def run(*command):
                    calls.append(command)
                    return "0"

                self.assertEqual(install.rehearsal_architecture(run), architecture)
                expected = [("/usr/bin/arch", "-x86_64", "/usr/sbin/sysctl", "-in", "sysctl.proc_translated")]
                self.assertEqual(calls, expected if architecture == "x86_64" else [])
        with patch.object(install.platform, "machine", return_value="x86_64"):
            self.assertEqual(install.rehearsal_architecture(lambda *_: ""), "x86_64")
            with self.assertRaisesRegex(ValueError, "native Intel Mac"):
                install.rehearsal_architecture(lambda *_: "1")

    def test_checks_the_exact_installed_cli_version_and_bytes(self):
        app = self.root / install.BUNDLE
        helper = app / install.ENGINE
        helper.parent.mkdir(parents=True)
        helper.write_bytes(b"generated installed executable")
        checksum = hashlib.sha256(helper.read_bytes()).hexdigest()

        def run(*command):
            self.assertEqual(command[:-1], ("/usr/bin/arch", "-x86_64", helper))
            return {"--version": "RUWAC 0.4.95", "--port-version": "0.4.95m2"}[command[-1]]

        self.assertEqual(install.check_installed_cli(app, checksum, "0.4.95m2", "x86_64", run),
                         {"architecture": "x86_64", "version": "RUWAC 0.4.95",
                          "port_version": "0.4.95m2", "sha256": checksum})
        with self.assertRaisesRegex(ValueError, "different Fedora product version"):
            install.check_installed_cli(app, checksum, "0.4.96m1", "x86_64", run)
        with self.assertRaisesRegex(ValueError, "different Mac port version"):
            install.check_installed_cli(app, checksum, "0.4.95m1", "x86_64", run)
        helper.write_bytes(b"replaced executable")
        with self.assertRaisesRegex(ValueError, "bytes differ"):
            install.check_installed_cli(app, checksum, "0.4.95m2", "x86_64", run)

    def test_requires_hardened_runtime_for_each_candidate_executable_slice(self):
        app = self.root / install.BUNDLE
        targets = (app, *(app / helper for helper in install.HELPERS))
        architectures = ("arm64", "x86_64")
        inspected = []
        verified = []

        def check(production, missing=()):
            inspected.clear()
            verified.clear()

            def run(tool, operation, *args):
                self.assertEqual(tool, "/usr/bin/codesign")
                if operation == "--verify":
                    strict, selector, architecture, path = args
                    self.assertEqual((strict, selector), ("--strict", "--arch"))
                    verified.append((path, architecture))
                    return ""
                self.assertEqual((operation, *args[:-2]), ("-dv", "--verbose=4", "--arch"))
                architecture, path = args[-2:]
                inspected.append((path, architecture))
                flags = "library-validation,runtime" if (path, architecture) not in missing else "library-validation"
                return (f"CodeDirectory v=20500 size=650 flags=0x10000({flags}) hashes=12+7 location=embedded\n"
                        "Authority=Developer ID Application: Generated fixture\nTeamIdentifier=FIXTURE123\n")

            return install.check_signature_team(app, production, run)

        all_slices = [(path, architecture) for path in targets for architecture in architectures]
        self.assertEqual(check(True), "FIXTURE123")
        self.assertEqual(verified, all_slices)
        self.assertEqual(inspected, all_slices)
        for missing in all_slices:
            with self.subTest(path=missing[0].name, architecture=missing[1]), self.assertRaisesRegex(
                ValueError, f"Expected hardened runtime for {missing[0].name} \\({missing[1]}\\)"
            ):
                check(True, [missing])
        self.assertEqual(check(False, all_slices), "FIXTURE123")
        self.assertEqual(verified, [(app, architecture) for architecture in architectures])
        self.assertEqual(inspected, verified)

    def test_homebrew_writes_a_final_log_result_only_after_success(self):
        previous = self.root / "previous.zip"
        candidate = self.root / "candidate.zip"
        previous.touch()
        candidate.touch()
        release = {"commit": "1" * 40, "tag": "v0.4.95m2"}

        for success in (True, False):
            with self.subTest(success=success):
                out = self.root / str(success)
                argv = ["verify-install.py", "--brew", str(self.root / "brew"),
                        "--candidate", str(candidate), "--candidate-sha256", "2" * 64,
                        "--previous", str(previous), "--previous-release-build", "35",
                        "--source-commit", release["commit"], "--port-version", "0.4.95m2",
                        "--output", str(out)]

                def qualify(brew, output, previous_zip, candidate_zip, port, old, new, receipt, log):
                    receipt["architecture"] = "arm64"
                    print("Generated cleanup check", file=log)
                    if not success:
                        raise ValueError("Generated cleanup failure")

                with (patch.object(install.sys, "argv", argv),
                      patch.object(install.sys, "stderr"),
                      patch.object(install.os, "umask"),
                      patch.object(install.platform, "system", return_value="Darwin"),
                      patch.object(install, "inspect_archive", side_effect=[{"build": 1}, {"build": 36}]),
                      patch.object(install, "verify_release_ref", return_value=release),
                      patch.object(install, "qualify", side_effect=qualify)):
                    self.assertEqual(install.main(), 0 if success else 1)

                receipt = json.loads((out / "receipt.json").read_text())
                log = out / "install.log"
                self.assertEqual(log.read_text().splitlines()[0], "Generated cleanup check")
                if success:
                    self.assertEqual(receipt["result"], "passed")
                    self.assertEqual(log.read_text().splitlines()[-1], install.rehearsal_result_line(receipt))
                    self.assertEqual(install.file_digest(log), receipt["install_log_sha256"])
                    transcript = b"Generated cleanup check\n"
                    self.assertEqual(receipt["install_transcript_sha256"], hashlib.sha256(transcript).hexdigest())
                else:
                    self.assertEqual(receipt["result"], "failed")
                    self.assertEqual(log.read_text(), "Generated cleanup check\n")

    def test_compares_both_rehearsals_and_rejects_mismatched_evidence(self):
        commit, archive_sha = "1" * 40, "2" * 64
        helper_sha = "3" * 64
        port = "0.4.95m2"
        paths = []
        receipts = []

        def write_rehearsal(path, receipt):
            log = path.with_name("install.log")
            transcript = b"Generated rehearsal log\n"
            receipt["install_transcript_sha256"] = hashlib.sha256(transcript).hexdigest()
            log.write_bytes(transcript + (install.rehearsal_result_line(receipt) + "\n").encode())
            receipt["install_log_sha256"] = install.file_digest(log)
            path.write_text(json.dumps(receipt))

        for architecture in ("arm64", "x86_64"):
            root = self.root / architecture
            root.mkdir()
            path = root / "receipt.json"
            paths.append(path)
            current = {
                "architecture": architecture, "mode": "homebrew", "result": "passed",
                "source_commit_from_signing_record": commit, "release_ref": {"commit": commit, "tag": f"v{port}"},
                "port_version": port, "previous_release_build": 35,
                "verifier_sha256": install.file_digest(Path(install.__file__)),
                "macos": "15.7.9", "macos_build": "24G830",
                "candidate_archive": {"archive_sha256": archive_sha, "version": "0.4.95", "build": 36,
                                      "bundle_files": dict.fromkeys((install.PLIST, *self.executables), helper_sha)},
                "previous_archive": {"archive_sha256": install.PUBLISHED_SHA, "version": "0.1.0", "build": 1,
                                     "bundle_files": dict.fromkeys((install.PLIST, install.MAIN), "4" * 64)},
            }
            native = {"architecture": architecture, "version": "RUWAC 0.4.95",
                      "port_version": port, "sha256": helper_sha}
            for stage, build in (("fresh_install", 36), ("upgrade", 36), ("previous_install", 1), ("rollback", 1)):
                current[stage] = {"result": "passed", "build": build, "team": "FIXTURE123"}
                if build == 36:
                    current[stage]["hardened_runtime"] = True
                    current[stage]["native_cli"] = native
            receipts.append(current)
            write_rehearsal(path, current)

        def compare():
            return install.compare_install_receipts(*paths, commit, archive_sha)

        summary = compare()
        self.assertEqual(summary["source_commit"], commit)
        self.assertEqual(summary["candidate_sha256"], archive_sha)
        self.assertEqual(set(summary["native_receipts"]), {"arm64", "x86_64"})
        log = paths[1].with_name("install.log")
        log.write_bytes(log.read_bytes().replace(b"Generated rehearsal log", b"Altered rehearsal output"))
        changed = dict(receipts[1], install_log_sha256=install.file_digest(log))
        paths[1].write_text(json.dumps(changed))
        with self.assertRaisesRegex(ValueError, "transcript digest differs"):
            compare()
        write_rehearsal(paths[1], receipts[1])
        duplicated = '{"result":"failed",' + paths[1].read_text()[1:]
        paths[1].write_text(duplicated)
        with self.assertRaisesRegex(ValueError, "duplicate JSON key"):
            compare()
        write_rehearsal(paths[1], receipts[1])
        edited = dict(receipts[1], macos="26.6.1", macos_build="25G76")
        paths[1].write_text(json.dumps(edited))
        with self.assertRaisesRegex(ValueError, "final rehearsal result differs"):
            compare()
        cases = (
            (("architecture",), "arm64", "native x86_64"),
            (("release_ref", "commit"), "5" * 40, "source commit"),
            (("candidate_archive", "archive_sha256"), "5" * 64, "archive digests"),
            (("candidate_archive", "bundle_files", install.MAIN), "5" * 64, "archive manifest"),
            (("upgrade", "native_cli", "port_version"), "0.4.95m1", "CLI evidence"),
            (("upgrade", "native_cli", "sha256"), "5" * 64, "CLI evidence"),
            (("rollback", "result"), "failed", "rollback"),
            (("upgrade", "hardened_runtime"), False, "hardened runtime"),
            (("fresh_install", "team"), "DIFFERENT1", "Developer ID team"),
            (("verifier_sha256",), "5" * 64, "different install verifier"),
        )
        for keys, value, message in cases:
            changed = json.loads(json.dumps(receipts[1]))
            node = changed
            for key in keys[:-1]:
                node = node[key]
            node[keys[-1]] = value
            write_rehearsal(paths[1], changed)
            with self.subTest(keys=keys), self.assertRaisesRegex(ValueError, message):
                compare()
        write_rehearsal(paths[1], receipts[1])
        log = paths[1].with_name("install.log")
        log.write_text("Modified test log")
        with self.assertRaisesRegex(ValueError, "install log digest differs"):
            compare()
        edited["install_log_sha256"] = install.file_digest(log)
        paths[1].write_text(json.dumps(edited))
        with self.assertRaisesRegex(ValueError, "final rehearsal result differs"):
            compare()

    def test_checks_checksum_and_executable_mode(self):
        path, checksum = self.archive(self.entries)
        receipt = install.inspect_archive(path, checksum, self.version, self.executables)
        self.assertEqual(receipt["build"], 2)
        self.assertEqual(receipt["archive_sha256"], checksum)
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            install.inspect_archive(path, "0" * 64, self.version, self.executables)
        name, data, _ = self.entries[-1]
        path, checksum = self.archive([*self.entries[:-1], (name, data, self.regular)])
        with self.assertRaisesRegex(ValueError, "appropriate mode"):
            install.inspect_archive(path, checksum, self.version, self.executables)

    def test_rejects_ambiguous_or_unsafe_archive_paths(self):
        regular = self.regular
        cases = (
            ("Duplicate or colliding", [("Contents/info.plist", b"", regular)]),
            ("Unexpected archive entry path", [("../outside", b"", regular)]),
            ("Unexpected archive symlink", [("Link", b"elsewhere", stat.S_IFLNK | 0o777)]),
            ("collides with a parent", [("File", b"", regular), ("file/child", b"", regular)]),
            ("Colliding archive directory", [("Alias/one", b"", regular), ("alias/two", b"", regular)]),
            ("Colliding archive directory", [("Café/one", b"", regular), ("Cafe\u0301/two", b"", regular)]),
            ("Colliding archive directory", [("Alias/", b"", stat.S_IFDIR | 0o755),
                                             ("alias/child", b"", regular)]),
        )
        for error, entries in cases:
            with self.subTest(entries=entries):
                path, checksum = self.archive([*self.entries, *entries])
                with self.assertRaisesRegex(ValueError, error):
                    install.inspect_archive(path, checksum, self.version, self.executables)

    def test_projects_supplied_product_family_versions(self):
        for port, expected in (("0.4.95m2", "0.4.95"), ("0.4.96", "0.4.96"), ("0.4.96m1", "0.4.96"),
                               ("0.4.96m10", "0.4.96"), ("1.0.0m1", "1.0.0")):
            with self.subTest(port=port):
                self.assertEqual(install.native_version(port), expected)
        for port in ("0.4.96m0", "0.4.96m01", "0.4.096", "0.4.96m", "0.4.96i1"):
            with self.subTest(port=port), self.assertRaises(ValueError):
                install.native_version(port)

    def test_binds_project_metadata_and_build_to_the_tag(self):
        repo = self.root / "source"
        repo.mkdir()

        def git(*args):
            return subprocess.check_output(["git", "-C", str(repo), *args], text=True).strip()

        git("init", "--quiet")
        (repo / "engineering").mkdir()
        (repo / "engineering/upstream.json").write_text(json.dumps({"product_version": "1.2.3"}))
        (repo / "project.yml").write_text(
            '  MARKETING_VERSION: "1.2.3"\n  CURRENT_PROJECT_VERSION: "42"\n'
            '  RUWAC_PORT_REVISION: "1"\n  PRODUCT_BUNDLE_IDENTIFIER: com.pzb.ruwac.mac\n'
        )
        git("add", "engineering/upstream.json", "project.yml")
        git("-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "fixture")
        commit = git("rev-parse", "HEAD")
        # These synthetic identities exist only inside this temporary repository.
        git("-c", "tag.gpgSign=false", "tag", "v1.2.3m1")
        remote = self.root / "fixture.git"
        git("clone", "--quiet", "--bare", ".", str(remote))
        with patch.object(install, "DISTRIBUTION", repo / "Distribution"), patch.object(
            install, "GITHUB", str(remote.with_suffix(""))
        ):
            (repo / "Distribution").mkdir()
            result = install.verify_release_ref("1.2.3m1", commit, "1.2.3", 42)
            self.assertEqual(result, {"tag": "v1.2.3m1", "commit": commit, "public": True})
            with self.assertRaisesRegex(ValueError, "CURRENT_PROJECT_VERSION"):
                install.verify_release_ref("1.2.3m1", commit, "1.2.3", 43)
            with self.assertRaisesRegex(ValueError, "already points to"):
                install.verify_release_ref("1.2.3m1", "0" * 40, "1.2.3", 42)
            with self.assertRaisesRegex(ValueError, "missing"):
                install.verify_release_ref("1.2.3m2", commit, "1.2.3", 43)

    def test_checks_all_installed_bytes_and_paths(self):
        asset = "Contents/Resources/sample.txt"
        entries = [*self.entries, (asset, b"original", self.regular)]
        path, checksum = self.archive(entries)
        receipt = install.inspect_archive(path, checksum, self.version, self.executables)
        app = self.root / install.BUNDLE
        for name, data, _ in entries:
            file = app / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(data)
        expected = receipt["bundle_files"]
        install.check_installed_files(app, expected)

        file = app / asset
        file.write_bytes(b"modified")
        with self.assertRaisesRegex(ValueError, "Installed bytes differ"):
            install.check_installed_files(app, expected)
        file.unlink()
        with self.assertRaisesRegex(ValueError, "Installed bundle file list differs"):
            install.check_installed_files(app, expected)
        file.write_bytes(b"original")
        extra = app / "extra"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "Installed bundle file list differs"):
            install.check_installed_files(app, expected)
        extra.unlink()
        extra.symlink_to(file)
        with self.assertRaisesRegex(ValueError, "Unexpected installed symlink"):
            install.check_installed_files(app, expected)


if __name__ == "__main__":
    unittest.main()
