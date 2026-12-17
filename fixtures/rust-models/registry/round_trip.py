"""Exchange typed values between generated Python dataclasses and Rust models."""

import json
import subprocess
import sys

from catalog import Book, Matches, Search

query = {"queryText": "stories", "max-items": 0}
result = {
    "byCategory": {
        "fiction": [
            {"title": "A", "state": "in-stock"},
            {"title": "B", "state": "unknown", "subtitle": None},
            {"title": "C", "state": "on-order", "subtitle": ""},
        ],
        "history": [],
    },
    "nextPage": None,
}
search = Search.from_dict(query)
matches = Matches.from_dict(result)
assert isinstance(matches.byCategory["fiction"][0], Book)
payload = [search.to_dict(), matches.to_dict()]
assert payload == [query, result]
encoded = subprocess.check_output(
    [sys.argv[1], "run", "--quiet", "--locked"],
    cwd="consumer",
    input=json.dumps(payload).encode(),
)
request, response = json.loads(encoded)
assert [request, response] == [query, result]
assert Search.from_dict(request) == search
assert Matches.from_dict(response) == matches
