#!/bin/sh
set -eu
python3 - <<'PY'
import json, tempfile, os
from csv_clean import parse_rows, summarize

rows = parse_rows('a,b,c\n"x,y","he said ""hi""",z\n')
assert rows == [["a", "b", "c"], ["x,y", 'he said "hi"', "z"]], rows

multiline = parse_rows('k,v\n1,"hello\nworld"\n')
assert multiline == [["k", "v"], ["1", "hello\nworld"]], multiline

data = json.loads(summarize("/workspace/sample.csv"))
assert data["columns"] == ["name", "city", "note"], data
assert len(data["rows"]) == 2, data
assert data["rows"][0]["city"] == "London, UK", data
assert data["rows"][0]["note"] == 'Likes "math" and engines', data
assert data["rows"][1]["note"] == "Line one\nline two", data

with tempfile.NamedTemporaryFile("w", suffix=".csv", delete=False) as tf:
    empty_path = tf.name
try:
    empty = json.loads(summarize(empty_path))
    assert empty == {"columns": [], "rows": []}, empty
finally:
    os.unlink(empty_path)
print("fix-csv-quotes OK")
PY
