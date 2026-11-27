"""Builds THIRD-PARTY-NOTICES.md for Muhatap from `cargo metadata` and the licence files of every crate that ends
up in the Windows executables (build and dev dependencies are left out).

Developer tool, not part of the app. Usage, from the repository root:

    cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc > meta.json
    python scripts/notices.py meta.json > THIRD-PARTY-NOTICES.md

Identical licence texts are printed once with the list of crates that carry them.
"""
import json
import sys
from collections import defaultdict
from pathlib import Path

LICENCE_PREFIXES = ("license", "licence", "copying", "notice", "copyright", "unlicense")

HEADER = """# Third-party notices

Muhatap is free software under the GNU General Public License v3.0 or later (see `LICENSE`). The Windows
executables include the Rust crates listed below. Their licences are permissive or weak-copyleft and compatible
with the GPL; each licence text is reproduced once, followed by the crates it covers.

## Components that are not part of the executables

Muhatap downloads these on first run, from their publishers, into its own folder. They are separate programs or
data files, are not modified, and keep their own licences:

| Component | Publisher | Licence |
| --- | --- | --- |
| whisper.cpp (`whisper-server` and its libraries) | ggml-org, https://github.com/ggml-org/whisper.cpp | MIT |
| Whisper speech models (ggml format) | OpenAI (weights), converted by the whisper.cpp project, https://huggingface.co/ggerganov/whisper.cpp | MIT |
| Android SDK Platform-Tools (`adb`) | Google, https://developer.android.com/tools/releases/platform-tools | Android Software Development Kit License |

## Code adapted from other projects

The phone helper (`phone/CallWatcher.java`, `phone/CallRecorder.java`) adapts the system-context workaround of
scrcpy (Copyright (C) 2018 Genymobile, Copyright (C) 2018-2024 Romain Vimont), licensed under the Apache License,
Version 2.0, https://github.com/Genymobile/scrcpy.

## Fonts

The user interface embeds the default fonts of egui (`epaint_default_fonts`): Ubuntu Light (Ubuntu Font Licence
1.0), Hack (MIT), Noto Emoji (SIL Open Font License 1.1) and emoji-icon-font (MIT / SIL OFL 1.1). Their licence texts
are in the `epaint_default_fonts` entry below.

## Rust crates

| Crate | Version | Licence |
| --- | --- | --- |
"""


def runtime_packages(meta):
    pk = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen, stack = set(), [root]
    while stack:
        i = stack.pop()
        if i in seen:
            continue
        seen.add(i)
        for d in nodes[i]["deps"]:
            if all(k["kind"] in ("dev", "build") for k in d["dep_kinds"]):
                continue
            stack.append(d["pkg"])
    seen.discard(root)
    return sorted((pk[i] for i in seen), key=lambda p: (p["name"].lower(), p["version"]))


def licence_files(pkg):
    root = Path(pkg["manifest_path"]).parent
    out = []
    for f in sorted(root.iterdir()):
        if f.is_file() and f.name.lower().startswith(LICENCE_PREFIXES):
            out.append(f)
    if pkg.get("license_file"):
        f = root / pkg["license_file"]
        if f.is_file() and f not in out:
            out.append(f)
    return out


def main():
    meta = json.load(open(sys.argv[1], encoding="utf-8"))
    pkgs = runtime_packages(meta)
    texts = defaultdict(list)
    canon = {}
    missing = []
    rows = []
    for p in pkgs:
        rows.append(f"| {p['name']} | {p['version']} | {p.get('license') or 'see text'} |")
        files = licence_files(p)
        if not files:
            missing.append(p)
        for f in files:
            t = f.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip()
            texts[t].append(f"{p['name']} {p['version']}")
    out = [HEADER + "\n".join(rows), "", "## Licence texts", ""]
    for t, owners in sorted(texts.items(), key=lambda kv: kv[1][0].lower()):
        out.append("### " + ", ".join(owners))
        out.append("")
        out.append("```text")
        out.append(t.replace("```", "'''"))
        out.append("```")
        out.append("")
    if missing:
        out.append("### Crates without a licence file in their package")
        out.append("")
        out.append("These crates state their licence in `Cargo.toml` only; the standard text of that licence applies:")
        out.append("")
        for p in missing:
            out.append(f"- {p['name']} {p['version']}: {p.get('license')}")
        out.append("")
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    print("\n".join(out))


if __name__ == "__main__":
    main()
