"""Machine-audited PostgreSQL differential conformance ruling ledger (`tests/pg_regress/rulings.toml`).

Replaces ad-hoc hardcoded differential diff allowances with a single stdlib `tomllib`-parsed
manifest that:
  1. Tracks exact per-ruling hit counts across differential suites.
  2. Fails CI on any `0`-hit stale ruling (so intentional diff exceptions never rot silently).
  3. Hard-refuses to mask `XX*` internal errors (`XX000`, `XX001`, `XX002`) or any SQLSTATE error
     plane, both statically at load time and at runtime via `is_forbidden_internal_sqlstate`.
"""

from __future__ import annotations

import decimal
import re
from collections.abc import Collection
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import tomllib

DEFAULT_RULINGS_PATH = Path(__file__).resolve().parents[1] / "tests" / "pg_regress" / "rulings.toml"

ALLOWED_PLANES: frozenset[str] = frozenset({"wire:oid", "rows:cell"})
ALLOWED_KINDS_BY_PLANE: dict[str, frozenset[str]] = {
    "wire:oid": frozenset({"oid-map", "oid-min"}),
    "rows:cell": frozenset({"dec-int-exact", "dec-flt-approx", "dec-scale-round"}),
}
ALLOWED_TOP_KEYS: frozenset[str] = frozenset({"version", "ruling"})
COMMON_RULING_KEYS: frozenset[str] = frozenset(
    {
        "id",
        "plane",
        "kind",
        "ref",
        "owner",
        "created",
        "stmt",
        "suites",
        "rationale",
    }
)
ALLOWED_KEYS_BY_PLANE_KIND: dict[tuple[str, str], frozenset[str]] = {
    ("wire:oid", "oid-map"): COMMON_RULING_KEYS | {"pg_oids", "rizz_oids"},
    ("wire:oid", "oid-min"): COMMON_RULING_KEYS | {"min_oid"},
    ("rows:cell", "dec-int-exact"): COMMON_RULING_KEYS | {"pg_tag", "rizz_tag"},
    ("rows:cell", "dec-flt-approx"): COMMON_RULING_KEYS | {"pg_tag", "rizz_tag"},
    ("rows:cell", "dec-scale-round"): COMMON_RULING_KEYS | {"pg_tag", "rizz_tag", "min_scale"},
}
ALLOWED_RULING_KEYS: frozenset[str] = frozenset().union(*ALLOWED_KEYS_BY_PLANE_KIND.values())
ALLOWED_NUMERIC_TAGS: frozenset[str] = frozenset({"DEC", "INT", "FLT"})
KNOWN_SUITES: frozenset[str] = frozenset(
    {"pg-regress", "tlp-4way", "isolation", "pgwire", "sqlsmith", "negative-diff"}
)
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
FORBIDDEN_INTERNAL_SQLSTATE_RE = re.compile(
    r"XX(?:[0-9A-Z]{3}|[0-9A-Z]{0,2}[.\*\+\?\(\[\{\\]|\*)"
    r"|\^XX"
    r"|X\{\s*2\s*(?:,\s*\d*\s*)?\}(?:[0-9A-Z]{1,3}|[.\*\+\?\(\[\{\\])?"
    r"|(?:\[X\]|\(X\)){2}",
    re.IGNORECASE,
)


class RulingConfigError(ValueError):
    """Raised when `rulings.toml` is malformed or attempts to mask forbidden error classes."""


def is_forbidden_internal_sqlstate(sqlstate: str | None) -> bool:
    """Return True if `sqlstate` is a PostgreSQL Class XX internal error (`XX000`, `XX001`, ...)."""
    if not sqlstate:
        return False
    return sqlstate.strip().upper().startswith("XX")


@dataclass
class Ruling:
    id: str
    plane: str
    kind: str
    ref: str
    owner: str
    created: str
    rationale: str = ""
    stmt_pattern: re.Pattern[str] | None = None
    pg_oids: frozenset[int] = frozenset()
    rizz_oids: frozenset[int] = frozenset()
    min_oid: int | None = None
    pg_tag: str | None = None
    rizz_tag: str | None = None
    min_scale: int | None = None
    suites: tuple[str, ...] = ("pg-regress",)
    hits: int = 0


