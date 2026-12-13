"""Stdlib-only reader for a node's served llama-swap config (`llama/config.yaml`, `llama/nodes/<node>.config.yaml`).

A line parser for the files' fixed layout, following `control/catalog_intents.py` `parse_llama_config` (no YAML library: the
scheduled caller is stdlib-only and cron-run). It reads, per model key under the top-level `models:` map, the display `name`
and the `metadata:` block (the capability facts `docs/model-capabilities.md` pins; llama-swap relays the same block as
`meta.llamaswap`). The `metadata.sources` subtree is provenance only and is skipped, never parsed, whether the key is followed by a block, an anchor
(`sources: &name`) or an alias (`sources: *name`); no other key accepts an anchor or alias.

Unlike that precedent's fail-safe, a shape this reader does not recognise inside a key's metadata is recorded as that key's
error, and the join (`sources.py`) turns an error on a JOINED key into a run failure before the first write. A malformed block on
a key nobody joins never fails the run.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from .errors import SyncError

_MODEL_KEY_LINE = re.compile(r"^  ([A-Za-z0-9][A-Za-z0-9._-]*):\s*(?:#.*)?$")
_FIELD_LINE = re.compile(r"^( *)([A-Za-z_][A-Za-z0-9_]*):(?:\s+(.*?))?\s*$")
_INT = re.compile(r"^-?[0-9]+$")
_FLOAT = re.compile(r"^-?(?:[0-9]+\.[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?$|^-?[0-9]+[eE][-+]?[0-9]+$")
_BARE = re.compile(r"^[A-Za-z0-9_./+-][A-Za-z0-9_./+ -]*$")

METADATA_INDENT = 6
SKIPPED_SUBTREES = ("sources",)


@dataclass
class ServedModel:
    """One model key's display name and parsed metadata (or why the metadata could not be read)."""

    name: Optional[str] = None
    metadata: Optional[Dict[str, Any]] = None
    error: Optional[str] = None
    aliases: List[str] = field(default_factory=list)


@dataclass
class ServedConfig:
    path: str
    models: Dict[str, ServedModel] = field(default_factory=dict)

    def metadata_for(self, model_key: str) -> Tuple[Optional[str], Dict[str, Any]]:
        """(display name, metadata) for a joined key. Raises SyncError when the key is absent, has no metadata block, carries a
        shape this reader does not recognise, or lacks the facts the sync needs (`context_length` int, `input_modalities` list)."""
        model = self.models.get(model_key)
        if model is None:
            raise SyncError(f"served config {self.path}: model key {model_key!r} is not served there")
        if model.error is not None:
            raise SyncError(f"served config {self.path}: metadata of {model_key!r} cannot be read: {model.error}")
        meta = model.metadata
        if not meta:
            raise SyncError(f"served config {self.path}: model key {model_key!r} has no `metadata:` block")
        if not isinstance(meta.get("context_length"), int) or isinstance(meta.get("context_length"), bool):
            raise SyncError(f"served config {self.path}: {model_key!r} metadata has no integer `context_length`")
        if not isinstance(meta.get("input_modalities"), list):
            raise SyncError(f"served config {self.path}: {model_key!r} metadata has no `input_modalities` list")
        return model.name, meta


def _strip_comment(text: str) -> str:
    in_quote = False
    for i, ch in enumerate(text):
        if ch == '"':
            in_quote = not in_quote
        elif ch == "#" and not in_quote and (i == 0 or text[i - 1].isspace()):
            return text[:i].rstrip()
    return text.rstrip()


def _split_flow(inner: str) -> List[str]:
    items: List[str] = []
    buf = ""
    in_quote = False
    for ch in inner:
        if ch == '"':
            in_quote = not in_quote
        if ch == "," and not in_quote:
            items.append(buf.strip())
            buf = ""
            continue
        buf += ch
    if in_quote:
        raise ValueError(f"unterminated quote in [{inner}]")
    if buf.strip():
        items.append(buf.strip())
    return items


