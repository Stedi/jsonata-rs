"""Exercise large-file failure handling without building engines or loading large files."""

import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

import large


class LargeFileTests(unittest.TestCase):
    def test_failure_discards_earlier_rounds_and_only_affects_one_cell(self):
        calls = 0

        def run(engine, source, query, expected, timeout):
            nonlocal calls
            if engine == "jsonata-js" and query == large.QUERIES["sort"]:
                calls += 1
                if calls == 2:
                    raise subprocess.TimeoutExpired(engine, timeout)
            return {"seconds": 1, "cpu": 2, "peak_bytes": large.MIB}

        with tempfile.TemporaryDirectory() as tmp, patch.object(large, "sample", run):
            with redirect_stderr(io.StringIO()):
                rows = list(large.measure(Path(tmp), 1, rounds=3, timeout=5))
        self.assertEqual(calls, 2)
        for _, _, name, _, results in rows:
            for engine, samples in results.items():
                if engine == "jsonata-js" and name == "sort":
                    self.assertIsNone(samples)
                else:
                    self.assertEqual(len(samples), 3)
        output = io.StringIO()
        with redirect_stdout(output):
            large.report(rows)
        failures = [line for line in output.getvalue().splitlines() if "Failed" in line]
        self.assertEqual(len(failures), 3)  # Elapsed time, memory and CPU.
        for line in failures:
            self.assertIn("| sort |", line)
            self.assertEqual(line.split("|")[-4].strip(), "Failed")

    def test_crash_or_invalid_metrics_never_produce_a_timing(self):
        for status, stdout in [
            (1, b""),
            (-9, b""),
            (0, b"not JSON"),
            (0, b'{"seconds":1,"peak_bytes":1}'),
            (0, b'{"seconds":NaN,"cpu":1,"peak_bytes":1}'),
        ]:
            result = subprocess.CompletedProcess([], status, stdout, b"")
            with self.subTest(status=status, stdout=stdout):
                with patch.object(subprocess, "run", return_value=result):
                    with self.assertRaises(ValueError):
                        large.sample("jsonata-js", "input", "$", "expected", 5)