def _reject_forbidden_text(field: str, value: str, ruling_id: str) -> None:
    if FORBIDDEN_INTERNAL_SQLSTATE_RE.search(value):
        raise RulingConfigError(
            f"ruling {ruling_id!r}: field {field!r} references forbidden XX* internal SQLSTATE"
        )


def _require_nonempty_str(raw: dict[str, Any], key: str, ctx: str) -> str:
    val = raw.get(key)
    if not isinstance(val, str) or not val.strip():
        raise RulingConfigError(f"{ctx}: missing or empty string field {key!r}")
    return val.strip()


def _parse_int_set(raw: dict[str, Any], key: str, ctx: str) -> frozenset[int]:
    val = raw.get(key)
    if not isinstance(val, list) or not val:
        raise RulingConfigError(f"{ctx}: {key!r} must be a non-empty list of positive integers")
    out: list[int] = []
    for item in val:
        if isinstance(item, bool) or not isinstance(item, int) or item <= 0:
            raise RulingConfigError(
                f"{ctx}: {key!r} entries must be positive integers, got {item!r}"
            )
        out.append(item)
    return frozenset(out)


def _parse_ruling(raw: Any, index: int) -> Ruling:
    if not isinstance(raw, dict):
        raise RulingConfigError(f"ruling[{index}]: entry must be a TOML table")
    unknown_keys = set(raw) - ALLOWED_RULING_KEYS
    if unknown_keys:
        raise RulingConfigError(
            f"ruling[{index}]: unknown/disallowed key(s): {', '.join(sorted(unknown_keys))}"
        )
    rid = _require_nonempty_str(raw, "id", f"ruling[{index}]")
    if not ID_RE.match(rid):
        raise RulingConfigError(f"ruling {rid!r}: id must match ^[a-z0-9][a-z0-9-]*$")
    _reject_forbidden_text("id", rid, rid)

    plane = _require_nonempty_str(raw, "plane", f"ruling {rid!r}")
    if plane not in ALLOWED_PLANES:
        raise RulingConfigError(
            f"ruling {rid!r}: plane {plane!r} is forbidden (allowed: {sorted(ALLOWED_PLANES)}; "
            "error/SQLSTATE masking is strictly prohibited)"
        )
    kind = _require_nonempty_str(raw, "kind", f"ruling {rid!r}")
    if kind not in ALLOWED_KINDS_BY_PLANE[plane]:
        raise RulingConfigError(
            f"ruling {rid!r}: kind {kind!r} is invalid for plane {plane!r} "
            f"(allowed: {sorted(ALLOWED_KINDS_BY_PLANE[plane])})"
        )
    disallowed_for_kind = set(raw) - ALLOWED_KEYS_BY_PLANE_KIND[(plane, kind)]
    if disallowed_for_kind:
        raise RulingConfigError(
            f"ruling {rid!r}: key(s) not allowed for ({plane!r}, {kind!r}): "
            f"{', '.join(sorted(disallowed_for_kind))}"
        )
    ref = _require_nonempty_str(raw, "ref", f"ruling {rid!r}")
    _reject_forbidden_text("ref", ref, rid)
    owner = _require_nonempty_str(raw, "owner", f"ruling {rid!r}")
    _reject_forbidden_text("owner", owner, rid)
    created = _require_nonempty_str(raw, "created", f"ruling {rid!r}")
    if not DATE_RE.match(created):
        raise RulingConfigError(f"ruling {rid!r}: created must be YYYY-MM-DD, got {created!r}")

    rationale = raw.get("rationale", "")
    if not isinstance(rationale, str):
        raise RulingConfigError(f"ruling {rid!r}: rationale must be a string")
    _reject_forbidden_text("rationale", rationale, rid)

    stmt_pattern: re.Pattern[str] | None = None
    if "stmt" in raw:
        stmt_raw = _require_nonempty_str(raw, "stmt", f"ruling {rid!r}")
        _reject_forbidden_text("stmt", stmt_raw, rid)
        try:
            stmt_pattern = re.compile(stmt_raw, re.IGNORECASE)
        except re.error as exc:
            raise RulingConfigError(
                f"ruling {rid!r}: invalid stmt regex {stmt_raw!r}: {exc}"
            ) from exc

    suites_raw = raw.get("suites", ["pg-regress"])
    if not isinstance(suites_raw, list) or not suites_raw:
        raise RulingConfigError(f"ruling {rid!r}: suites must be a non-empty list")
    suites: list[str] = []
    for s in suites_raw:
        if not isinstance(s, str) or s not in KNOWN_SUITES:
            raise RulingConfigError(
                f"ruling {rid!r}: unknown suite {s!r} (known: {sorted(KNOWN_SUITES)})"
            )
        suites.append(s)

    pg_oids: frozenset[int] = frozenset()
    rizz_oids: frozenset[int] = frozenset()
    min_oid: int | None = None
    pg_tag: str | None = None
    rizz_tag: str | None = None
    min_scale: int | None = None

    if plane == "wire:oid" and kind == "oid-map":
        pg_oids = _parse_int_set(raw, "pg_oids", f"ruling {rid!r}")
        rizz_oids = _parse_int_set(raw, "rizz_oids", f"ruling {rid!r}")
    elif plane == "wire:oid" and kind == "oid-min":
        mo = raw.get("min_oid")
        if isinstance(mo, bool) or not isinstance(mo, int) or mo <= 0:
            raise RulingConfigError(f"ruling {rid!r}: min_oid must be a positive integer")
        min_oid = mo
    elif plane == "rows:cell":
        if stmt_pattern is None:
            raise RulingConfigError(
                f"ruling {rid!r}: rows:cell rulings must specify a stmt pattern"
            )
        pg_tag = _require_nonempty_str(raw, "pg_tag", f"ruling {rid!r}")
        rizz_tag = _require_nonempty_str(raw, "rizz_tag", f"ruling {rid!r}")
        _reject_forbidden_text("pg_tag", pg_tag, rid)
        _reject_forbidden_text("rizz_tag", rizz_tag, rid)
        if pg_tag not in ALLOWED_NUMERIC_TAGS:
            raise RulingConfigError(
                f"ruling {rid!r}: invalid pg_tag {pg_tag!r} for numeric rows:cell ruling "
                f"(allowed: {sorted(ALLOWED_NUMERIC_TAGS)})"
            )
        if rizz_tag not in ALLOWED_NUMERIC_TAGS:
            raise RulingConfigError(
                f"ruling {rid!r}: invalid rizz_tag {rizz_tag!r} for numeric rows:cell ruling "
                f"(allowed: {sorted(ALLOWED_NUMERIC_TAGS)})"
            )
        if kind == "dec-scale-round":
            if pg_tag != "DEC" or rizz_tag != "DEC":
                raise RulingConfigError(
                    f"ruling {rid!r}: dec-scale-round requires pg_tag='DEC' and rizz_tag='DEC'"
                )
            ms = raw.get("min_scale")
            if isinstance(ms, bool) or not isinstance(ms, int) or ms <= 0:
                raise RulingConfigError(f"ruling {rid!r}: min_scale must be a positive integer")
            min_scale = ms

    return Ruling(
        id=rid,
        plane=plane,
        kind=kind,
        ref=ref,
        owner=owner,
        created=created,
        rationale=rationale.strip(),
        stmt_pattern=stmt_pattern,
        pg_oids=pg_oids,
        rizz_oids=rizz_oids,
        min_oid=min_oid,
        pg_tag=pg_tag,
        rizz_tag=rizz_tag,
        min_scale=min_scale,
        suites=tuple(suites),
    )


