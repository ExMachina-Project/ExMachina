import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from uuid import UUID

import connection_reference_storage as storage


class AtomicStorageTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.target = Path(directory.name) / "状态.json"

    def test_creates_then_replaces_file(self):
        storage.write_atomic(self.target, b"first")
        self.assertEqual(self.target.read_bytes(), b"first")
        storage.write_atomic(self.target, b"second")
        self.assertEqual(self.target.read_bytes(), b"second")
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_failed_flush_keeps_original_and_removes_temporary(self):
        self.target.write_bytes(b"original")
        with patch.object(storage.os, "fsync", side_effect=OSError("flush failed")):
            with self.assertRaisesRegex(OSError, "flush failed"):
                storage.write_atomic(self.target, b"replacement")
        self.assertEqual(self.target.read_bytes(), b"original")
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_failed_replacement_removes_temporary(self):
        self.target.mkdir()
        with self.assertRaises(OSError):
            storage.write_atomic(self.target, b"invalid target")
        self.assertTrue(self.target.is_dir())
        self.assertEqual(list(self.target.parent.iterdir()), [self.target])

    def test_existing_temporary_file_is_left_intact(self):
        identifier = UUID(int=0)
        temporary = self.target.with_name(f".{identifier}.tmp")
        temporary.write_bytes(b"another writer")
        with patch.object(storage, "uuid4", return_value=identifier):
            with self.assertRaises(FileExistsError):
                storage.write_atomic(self.target, b"new writer")
        self.assertEqual(temporary.read_bytes(), b"another writer")
        self.assertFalse(self.target.exists())
