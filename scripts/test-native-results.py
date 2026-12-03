"""Exercise the mandatory Mac test gate with generated Xcode result records."""

from base64 import b64decode
from hashlib import sha256
import json
from pathlib import Path
from runpy import run_path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch


verifier = run_path(str(Path(__file__).with_name("verify-macos.py")))
required_app_tests = verifier["required_app_tests"]
matching_test_results = verifier["matching_test_results"]
require_passing_tests = verifier["require_passing_tests"]
record_app_test_results = verifier["record_app_test_results"]


class NativeResultsTests(unittest.TestCase):
    def setUp(self):
        args = SimpleNamespace(older_engine=True, previous_engine=True, fedora_secret_service=True, fedora_gnome_rdp=True)
        self.required = required_app_tests(args)

    def records(self):
        return [{"nodeType": "Test Case", "nodeIdentifier": f"RUWACMacTests/{name}()", "result": "Passed"}
                for name in self.required]

    def report(self, records):
        return {"testNodes": [{"nodeType": "Test Plan", "children": [
            {"nodeType": "Unit test bundle", "children": [{"nodeType": "Test Suite", "children": records}]}
        ]}]}

    def test_xcode_keeps_pinned_packages_out_of_the_shared_repository_cache(self):
        output = Path("evidence")
        for supplied in (None, Path("existing-clones")):
            with self.subTest(supplied=supplied):
                command = verifier["xcode_command"](output, Path("helpers"), supplied)
                self.assertEqual(command[command.index("-clonedSourcePackagesDirPath") + 1],
                                 str(supplied or output / "swift-packages"))
                self.assertIn("-disablePackageRepositoryCache", command)
                self.assertIn("-onlyUsePackageVersionsFromResolvedFile", command)
                self.assertIn("-disableAutomaticPackageResolution", command)

    def test_records_every_required_identifier_from_nested_results(self):
        passed = require_passing_tests(matching_test_results(self.report(self.records()), self.required))
        self.assertEqual(list(passed), self.required)
        self.assertTrue(all(row["result"] == "Passed" and row["identifier"].startswith("RUWACMacTests/")
                            for row in passed.values()))

    def test_generated_mac_cases_are_required_without_optional_endpoints(self):
        args = SimpleNamespace(older_engine=None, previous_engine=None, fedora_secret_service=None, fedora_gnome_rdp=None)
        names = required_app_tests(args)
        for name in (
            "DraftImageTests/attachesToLocalSSHAndNestedDraftsThroughTheGuardedRoutes",
            "PreviewTunnelTests/cancelledAttemptLeavesTheReplacementLoopbackTunnelUsable",
            "AgentsAndAppearanceTests/keepsUnavailableSavedAgentSessionsVisible",
            "RDPCanvasTests/exposesOnlyTheConnectedFrameInTheNativeAccessibilityTree",
            "RDPCanvasTests/renegotiatesScalingAtTheSameNativeViewportSize",
            "TerminalLinksTests/opensPlainAndExplicitDocumentLinksFromALiveLocalTerminal",
        ):
            with self.subTest(case=name):
                self.assertIn(name, names)
                rows = [case for case in self.records() if name not in case["nodeIdentifier"]]
                with self.assertRaisesRegex(RuntimeError, name):
                    require_passing_tests(matching_test_results(self.report(rows), names))

    def test_refuses_missing_or_nonpassing_required_results(self):
        name = self.required[0]
        for outcome in ("Failed", "Skipped", "Expected Failure", None):
            records = self.records()
            records[0]["result"] = outcome
            with self.subTest(outcome=outcome), self.assertRaisesRegex(RuntimeError, name):
                require_passing_tests(matching_test_results(self.report(records), self.required))
        with self.assertRaisesRegex(RuntimeError, name):
            require_passing_tests(matching_test_results(self.report(self.records()[1:]), self.required))

    def test_failure_receipt_keeps_outcomes_and_excludes_failure_text(self):
        required = self.required[0]
        other = self.required[1]
        records = self.records()
        records[0].update(result="Failed", details="generated private diagnostic")
        del records[1]
        checkpoint = {"required_app_tests": self.required}
        summary = {"passedTests": len(records) - 1, "failedTests": 1, "skippedTests": 0,
                   "testFailures": [{"failureText": "generated private diagnostic"}]}
        with patch.dict(record_app_test_results.__globals__, {
            "test_results": lambda bundle, section="summary": summary if section == "summary" else self.report(records),
        }):
            record_app_test_results(Path("fixture.xcresult"), checkpoint)
        observations = checkpoint["required_app_test_observations"]
        self.assertEqual(observations[required], [{"identifier": records[0]["nodeIdentifier"], "result": "Failed"}])
        self.assertEqual(observations[other], [])
        self.assertEqual(checkpoint["app_tests"]["failedTests"], 1)
        self.assertNotIn("generated private diagnostic", repr(checkpoint))
        with self.assertRaisesRegex(RuntimeError, required):
            require_passing_tests(observations)

    def test_other_suite_cannot_satisfy_missing_required_case(self):
        records = self.records()
        first = records[0]
        name = self.required[0]
        first["nodeIdentifier"] = "OtherSuite/" + name.split("/")[-1] + "()"
        with self.assertRaisesRegex(RuntimeError, name):
            require_passing_tests(matching_test_results(self.report(records), self.required))

    def test_refuses_ambiguous_results_even_if_one_attempt_passed(self):
        records = self.records()
        name = self.required[0]
        for outcome in ("Passed", "Failed"):
            with self.subTest(outcome=outcome), self.assertRaisesRegex(RuntimeError, name):
                repeated = {"nodeIdentifier": f"{name}()", "nodeType": "Test Case", "result": outcome}
                require_passing_tests(matching_test_results(self.report(records + [repeated]), self.required))


