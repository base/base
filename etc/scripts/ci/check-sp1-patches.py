#!/usr/bin/env python3
"""Fail if SP1 guest crypto crates do not resolve to sp1-patches.

Cargo silently skips a patch whose version is not in the graph, so a crate can
still build from crates.io without zkVM precompile acceleration. This rejects
unused patches, any resolved copy of a patched crate (at any version) whose
source is not an sp1-patches git repository, and any guest binary missing the
required feature flags (`alloy-primitives/tiny-keccak`,
`alloy-primitives/map-foldhash`, `revm-precompile/bn`).
"""

from __future__ import annotations

import subprocess
import sys
import tomllib
from pathlib import Path

SP1_PATCHES_SOURCE = "git+https://github.com/sp1-patches/"
# `evm2 1.0.0` depends on `k256 0.14.0` and `p256 0.14.0`, which have no
# `sp1-patches` tags yet. The SP1 guest overrides `ecrecover` and `p256verify`
# in `BaseZkvmPrecompiles` using the SP1-patched `k256 0.13.4` and `p256 0.13.2`.
UNPATCHED_EVM2_EXEMPTIONS: set[tuple[str, str]] = {
    ("k256", "0.14.0"),
    ("p256", "0.14.0"),
}
REQUIRED_GUEST_FEATURES: dict[str, dict[str, set[str]]] = {
    "range": {
        "alloy-primitives": {"map-foldhash", "tiny-keccak"},
        "revm-precompile": {"bn"},
    },
    "aggregation": {
        "alloy-primitives": {"tiny-keccak"},
    },
}


def check_guest_features(manifest_path: Path) -> list[str]:
    """Verify each guest binary enables the features that route through SP1 patches."""
    errors: list[str] = []
    for guest, required in REQUIRED_GUEST_FEATURES.items():
        result = subprocess.run(
            [
                "cargo",
                "tree",
                "--locked",
                "--manifest-path",
                str(manifest_path),
                "-p",
                guest,
                "-e",
                "normal,no-proc-macro",
                "--prefix",
                "none",
                "--format",
                "{p} [{f}]",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            errors.append(f"cargo tree failed for {guest}: {result.stderr.strip()}")
            continue

        seen: dict[str, set[frozenset[str]]] = {}
        for raw_line in result.stdout.splitlines():
            line = raw_line.strip().removesuffix(" (*)")
            if not line or " [" not in line or not line.endswith("]"):
                continue
            pkg_part, feat_part = line.rsplit(" [", 1)
            name = pkg_part.split()[0]
            if name not in required:
                continue
            features = frozenset(f for f in feat_part[:-1].split(",") if f)
            seen.setdefault(name, set()).add(features)

        for crate, needed in required.items():
            feature_sets = seen.get(crate)
            if not feature_sets:
                errors.append(f"{guest}: missing dependency {crate}")
                continue
            for features in feature_sets:
                missing = sorted(needed - features)
                if missing:
                    errors.append(
                        f"{guest}: {crate} missing required feature(s): {', '.join(missing)}"
                    )
                    break
    return errors


def main() -> int:
    workspace = Path(sys.argv[1] if len(sys.argv) > 1 else "crates/proof/zk/programs/succinct")
    manifest_path = workspace / "Cargo.toml"
    manifest = tomllib.loads(manifest_path.read_text())
    lock = tomllib.loads((workspace / "Cargo.lock").read_text())

    git_patched = {
        spec.get("package", name)
        for name, spec in manifest["patch"]["crates-io"].items()
        if "git" in spec
    }
    path_patched = {
        spec.get("package", name)
        for name, spec in manifest["patch"]["crates-io"].items()
        if "path" in spec
    }
    other_patched = {
        spec.get("package", name)
        for name, spec in manifest["patch"]["crates-io"].items()
        if "git" not in spec and "path" not in spec
    }
    errors: list[str] = []
    if not git_patched:
        errors.append("no sp1-patches [patch.crates-io] git entries found")
    errors += [f"unsupported [patch.crates-io] entry: {name}" for name in sorted(other_patched)]
    errors += [
        f"unused patch: {entry['name']} {entry['version']}"
        for entry in lock.get("patch", {}).get("unused", [])
    ]
    errors += [
        f"{package['name']} {package['version']} resolves to {package.get('source', 'a path')}"
        for package in lock["package"]
        if package["name"] in git_patched
        and (package["name"], package["version"]) not in UNPATCHED_EVM2_EXEMPTIONS
        and not package.get("source", "").startswith(SP1_PATCHES_SOURCE)
    ]
    errors += [
        f"{package['name']} {package['version']} resolves to {package['source']} instead of a local path patch"
        for package in lock["package"]
        if package["name"] in path_patched and "source" in package
    ]
    errors += check_guest_features(manifest_path)

    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        print(
            "SP1 guest crypto crates must resolve to sp1-patches to use zkVM precompiles",
            file=sys.stderr,
        )
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
