"""Built-in USD per 1M token price table and cost accounting."""

from __future__ import annotations

from dataclasses import dataclass
import math
from typing import Dict, Optional, Tuple


@dataclass(frozen=True)
class ModelPrice:
    """Per-1M-token USD rates for non-overlapping token buckets."""

    input_per_m: float
    cached_per_m: float
    output_per_m: float
    cache_write_per_m: Optional[float] = None
    source: str = "builtin"

    def effective_cache_write_per_m(self) -> float:
        return self.cache_write_per_m if self.cache_write_per_m is not None else self.input_per_m

    def to_dict(self) -> Dict[str, object]:
        data: Dict[str, object] = {
            "input_per_m": self.input_per_m,
            "cached_per_m": self.cached_per_m,
            "output_per_m": self.output_per_m,
            "source": self.source,
        }
        if self.cache_write_per_m is not None:
            data["cache_write_per_m"] = self.cache_write_per_m
        return data


# Built-in USD per 1M token table (input, cached_input, output, optional cache_write).
# Ordered by longest prefix match after provider-prefix stripping and lowercasing.
BUILTIN_PRICES: Dict[str, Tuple[float, float, float, Optional[float]]] = {
    # OpenAI GPT-6.2 / 6.1 / 6 / 5 families
    "gpt-6.2-pro": (15.0, 1.5, 120.0, None),
    "gpt-6.2-mini": (0.40, 0.04, 3.20, None),
    "gpt-6.2": (3.00, 0.30, 18.00, None),
    "gpt-6.1-sol": (2.50, 0.25, 15.00, None),
    "gpt-6.1-terra": (2.00, 0.20, 12.00, None),
    "gpt-6.1-mini": (0.35, 0.035, 2.80, None),
    "gpt-6.1": (2.50, 0.25, 15.00, None),
    "gpt-6-luna": (2.00, 0.20, 12.00, None),
    "gpt-6-mini": (0.30, 0.03, 2.40, None),
    "gpt-6": (2.00, 0.20, 12.00, None),
    "gpt-5.6": (2.00, 0.20, 12.00, None),
    "gpt-5.4-mini": (0.30, 0.03, 2.40, None),
    "gpt-5.4": (2.50, 0.25, 15.00, None),
    "gpt-5.3-codex": (1.75, 0.175, 14.00, None),
    "gpt-5.2-codex": (1.75, 0.175, 14.00, None),
    "gpt-5.2": (1.75, 0.175, 14.00, None),
    "gpt-5.1-codex": (1.25, 0.125, 10.00, None),
    "gpt-5.1": (1.25, 0.125, 10.00, None),
    "gpt-5-mini": (0.25, 0.025, 2.00, None),
    "gpt-5-nano": (0.05, 0.005, 0.40, None),
    "gpt-5": (1.25, 0.125, 10.00, None),
    "o3": (2.00, 0.50, 8.00, None),
    "o4-mini": (1.10, 0.275, 4.40, None),
    # Anthropic Claude families (cache_write = 1.25x input for 5m ephemeral cache)
    "claude-opus-5": (5.00, 0.50, 25.00, 6.25),
    "claude-sonnet-5": (3.00, 0.30, 15.00, 3.75),
    "claude-haiku-5": (1.00, 0.10, 5.00, 1.25),
    "claude-opus-4-6": (5.00, 0.50, 25.00, 6.25),
    "claude-opus-4-5": (5.00, 0.50, 25.00, 6.25),
    "claude-opus-4-1": (15.00, 1.50, 75.00, 18.75),
    "claude-opus-4": (15.00, 1.50, 75.00, 18.75),
    "claude-sonnet-4-6": (3.00, 0.30, 15.00, 3.75),
    "claude-sonnet-4-5": (3.00, 0.30, 15.00, 3.75),
    "claude-sonnet-4": (3.00, 0.30, 15.00, 3.75),
    "claude-haiku-4-5": (1.00, 0.10, 5.00, 1.25),
    "claude-3-7-sonnet": (3.00, 0.30, 15.00, 3.75),
    "claude-3-5-sonnet": (3.00, 0.30, 15.00, 3.75),
    "claude-3-5-haiku": (0.80, 0.08, 4.00, 1.00),
    # DeepSeek families
    "deepseek-v4.1-flash": (0.14, 0.014, 0.28, None),
    "deepseek-v4": (0.28, 0.028, 0.42, None),
    "deepseek-v3.2": (0.28, 0.028, 0.42, None),
    "deepseek-v3": (0.27, 0.07, 1.10, None),
    "deepseek-reasoner": (0.28, 0.028, 0.42, None),
    "deepseek-chat": (0.28, 0.028, 0.42, None),
    "deepseek-r1": (0.55, 0.14, 2.19, None),
    # GLM families
    "glm-5.3-flash": (0.15, 0.03, 0.60, None),
    "glm-5": (0.60, 0.12, 2.20, None),
    "glm-4.7": (0.60, 0.11, 2.20, None),
    "glm-4.5-air": (0.20, 0.04, 1.10, None),
    "glm-4.5": (0.60, 0.11, 2.20, None),
    "glm-4": (0.50, 0.10, 2.00, None),
}