class NativeReceiptLogTests(unittest.TestCase):
    def test_log_fragments_round_trip_exact_safe_receipt_bytes(self):
        frames = run_path(str(Path(__file__).with_name("log-native-receipt.py")))["receipt_log_frames"]
        commit = "a" * 40
        receipt = {"schema": 1, "source_commit": commit, "executed_architecture": "x86_64", "status": "passed",
                   "fixture": "generated sample " * 400}
        raw = (json.dumps(receipt, indent=2) + "\n").encode()
        header, *parts = frames(raw, commit, "x86_64")
        self.assertEqual(header.split(), ["RUWAC_NATIVE_RECEIPT", sha256(raw).hexdigest(), str(len(raw)), str(len(parts))])
        self.assertGreater(len(parts), 1)
        fields = [part.split() for part in parts]
        self.assertEqual([int(field[1]) for field in fields], list(range(1, len(parts) + 1)))
        self.assertEqual(b64decode("".join(field[2] for field in fields), validate=True), raw)

    def test_log_refuses_mismatched_unknown_or_private_receipts(self):
        frames = run_path(str(Path(__file__).with_name("log-native-receipt.py")))["receipt_log_frames"]
        commit = "a" * 40
        receipt = {"schema": 1, "source_commit": commit, "executed_architecture": "arm64", "status": "failed"}
        replacements = ({"source_commit": "b" * 40}, {"executed_architecture": "x86_64"}, {"status": "incomplete"},
                        {"schema": True}, {"fixture": "/Users/" + "generated/private-path"})
        for replacement in replacements:
            with self.subTest(field=next(iter(replacement))), self.assertRaises(ValueError):
                list(frames(json.dumps(receipt | replacement).encode(), commit, "arm64"))
        encoded_path = json.dumps(receipt | replacements[-1]).replace("/", r"\u002f").encode()
        with self.assertRaisesRegex(ValueError, "privacy"):
            list(frames(encoded_path, commit, "arm64"))

    def test_log_refuses_duplicate_keys_at_any_depth(self):
        frames = run_path(str(Path(__file__).with_name("log-native-receipt.py")))["receipt_log_frames"]
        commit = "a" * 40
        receipt = {"schema": 1, "source_commit": commit, "executed_architecture": "arm64", "status": "passed"}
        prefix = json.dumps(receipt)[:-1]
        duplicate_inputs = (
            prefix + ', "status": "passed"}',
            prefix + ', "fixture": {"value": "first", "value": "last"}}',
        )
        for raw in duplicate_inputs:
            with self.subTest(raw=raw), self.assertRaisesRegex(ValueError, "duplicate JSON key"):
                next(frames(raw.encode(), commit, "arm64"))


