from pathlib import Path

import pytest

import musefs
from musefs import PLUGIN_API_VERSIONS, PLUGIN_NAME, PLUGIN_VERSION


def test_declares_only_the_api_floor():
    """Picard's loader intersects this list with picard.api_versions, which
    every 2.x release keeps back-filled to "2.0" — so the floor alone loads
    everywhere. A hand-extended list would reintroduce the per-release
    maintenance issue #140 complains about."""
    assert PLUGIN_API_VERSIONS == ["2.0"]


def test_the_manifest_agrees_with_the_constants():
    """Picard 3 reads the one, Picard 2 the other."""
    tomllib = pytest.importorskip("tomllib")
    manifest = tomllib.loads((Path(musefs.__file__).parent / "MANIFEST.toml").read_text())
    assert manifest["version"] == PLUGIN_VERSION
    assert manifest["name"] == PLUGIN_NAME
    assert manifest["api"] == ["3.0"]
