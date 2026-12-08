"""A test-only socket driver against a real, offline-scripted host."""

import importlib.util
import io
import json
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]

EXAMPLE = ROOT / "tests/tooling/fixtures/host_client.py"
spec = importlib.util.spec_from_file_location("host_client", EXAMPLE)
host_client = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host_client)


class FirstPageTests(unittest.TestCase):
    def test_backpressure_retries_and_assembles_the_keyed_page(self):
        fixture = ROOT / "crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-host.jsonl"
        attached, first, last, *_ = map(json.loads, fixture.read_text().splitlines())
        anchor = (1 << 64) - 1
        last["items"][0]["key"]["anchor"] = anchor
        last["live_rows"][0]["row"]["anchor"] = anchor
        frames = [
            {"frame": "response", "id": 1, "outcome": {"refused": {"refusal": "backpressure"}}},
            attached | {"id": 2},
            first,
            last | {"attachment": 99},
            last,
        ]
        transport = Mock()
        transport.makefile.return_value = io.BytesIO(
            b"".join(json.dumps(frame).encode() + b"\n" for frame in frames)
        )
        with patch.object(host_client.socket, "socket", return_value=transport):
            client = host_client.Client("unused")
        with client:
            node = {"tree_id": "tree-1", "agent_id": "root"}
            page = client.attach_first_page(1, node)
        requests = [json.loads(call.args[0]) for call in transport.sendall.call_args_list]
        self.assertEqual(
            requests,
            [
                {"frame": "request", "id": 1, "op": {"op": "attach", "node": node}},
                {"frame": "request", "id": 2, "op": {"op": "attach", "node": node}},
                {"frame": "bye"},
            ],
        )
        self.assertEqual(page["items"], first["items"] + last["items"])
        self.assertEqual(page["live_rows"], {(anchor, "runtime", 0): 5})
        self.assertEqual(page["metadata"]["revision"], first["revision"])
        self.assertEqual(page["metadata"]["older_cursor"], first["older_cursor"])


if __name__ == "__main__":
    unittest.main()
