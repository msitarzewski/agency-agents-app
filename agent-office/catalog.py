"""Loads the agency-agents persona catalog that ships with the Tauri app.

Reuses the app's bundled corpus (src-tauri/resources/corpus-baseline) and its
division metadata (src-tauri/data/agency-categories.json) instead of keeping a
second copy, so the office always staffs the same agents the installer offers.
"""

from __future__ import annotations

import json
import os
import re
from dataclasses import dataclass, field
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CORPUS = REPO_ROOT / "src-tauri" / "resources" / "corpus-baseline"
DEFAULT_DIVISIONS = REPO_ROOT / "src-tauri" / "data" / "agency-categories.json"

LEAD_SLUG = "agents-orchestrator"

_FRONTMATTER = re.compile(r"\A---\s*\n(.*?)\n---\s*\n?(.*)\Z", re.DOTALL)


@dataclass
class Persona:
    slug: str
    name: str
    division: str
    description: str
    emoji: str
    color: str
    vibe: str
    body: str = field(repr=False)

    def public(self) -> dict:
        return {
            "slug": self.slug,
            "name": self.name,
            "division": self.division,
            "description": self.description,
            "emoji": self.emoji,
            "color": self.color,
            "vibe": self.vibe,
        }


@dataclass
class Catalog:
    personas: dict[str, Persona]
    divisions: dict[str, dict]

    @property
    def lead(self) -> Persona:
        return self.personas[LEAD_SLUG]

    def public(self) -> dict:
        present = sorted({p.division for p in self.personas.values()})
        return {
            "lead": LEAD_SLUG,
            "divisions": [
                {"id": d, **self.divisions.get(d, {"label": d.replace("-", " ").title(), "color": "#64748B"})}
                for d in present
            ],
            "agents": [p.public() for p in sorted(self.personas.values(), key=lambda p: (p.division, p.name))],
        }


def _parse(path: Path, division: str) -> Persona | None:
    text = path.read_text(encoding="utf-8")
    match = _FRONTMATTER.match(text)
    if not match:
        return None
    try:
        meta = yaml.safe_load(match.group(1)) or {}
    except yaml.YAMLError:
        return None
    if not isinstance(meta, dict) or not meta.get("name"):
        return None
    return Persona(
        slug=path.stem,
        name=str(meta["name"]).strip(),
        division=division,
        description=str(meta.get("description", "")).strip(),
        emoji=str(meta.get("emoji", "🤖")).strip() or "🤖",
        color=str(meta.get("color", "gray")).strip(),
        vibe=str(meta.get("vibe", "")).strip(),
        body=match.group(2).strip(),
    )


def load_catalog() -> Catalog:
    corpus = Path(os.environ.get("OFFICE_CORPUS_DIR", DEFAULT_CORPUS))
    divisions_file = Path(os.environ.get("OFFICE_DIVISIONS_FILE", DEFAULT_DIVISIONS))

    divisions: dict[str, dict] = {}
    if divisions_file.exists():
        divisions = json.loads(divisions_file.read_text(encoding="utf-8")).get("categories", {})

    personas: dict[str, Persona] = {}
    for path in sorted(corpus.glob("*/*.md")):
        division = path.parent.name
        if division == "scripts":
            continue
        persona = _parse(path, division)
        if persona:
            personas[persona.slug] = persona

    if LEAD_SLUG not in personas:
        raise RuntimeError(f"Lead persona '{LEAD_SLUG}' not found in {corpus}")
    return Catalog(personas=personas, divisions=divisions)
