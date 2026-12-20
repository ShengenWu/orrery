#!/usr/bin/env python3
"""Generate or verify the bundled notices using the local Cargo cache and Rust sysroot."""

# Scope: the aarch64-apple-darwin normal dependency closure of qb-cli's qb
# binary. Exclude dev and build edges, proc macros and their dependencies,
# and first-party workspace crates. Swift has no external dependencies, and
# Python runtime dependencies such as pyarrow are installed separately.

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib


ROOT = Path(__file__).resolve().parent.parent
TARGET = "aarch64-apple-darwin"
LICENSE_PREFIXES = ("license", "copying", "notice")
SPDX_FALLBACKS = {
    # The crates.io archive for this version omits its upstream Apache-2.0
    # license file. Use the unmodified text from this SPDX License List release.
    ("flatbuffers", "25.12.19"): (
        "Apache-2.0",
        "licenses/Apache-2.0.txt",
        "https://raw.githubusercontent.com/spdx/license-list-data/v3.28.0/text/Apache-2.0.txt",
    ),
}
RUST_LICENSE_LAYOUTS = (
    ("legacy", ("COPYRIGHT", "LICENSE-MIT", "LICENSE-APACHE")),
    ("rust-docs", ("COPYRIGHT-library.html", "licenses/MIT.txt", "licenses/Apache-2.0.txt")),
)
CHART_JS = "app/Sources/QuantBenchApp/Resources/ChartWeb/lightweight-charts.standalone.production.js"


def command(*args):
    return subprocess.check_output(args, cwd=ROOT)


def rust_license_files():
    with (ROOT / "rust-toolchain.toml").open("rb") as config:
        channel = tomllib.load(config)["toolchain"]["channel"]
    rustc_version = command("rustc", "-V").decode("utf-8").rstrip("\n")
    match = re.match(r"rustc (\S+)", rustc_version)
    if match is None or match[1] != channel:
        raise ValueError(f"expected Rust {channel}, got {rustc_version!r}. Use the pinned toolchain in rust-toolchain.toml.")

    sysroot = Path(command("rustc", "--print", "sysroot").decode("utf-8").rstrip("\n"))
    prefix = Path("share/doc/rust")
    missing = []
    for layout, names in RUST_LICENSE_LAYOUTS:
        relative_paths = [prefix / name for name in names]
        invalid = [path for path in relative_paths
                   if (sysroot / path).is_symlink() or not (sysroot / path).is_file()]
        if not invalid:
            return rustc_version, layout, [(path.as_posix(), (sysroot / path).read_bytes())
                                           for path in relative_paths]
        missing.append(f"{layout}: {', '.join(str(path) for path in invalid)}")
    raise ValueError("no complete Rust standard library license layout. Missing or non-regular files: "
                     + "; ".join(missing))


def crate_closure():
    metadata = json.loads(command(
        "cargo", "metadata", "--offline", "--locked", "--format-version", "1",
        "--manifest-path", "engine/Cargo.toml", "--filter-platform", TARGET,
    ))
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    workspace = set(metadata["workspace_members"])
    roots = [package_id for package_id in workspace if packages[package_id]["name"] == "qb-cli"
             and any(target["name"] == "qb" and "bin" in target["kind"]
                     for target in packages[package_id]["targets"])]
    if len(roots) != 1:
        raise ValueError("expected exactly one workspace qb-cli package with a qb binary target")

    seen = set()
    pending = roots
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        seen.add(package_id)
        for dep in nodes[package_id]["deps"]:
            target_id = dep["pkg"]
            if (any(kind["kind"] is None for kind in dep["dep_kinds"])
                    and not any("proc-macro" in target["kind"] for target in packages[target_id]["targets"])):
                pending.append(target_id)
    return sorted((packages[package_id] for package_id in seen - workspace),
                  key=lambda package: (package["name"], package["version"]))


def text_file(path):
    if not path.is_file():
        return None
    body = path.read_bytes()
    if not body or b"\0" in body:
        return None
    try:
        body.decode("utf-8")
    except UnicodeDecodeError:
        return None
    return body


def selected_license(expression):
    # Older crates use a slash as an OR separator. A flat list of alternatives
    # is sufficient for the pinned graph. Review more complex future inputs.
    alternatives = re.split(r"\s+OR\s+|/", expression)
    if len(alternatives) == 1:
        return None
    if all(re.fullmatch(r"[\w.+-]+", entry.strip()) for entry in alternatives):
        for license_id in ("Apache-2.0", "MIT"):
            if license_id in (entry.strip() for entry in alternatives):
                return license_id
    raise ValueError(f"needs an explicit license selection for {expression!r}")


