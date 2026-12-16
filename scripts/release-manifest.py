import hashlib
import json
from pathlib import Path
import re
import sys

tag, output = sys.argv[1:]
package = Path("Cargo.toml").read_text().split("[dependencies]", 1)[0]
version = re.search(r'^version = "([0-9.]+)"$', package, re.M)[1]
if tag != f"v{version}" or not re.fullmatch(r"\d+\.\d+\.\d+", version):
    raise SystemExit("Release tag must match the stable Cargo package version")
root = Path(output)
files = {}
for name in ("MacWin-macOS-arm64.zip", "MacWin-windows-x64.exe"):
    with (root / name).open("rb") as asset:
        digest = hashlib.sha256()
        for block in iter(lambda: asset.read(1024 * 1024), b""):
            digest.update(block)
        files[name] = digest.hexdigest()
(root / "update.json").write_text(json.dumps({"version": version, "files": files}) + "\n")