def normalize_model_name(model: str) -> str:
    """Strip routing prefixes (`provider/`, `~`) and normalize separators."""
    cleaned = model.strip().lstrip("~")
    if "/" in cleaned:
        cleaned = cleaned.rsplit("/", 1)[-1]
    return cleaned.lower()


def parse_price_override(spec: str) -> ModelPrice:
    """Parse `--prices in,cached,out[,write]` in USD per 1M tokens."""
    parts = [p.strip() for p in spec.split(",")]
    if len(parts) not in (3, 4):
        raise ValueError(
            f"invalid --prices '{spec}': expected 'in,cached,out' or 'in,cached,out,write'"
        )
    values = []
    for raw in parts:
        try:
            val = float(raw)
        except ValueError as exc:
            raise ValueError(f"invalid --prices number '{raw}' in '{spec}'") from exc
        if not math.isfinite(val) or val < 0.0:
            raise ValueError(f"invalid --prices value '{raw}': must be finite and >= 0")
        values.append(val)
    write_rate = values[3] if len(values) == 4 else None
    return ModelPrice(
        input_per_m=values[0],
        cached_per_m=values[1],
        output_per_m=values[2],
        cache_write_per_m=write_rate,
        source="cli_override",
    )


def resolve_price(model: str, override: Optional[str] = None) -> Optional[ModelPrice]:
    """Resolve model pricing from CLI override or built-in prefix table."""
    if override:
        return parse_price_override(override)
    norm = normalize_model_name(model)
    norm_hyphen = norm.replace(".", "-")
    for candidate in (norm, norm_hyphen):
        if candidate in BUILTIN_PRICES:
            inp, cached, out, write = BUILTIN_PRICES[candidate]
            return ModelPrice(inp, cached, out, write, source=f"builtin:{candidate}")
    # Longest-prefix match on normalized name (supporting dotted or hyphenated Claude/GPT tags).
    best_key: Optional[str] = None
    for key in BUILTIN_PRICES:
        key_hyphen = key.replace(".", "-")
        if (
            norm.startswith(key)
            or norm_hyphen.startswith(key_hyphen)
        ):
            if best_key is None or len(key) > len(best_key):
                best_key = key
    if best_key is not None:
        inp, cached, out, write = BUILTIN_PRICES[best_key]
        return ModelPrice(inp, cached, out, write, source=f"builtin:{best_key}")
    return None


lookup_price = resolve_price


def require_price_for_run(
    model: str,
    override: Optional[str] = None,
    *,
    allow_unpriced: bool = False,
) -> Optional[ModelPrice]:
    """Resolve model price; fail closed on paid runs when the model is unlisted and --prices is omitted."""
    price = resolve_price(model, override=override)
    if price is None and not allow_unpriced:
        raise ValueError(
            f"unlisted model {model!r} has no built-in pricing; pass "
            f"--prices in,cached,out[,write] (USD per 1M tokens) so spend metering "
            f"and --cap-usd can be enforced (or use --mock-upstream for offline E2E)"
        )
    return price


def compute_cost_usd(
    price: Optional[ModelPrice],
    uncached_input_tokens: int,
    cached_input_tokens: int,
    output_tokens: int,
    cache_write_tokens: int = 0,
) -> float:
    """Compute USD cost for normalized, non-overlapping token counts."""
    if price is None:
        return 0.0
    uncached = max(0, int(uncached_input_tokens))
    cached = max(0, int(cached_input_tokens))
    write = max(0, int(cache_write_tokens))
    output = max(0, int(output_tokens))
    return (
        uncached * price.input_per_m
        + cached * price.cached_per_m
        + write * price.effective_cache_write_per_m()
        + output * price.output_per_m
    ) / 1_000_000.0
