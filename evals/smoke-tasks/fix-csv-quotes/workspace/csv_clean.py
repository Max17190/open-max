"""Buggy CSV parser that breaks on quoted commas and escaped quotes."""

import json


def parse_rows(text: str):
    rows = []
    for line in text.splitlines():
        if not line.strip():
            continue
        rows.append(line.split(","))
    return rows


def summarize(path: str) -> str:
    with open(path, "r", encoding="utf-8") as fh:
        rows = parse_rows(fh.read())
    if not rows:
        return json.dumps({"columns": [], "rows": []})
    header = rows[0]
    records = [dict(zip(header, row)) for row in rows[1:]]
    return json.dumps({"columns": header, "rows": records})
