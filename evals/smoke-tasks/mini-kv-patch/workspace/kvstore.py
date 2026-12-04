"""Buggy key-value store: ignores TTL expiry and raises KeyError on missing delete."""

import json
import time


class KVStore:
    def __init__(self):
        self._data = {}

    def set(self, key, value, ttl=None, now=None):
        now = time.time() if now is None else now
        exp = None if ttl is None else now + float(ttl)
        self._data[key] = (value, exp)

    def get(self, key, default=None, now=None):
        if key not in self._data:
            return default
        return self._data[key][0]

    def delete(self, key, now=None):
        del self._data[key]
        return True

    def keys(self, now=None):
        return sorted(self._data.keys())

    def save(self, path, now=None):
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(self._data, fh)

    @classmethod
    def load(cls, path, now=None):
        store = cls()
        with open(path, "r", encoding="utf-8") as fh:
            raw = json.load(fh)
        for k, pair in raw.items():
            store._data[k] = (pair[0], pair[1])
        return store
