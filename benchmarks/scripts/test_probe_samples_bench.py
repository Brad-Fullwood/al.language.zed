"""Only successful, populated replies can contribute latency samples."""

import json
import subprocess
import unittest
from unittest.mock import Mock, patch

import lsp_bench
import symbol_bench


class TimedReplies(unittest.TestCase):
    def probe(self, replies, name="completion"):
        client = Mock()
        client.request.side_effect = [({"result": reply}, index) for index, reply in enumerate(replies)]
        return lsp_bench.measure_probe(client, name, "textDocument/" + name, {}, len(replies), 2)

    def test_an_empty_timed_reply_cannot_pass_after_a_good_warmup(self):
        hit = {"items": [{"label": "Customer"}]}
        sample = self.probe([hit, hit, {"items": []}, hit])
        self.assertEqual(sample["errors"], 1)
        self.assertEqual(sample["n"], 2)

    def test_empty_markdown_and_malformed_completions_are_not_hits(self):
        hover = {"contents": {"kind": "markdown", "value": "Customer"}}
        sample = self.probe([hover, {"contents": {"kind": "markdown", "value": " "}}], "hover")
        self.assertEqual(sample["errors"], 1)
        self.assertEqual(sample["n"], 0)
        sample = self.probe([[{"label": "Customer"}], [None], [{}]])
        self.assertEqual(sample["errors"], 2)

    def test_standard_list_and_completion_list_both_count(self):
        hit = [{"label": "Customer"}]
        sample = self.probe([hit, {"items": hit}, hit])
        self.assertEqual(sample["n"], 2)
        self.assertEqual(sample["errors"], 0)
        self.assertEqual(sample["result_size"], 1)

    def test_microsoft_labels_require_an_actual_label(self):
        hit = [{"label": {"label": "Entry No.", "description": ""}}]
        sample = self.probe([hit, hit, [{"label": {"description": "no label"}}]])
        self.assertEqual((sample["n"], sample["errors"]), (1, 1))

    def test_definitions_must_point_to_usable_locations_or_links(self):
        start = {"line": 0, "character": 12}
        end = {"line": 0, "character": 27}
        span = {"start": start, "end": end}
        location = {"uri": "file:///table.al", "range": span}
        link = {"targetUri": "file:///table.al", "targetRange": span}
        sample = self.probe([
            location, [link], [location], [{"range": span}], {"uri": "file:///x.al"},
            {**location, "range": {"start": end, "end": start}},
        ], "definition")
        self.assertEqual((sample["n"], sample["errors"]), (2, 3))

    def search(self, *replies):
        responses = [(4, subprocess.CompletedProcess([], 0, json.dumps(reply), "")) for reply in replies]
        with patch.object(symbol_bench, "run_checked", side_effect=responses), patch.object(
            symbol_bench, "N_QUERY", len(responses)
        ):
            return symbol_bench.measure_search("Customer")

    def test_current_cli_envelope_and_older_search_responses(self):
        rows = [{"id": 18, "name": "Customer", "kind": "Table"}]
        sample = self.search({"items": rows, "total": 1}, rows, {"results": rows})
        self.assertEqual(sample["n"], 2)
        self.assertEqual(sample["resultCount"], 1)

    def test_a_different_hit_with_the_same_count_is_rejected(self):
        first = [{"name": "Customer", "kind": "Table", "id": 18}]
        changed = [{"name": "Vendor", "kind": "Table", "id": 23}]
        with self.assertRaises(RuntimeError):
            self.search(first, changed)
        sample = self.probe([first, changed], "workspaceSymbol")
        self.assertEqual((sample["n"], sample["errors"]), (0, 1))
        # A tie reorder alone is fine.
        sample = self.probe([first + changed, changed + first], "workspaceSymbol")
        self.assertEqual((sample["n"], sample["errors"]), (1, 0))

    def test_each_timed_search_must_have_hits(self):
        rows = [{"name": "Customer", "kind": "Table", "id": 18}]
        for bad in ([], [None], [{}], {"results": []}, {"items": rows, "complete": False}):
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                self.search(rows, rows, bad)