def parse_scalar(raw: str) -> Any:
    """One YAML scalar or flow list of scalars, as the files write them. Raises ValueError on anything else."""
    text = _strip_comment(raw)
    if text.startswith("[") and text.endswith("]"):
        return [parse_scalar(item) for item in _split_flow(text[1:-1])]
    if text.startswith('"'):
        if len(text) < 2 or not text.endswith('"'):
            raise ValueError(f"unterminated string {text!r}")
        return json.loads(text)
    if text in ("true", "false"):
        return text == "true"
    if text in ("null", "~"):
        return None
    if _INT.match(text):
        return int(text)
    if _FLOAT.match(text):
        return float(text)
    if text and _BARE.match(text):
        return text
    raise ValueError(f"unrecognised value {text!r}")


_ANCHOR_OR_ALIAS = re.compile(r"^[&*][A-Za-z0-9_-]+$")


def _is_open_or_anchor_or_alias(value: Optional[str]) -> bool:
    """True for what may follow a skipped key: nothing (a nested block), an anchor definition `&name` or an alias `*name`."""
    if value is None:
        return True
    text = _strip_comment(value)
    return text == "" or bool(_ANCHOR_OR_ALIAS.match(text))


def _parse_metadata(lines: List[str]) -> Dict[str, Any]:
    """Indentation-stack parse of a metadata block (two-space steps, `key: scalar` or `key:` opening a map)."""
    root: Dict[str, Any] = {}
    stack: List[Tuple[int, Dict[str, Any]]] = [(METADATA_INDENT, root)]
    skip_below: Optional[int] = None
    for line in lines:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if skip_below is not None:
            if indent > skip_below:
                continue
            skip_below = None
        m = _FIELD_LINE.match(line)
        if not m:
            raise ValueError(f"unrecognised line {line.strip()!r}")
        while stack and indent < stack[-1][0]:
            stack.pop()
        if not stack or indent != stack[-1][0]:
            raise ValueError(f"unexpected indentation on {line.strip()!r}")
        key, value = m.group(2), m.group(3)
        container = stack[-1][1]
        if key in container:
            raise ValueError(f"duplicate key {key!r}")
        if key in SKIPPED_SUBTREES and indent == METADATA_INDENT and _is_open_or_anchor_or_alias(value):
            skip_below = indent
            continue
        if value is None or _strip_comment(value) == "":
            child: Dict[str, Any] = {}
            container[key] = child
            stack.append((indent + 2, child))
            continue
        container[key] = parse_scalar(value)
    return root


def parse_served_config(text: str, path: str = "<config>") -> ServedConfig:
    config = ServedConfig(path=path)
    in_models = False
    current: Optional[ServedModel] = None
    block: Optional[List[str]] = None
    in_aliases = False

    def close_block() -> None:
        nonlocal block
        if current is not None and block is not None:
            try:
                current.metadata = _parse_metadata(block)
            except ValueError as exc:
                current.error = str(exc)
        block = None

    for line in text.splitlines():
        if line and not line[0].isspace() and not line.startswith("#"):
            close_block()
            in_models = line.rstrip() == "models:"
            current = None
            continue
        if not in_models:
            continue
        m = _MODEL_KEY_LINE.match(line)
        if m:
            close_block()
            current = ServedModel()
            config.models[m.group(1)] = current
            in_aliases = False
            continue
        if current is None:
            continue
        if block is not None:
            stripped = line.strip()
            indent = len(line) - len(line.lstrip(" "))
            if not stripped or stripped.startswith("#") or indent >= METADATA_INDENT:
                block.append(line)
                continue
            close_block()
        if line.rstrip() == "    metadata:":
            block = []
            in_aliases = False
            continue
        if line.rstrip() == "    aliases:":
            in_aliases = True
            continue
        if in_aliases and line.startswith("      - "):
            current.aliases.append(_strip_comment(line[8:]).strip())
            continue
        in_aliases = False
        nm = re.match(r"^    name:\s+(.*)$", line)
        if nm:
            try:
                value = parse_scalar(nm.group(1))
            except ValueError:
                value = None
            current.name = value if isinstance(value, str) else None
    close_block()
    return config


def load_served_config(path: Path) -> ServedConfig:
    """Read and parse one node's served config. An unreadable file is a SyncError (fail-closed)."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise SyncError(f"cannot read served config {path}: {exc}") from exc
    return parse_served_config(text, str(path))