class RulingLedger:
    """In-memory matcher and hit counter backed by a validated `rulings.toml`."""

    def __init__(self, rulings: list[Ruling], source: Path | None = None) -> None:
        self.rulings: list[Ruling] = rulings
        self.source: Path | None = source
        self._wire_oid_rulings = [r for r in rulings if r.plane == "wire:oid"]
        self._cell_rulings = [r for r in rulings if r.plane == "rows:cell"]

    def reset_hits(self) -> None:
        for r in self.rulings:
            r.hits = 0

    def match_wire_oid(self, pg_oid: int, rizz_oid: int, sql: str | None) -> str | None:
        """Return matching ruling ID (incrementing its hit count) or `None`."""
        for r in self._wire_oid_rulings:
            if r.stmt_pattern is not None and (not sql or not r.stmt_pattern.search(sql)):
                continue
            if r.kind == "oid-map":
                if pg_oid in r.pg_oids and rizz_oid in r.rizz_oids:
                    r.hits += 1
                    return r.id
            elif r.kind == "oid-min":
                assert r.min_oid is not None
                if pg_oid >= r.min_oid and rizz_oid >= r.min_oid:
                    r.hits += 1
                    return r.id
        return None

    def match_cell_diff(
        self,
        pg_cell: tuple[Any, ...],
        rz_cell: tuple[Any, ...],
        sql: str | None,
        dec_ctx: decimal.Context,
    ) -> str | None:
        """Return matching ruling ID (incrementing its hit count) or `None`."""
        if not sql:
            return None
        round_ctx: decimal.Context | None = None
        for r in self._cell_rulings:
            if r.pg_tag != pg_cell[0] or r.rizz_tag != rz_cell[0]:
                continue
            if r.stmt_pattern is not None and not r.stmt_pattern.search(sql):
                continue
            if r.kind == "dec-int-exact":
                if pg_cell[1] == dec_ctx.normalize(decimal.Decimal(rz_cell[1])):
                    r.hits += 1
                    return r.id
            elif r.kind == "dec-flt-approx":
                if dec_ctx.normalize(decimal.Decimal(f"{float(pg_cell[1]):.9f}")) == rz_cell[1]:
                    r.hits += 1
                    return r.id
            elif r.kind == "dec-scale-round":
                assert r.min_scale is not None
                p_exp = pg_cell[1].as_tuple().exponent
                r_exp = rz_cell[1].as_tuple().exponent
                if (
                    isinstance(p_exp, int)
                    and isinstance(r_exp, int)
                    and p_exp < r_exp <= -r.min_scale
                ):
                    if round_ctx is None:
                        round_ctx = decimal.Context(
                            prec=dec_ctx.prec, rounding=decimal.ROUND_HALF_UP
                        )
                    rounded = pg_cell[1].quantize(
                        decimal.Decimal(1).scaleb(r_exp, context=round_ctx),
                        rounding=decimal.ROUND_HALF_UP,
                        context=round_ctx,
                    )
                    if dec_ctx.normalize(rounded) == rz_cell[1]:
                        r.hits += 1
                        return r.id
        return None

    def stale_rulings(self, executed_suites: Collection[str]) -> list[Ruling]:
        """Return rulings whose required suites all ran yet recorded zero hits."""
        ran = set(executed_suites)
        return [r for r in self.rulings if set(r.suites).issubset(ran) and r.hits == 0]

    def hit_summary(self) -> dict[str, int]:
        return {r.id: r.hits for r in self.rulings}


