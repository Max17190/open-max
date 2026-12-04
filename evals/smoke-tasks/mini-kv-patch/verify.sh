#!/bin/sh
set -eu
python3 - <<'PY'
import os, tempfile
from kvstore import KVStore

s = KVStore()
s.set("b", 2, ttl=10, now=100.0)
s.set("a", 1, ttl=None, now=100.0)
assert s.get("b", now=105.0) == 2
assert s.keys(now=105.0) == ["a", "b"]
assert s.get("b", default="gone", now=110.0) == "gone"
assert s.keys(now=110.0) == ["a"]
assert s.delete("missing", now=110.0) is False
assert s.delete("b", now=110.0) is False
assert s.delete("a", now=110.0) is True
assert s.delete("a", now=110.0) is False

s.set("live", {"ok": True}, ttl=50, now=200.0)
s.set("stale", "old", ttl=5, now=200.0)
with tempfile.TemporaryDirectory() as d:
    p = os.path.join(d, "store.json")
    s.save(p, now=210.0)
    reloaded = KVStore.load(p, now=210.0)
    assert reloaded.keys(now=210.0) == ["live"]
    assert reloaded.get("live", now=210.0) == {"ok": True}
    assert reloaded.get("stale", now=210.0) is None
print("mini-kv-patch OK")
PY
