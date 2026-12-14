"""Fault injection for synthetic fixture evidence collection."""
import os
from pathlib import Path
import shutil
import stat
import tempfile
import traceback
import unittest
from unittest.mock import patch

from bridge_stdio import EvidencePreservationError, synthetic_directory


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.evidence = Path(self.temporary.name) / "evidence"
        self.evidence.mkdir(mode=0o700)
        environment = patch.dict(os.environ, BRIDGE_TEST_EVIDENCE=str(self.evidence))
        environment.start()
        self.addCleanup(environment.stop)

    def populate(self, directory):
        root = Path(directory)
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        (root / "state").mkdir(mode=0o700)
        (root / "state/jobs.db").write_bytes(b"synthetic database bytes")
        (root / "bridge.toml").write_bytes(b"synthetic configuration")
        return root

    def assert_protected(self, path, expected):
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), expected)

    def test_success_publishes_complete_private_copy(self):
        with synthetic_directory("bridge-evidence-test-") as directory:
            root = self.populate(directory)
        self.assertFalse(root.exists())
        saved = self.evidence / root.name
        self.assertEqual(list(self.evidence.iterdir()), [saved])
        self.assertEqual((saved / "state/jobs.db").read_bytes(), b"synthetic database bytes")
        self.assertIn("consistency is unverified", (saved / "COPY-NOTICE.txt").read_text())
        self.assert_protected(saved, 0o700)
        self.assert_protected(saved / "state", 0o700)
        self.assert_protected(saved / "state/jobs.db", 0o600)

    def test_staging_failure_preserves_original(self):
        with self.assertRaises(EvidencePreservationError) as failure:
            with synthetic_directory("bridge-evidence-test-") as directory:
                root = self.populate(directory)
                self.evidence.rmdir()
        self.assertTrue((root / "state/jobs.db").is_file())
        self.assert_protected(root, 0o700)
        self.assertIn(f"original retained at {root}", str(failure.exception))
        self.assertIn("incomplete copy: none", str(failure.exception))

    def test_discovery_failure_preserves_original(self):
        iterdir = Path.iterdir

        def fail_listing(directory):
            if directory.name == "state":
                raise PermissionError("synthetic evidence discovery failure")
            return iterdir(directory)

        with self.assertRaisesRegex(EvidencePreservationError, "synthetic evidence discovery failure"):
            with patch.object(Path, "iterdir", fail_listing):
                with synthetic_directory("bridge-evidence-test-") as directory:
                    root = self.populate(directory)
        self.assertTrue((root / "state/jobs.db").is_file())
        self.assertFalse((self.evidence / root.name).exists())

    def test_copy_failure_preserves_original_and_partial_copy(self):
        self.check_copy_failure(body_fails=False)

    def test_body_and_copy_failures_are_both_recorded(self):
        self.check_copy_failure(body_fails=True)

    def check_copy_failure(self, body_fails):
        copyfile = shutil.copyfile

        def fail_during_copy(source, destination):
            if source.name != "jobs.db":
                return copyfile(source, destination)
            destination.write_bytes(b"partial")
            raise OSError("synthetic copy failure")

        with self.assertRaises(EvidencePreservationError) as failure:
            with patch("bridge_stdio.shutil.copyfile", side_effect=fail_during_copy):
                with synthetic_directory("bridge-evidence-test-") as directory:
                    root = self.populate(directory)
                    if body_fails:
                        raise AssertionError("synthetic body failure")
        self.assertEqual((root / "state/jobs.db").read_bytes(), b"synthetic database bytes")
        self.assertFalse((self.evidence / root.name).exists())
        partial, = self.evidence.glob(f".{root.name}.partial-*")
        self.assert_protected(partial, 0o700)
        self.assert_protected(partial / "state/jobs.db", 0o600)
        self.assertEqual((partial / "state/jobs.db").read_bytes(), b"partial")
        self.assertIn(f"original retained at {root}", str(failure.exception))
        diagnostic = "".join(traceback.format_exception(type(failure.exception), failure.exception, None))
        self.assertIn("synthetic copy failure", diagnostic)
        if body_fails:
            self.assertIn("AssertionError: synthetic body failure", diagnostic)