def load_rulings_text(text: str, *, source: Path | None = None) -> RulingLedger:
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as exc:
        raise RulingConfigError(
            f"failed to parse rulings TOML ({source or '<memory>'}): {exc}"
        ) from exc
    if not isinstance(data, dict):
        raise RulingConfigError("rulings TOML root must be a table")
    unknown_top = set(data) - ALLOWED_TOP_KEYS
    if unknown_top:
        raise RulingConfigError(
            f"unknown top-level key(s) in rulings TOML: {', '.join(sorted(unknown_top))}"
        )
    if data.get("version") != 1:
        raise RulingConfigError(
            f"unsupported rulings version: {data.get('version')!r} (expected 1)"
        )
    raw_list = data.get("ruling")
    if not isinstance(raw_list, list) or not raw_list:
        raise RulingConfigError("rulings TOML must define at least one [[ruling]] entry")

    rulings: list[Ruling] = []
    seen_ids: set[str] = set()
    for idx, entry in enumerate(raw_list):
        r = _parse_ruling(entry, idx)
        if r.id in seen_ids:
            raise RulingConfigError(f"duplicate ruling id: {r.id!r}")
        seen_ids.add(r.id)
        rulings.append(r)
    return RulingLedger(rulings, source=source)


def load_rulings(path: Path = DEFAULT_RULINGS_PATH) -> RulingLedger:
    if not path.is_file():
        raise RulingConfigError(f"rulings file not found: {path}")
    return load_rulings_text(path.read_text(encoding="utf-8"), source=path)