def append_original(output, label, body):
    output.extend(f"\n--- {label} ---\n".encode("utf-8"))
    output.extend(body)
    if not body.endswith(b"\n"):
        output.extend(b"\n")


def append_crates(output, crates):
    missing = []
    for package in crates:
        name, version = package["name"], package["version"]
        label = f"{name} {version}"
        expression = package["license"]
        if not expression:
            raise ValueError(f"{label} has no license expression in cargo metadata")
        selected = selected_license(expression)
        output.extend(f"\n== {label} ==\nLicense expression: {expression}\n".encode("utf-8"))
        if selected:
            output.extend(f"Selected license: {selected}\n".encode("utf-8"))
        if name == "option-ext":
            repository = package["repository"]
            if expression != "MPL-2.0" or not repository or not repository.strip():
                raise ValueError(f"{label} requires MPL-2.0 and a source repository in cargo metadata")
            output.extend(f"Source code: {repository}\n".encode("utf-8"))

        directory = Path(package["manifest_path"]).parent
        has_license = False
        for path in sorted(directory.iterdir(), key=lambda path: (path.name.lower(), path.name)):
            if not path.name.lower().startswith(LICENSE_PREFIXES):
                continue
            body = text_file(path)
            if body is not None:
                append_original(output, path.name, body)
                has_license |= path.name.lower().startswith(("license", "copying"))

        fallback = SPDX_FALLBACKS.get((name, version))
        if not has_license and fallback and fallback[0] == expression:
            _, relative_path, source = fallback
            body = text_file(ROOT / relative_path)
            if body is not None:
                output.extend(f"\nSPDX fallback source: {source}\n".encode("utf-8"))
                append_original(output, relative_path, body)
                has_license = True
        if not has_license:
            missing.append(label)
    if missing:
        raise ValueError("missing license files for: " + ", ".join(missing))


def generate():
    rustc_version, layout, rust_files = rust_license_files()
    crates = crate_closure()
    output = bytearray(
        f"Third-Party Licenses for Quant-Bench\n"
        f"Generated by scripts/generate-third-party-licenses.py.\n"
        f"Cargo scope: {len(crates)} third-party crates in the {TARGET} qb binary's\n"
        f"normal dependency closure, excluding proc macros and build/dev dependencies.\n"
        f"\n== Rust standard library ==\n"
        f"Toolchain: {rustc_version}\n"
        f"License file layout: {layout} (paths relative to the rustc sysroot)\n"
        f"License expression: Apache-2.0 OR MIT\n"
        f"Selected license: Apache-2.0\n".encode("utf-8")
    )
    for label, body in rust_files:
        append_original(output, label, body)

    chart = (ROOT / CHART_JS).read_bytes()
    header = re.match(rb"/\*!.*?\*/", chart, re.DOTALL)
    if not header or "TradingView Lightweight Charts™ v4.2.3".encode() not in header[0] or b"Apache License 2.0" not in header[0]:
        raise ValueError(f"missing expected TradingView v4.2.3 copyright and license header in {CHART_JS}")
    output.extend("\n== TradingView Lightweight Charts™ v4.2.3 ==\nLicense expression: Apache-2.0\n"
                  "License text: https://www.apache.org/licenses/LICENSE-2.0\n".encode("utf-8"))
    append_original(output, "Bundled JavaScript copyright header", header[0])
    append_original(output, "Apache-2.0 license text", dict(rust_files)[
        "share/doc/rust/" + dict(RUST_LICENSE_LAYOUTS)[layout][2]])

    append_crates(output, crates)
    return output


def check_bytes(path, expected, reference):
    if not path.is_file():
        print(f"Missing {path.relative_to(ROOT)}", file=sys.stderr)
        return False
    actual = path.read_bytes()
    if actual == expected:
        print(f"OK {path.relative_to(ROOT)} matches {reference} byte for byte")
        return True
    offset = next((index for index, (left, right) in enumerate(zip(actual, expected)) if left != right),
                  min(len(actual), len(expected)))
    print(f"{path.relative_to(ROOT)} differs from {reference} at byte offset {offset} "
          f"(actual {len(actual)} bytes, expected {len(expected)} bytes)", file=sys.stderr)
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="verify notices and SDK LICENSE without writing files")
    args = parser.parse_args()
    output_path = ROOT / "THIRD_PARTY_LICENSES"
    try:
        generated = generate()
        if args.check:
            notices_ok = check_bytes(output_path, generated, "offline regeneration")
            sdk_ok = check_bytes(ROOT / "sdk/python/LICENSE", (ROOT / "LICENSE").read_bytes(), "root LICENSE")
            return 0 if notices_ok and sdk_ok else 1
        output_path.write_bytes(generated)
        print(f"Wrote {output_path.name} ({len(generated)} bytes)")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"License generation failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