class NativeProvenanceTests(unittest.TestCase):

    def test_native_toolchain_records_the_full_build_identity(self):
        observe = verifier["native_toolchain"]
        commands = {
            ("/usr/bin/sw_vers", "-buildVersion"): "24G830",
            ("xcodebuild", "-version"): "Xcode 26.3\nBuild version 17C529",
            ("rustc", "--version"): "rustc 1.100.1 (generated)",
        }
        with patch.dict(observe.__globals__, {"read": lambda *command: commands[command]}):
            self.assertEqual(observe(), {
                "macos_build": commands["/usr/bin/sw_vers", "-buildVersion"],
                "xcode": commands["xcodebuild", "-version"],
                "rust": commands["rustc", "--version"],
            })
            for command, version in tuple(commands.items()):
                with self.subTest(command=command):
                    commands[command] = ""
                    with self.assertRaisesRegex(RuntimeError, "build identity"):
                        observe()
                    commands[command] = version

    def test_replay_checks_each_source_and_native_environment_field(self):
        verify_replay = verifier["verify_replay_environment"]
        expected = {
            "schema": 1,
            "source_commit": "a" * 40,
            "source_tree": "b" * 40,
            "source_archive_sha256": "e" * 64,
            "driver_sha256": {"scripts/verify-macos.py": "f" * 64},
            "executed_architecture": "x86_64",
            "macos_build": "24G830",
            "xcode": "Xcode 26.3\nBuild version 17C529",
            "rust": "rustc 1.100.1 (generated)",
        }
        with TemporaryDirectory() as temp:
            path = Path(temp, "receipt.json")
            raw = json.dumps(expected).encode()
            path.write_bytes(raw)
            actual = expected.copy()
            verify_replay(path, actual)
            digest = sha256(raw).hexdigest()
            self.assertEqual(actual["reference_native_receipt_sha256"], digest)
            verifier["write_receipt"](Path(temp), {"status": "passed"}, replay_reference=digest)
            self.assertEqual(json.loads(path.read_bytes()), {"status": "passed", "reference_native_receipt_sha256": digest})
            for field in expected:
                with self.subTest(field=field):
                    modified = {key: value for key, value in expected.items() if key != field}
                    path.write_text(json.dumps(modified))
                    if field == "schema":
                        with self.assertRaisesRegex(ValueError, "schema"):
                            verify_replay(path, actual)
                    else:
                        with self.assertRaisesRegex(RuntimeError, field):
                            verify_replay(path, actual)
            path.write_bytes(raw)
            for field in ("executed_architecture", "macos_build", "xcode", "rust"):
                with self.subTest(mismatch=field), self.assertRaisesRegex(RuntimeError, field):
                    verify_replay(path, actual | {field: "different fixture value"})

    def test_driver_requires_the_committed_verifier_and_its_diagnostics_module(self):
        driver = verifier["verification_driver"]
        with TemporaryDirectory() as temp:
            checkout, frozen = (Path(temp) / name for name in ("checkout", "frozen"))
            files = ("scripts/verify-macos.py", "scripts/xctest_crash.py")
            for root in (checkout, frozen):
                (root / "scripts").mkdir(parents=True)
                for name in files:
                    (root / name).write_text(name)
            with patch.dict(driver.__globals__, {"ROOT": checkout}):
                self.assertEqual(set(driver(frozen)), set(files))
                for name in files:
                    with self.subTest(name=name):
                        (checkout / name).write_text("different bytes")
                        with self.assertRaisesRegex(RuntimeError, "selected commit"):
                            driver(frozen)
                        (checkout / name).write_text(name)

    def test_resources_must_match_source_in_every_build_and_archive(self):
        check = verifier["verify_app_resources"]
        with TemporaryDirectory() as temp:
            source = Path(temp) / "source"
            apps = [Path(temp) / name for name in ("Debug", "Release", "Unpacked")]
            trees = [source / "App/Resources", *(app / "Contents/Resources/Resources" for app in apps)]
            for tree in trees:
                (tree / "Primary").mkdir(parents=True)
                (tree / "Primary/fixture.py").write_bytes(b"fixture")
            self.assertEqual(set(check(source, *apps)), {"Primary/fixture.py"})
            for tree in trees[1:]:
                with self.subTest(build=tree):
                    item = tree / "Primary/fixture.py"
                    item.write_bytes(b"modified")
                    with self.assertRaises(RuntimeError):
                        check(source, *apps)
                    item.unlink()
                    item.symlink_to(trees[0] / "Primary/fixture.py")
                    with self.assertRaises(ValueError):
                        check(source, *apps)
                    item.unlink()
                    with self.assertRaises(ValueError):
                        check(source, *apps)
                    item.write_bytes(b"fixture")
                    extra = tree / "extra"
                    extra.touch()
                    with self.assertRaises(RuntimeError):
                        check(source, *apps)
                    extra.unlink()


if __name__ == "__main__":
    unittest.main()
