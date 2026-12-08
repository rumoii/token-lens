"""Check the extracted desktop release ZIP and run the normal ingestion smoke test."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import zipfile


def verify_cli(executable, data, expected_version):
    data.mkdir()
    command = [executable, "--data-dir", data]
    result = subprocess.run([*command, "--version"], capture_output=True, encoding="utf-8")
    if result.returncode != 0 or result.stderr:
        raise SystemExit("CLI --version failed.")
    version = json.loads(result.stdout)
    if version.get("format_version") != 1 or version.get("command") != "version" or not version["data"]["version"]:
        raise SystemExit("CLI --version returned an invalid response.")
    actual_version = version["data"]["version"]
    if actual_version != expected_version:
        raise SystemExit(f"CLI version mismatch: expected {expected_version!r}, got {actual_version!r}.")
    print(f"PASS: CLI --version ({actual_version})", flush=True)
    result = subprocess.run([*command, "status"], capture_output=True, encoding="utf-8")
    if result.returncode != 2 or result.stdout:
        raise SystemExit("CLI status did not refuse a missing ledger with exit code 2.")
    error = json.loads(result.stderr)
    if error.get("format_version") != 1 or error["error"]["code"] != "no_ledger" or any(data.iterdir()):
        raise SystemExit("CLI status returned an invalid error or wrote to the data directory.")
    print("PASS: CLI status refused a missing ledger without writing data", flush=True)


def verify(archive, expected_version, empty_home=False):
    with tempfile.TemporaryDirectory(prefix="token-lens-zip-", dir=os.environ.get("RUNNER_TEMP")) as folder:
        root = Path(folder)
        paths = ["LICENSE", "THIRD_PARTY_NOTICES.md", "THIRD_PARTY_LICENSES.txt"]
        if sys.platform == "win32":
            with zipfile.ZipFile(archive) as package:
                package.extractall(root)
            executable = "token-lens.exe"
            cli = "token-lens-cli.exe"
            paths.extend(["flutter_windows.dll", "rust_lib_token_lens.dll",
                          "data/icudtl.dat", "data/app.so",
                          "data/flutter_assets/NOTICES.Z"])
        elif sys.platform == "darwin":
            subprocess.run(["ditto", "-x", "-k", archive, root], check=True)
            executable = "Token Lens.app/Contents/MacOS/Token Lens"
            cli = "Token Lens.app/Contents/MacOS/token-lens-cli"
            frameworks = "Token Lens.app/Contents/Frameworks"
            paths.extend(["Token Lens.app/Contents/Info.plist",
                          f"{frameworks}/FlutterMacOS.framework/FlutterMacOS",
                          f"{frameworks}/App.framework/Resources/flutter_assets/NOTICES.Z"])
        else:
            raise SystemExit("Desktop ZIP smoke requires Windows or macOS.")
        for name in [executable, cli, *paths]:
            path = root / name
            if not path.is_file() or path.stat().st_size == 0:
                raise SystemExit(f"Missing or empty ZIP entry: {name}")
            print(f"PASS: {name} ({path.stat().st_size} bytes)", flush=True)
        verify_cli(root / cli, root / "empty-cli-data", expected_version)
        smoke = Path(__file__).with_name("smoke-desktop.py")
        subprocess.run([sys.executable, smoke, root / executable], check=True)
        if empty_home:
            subprocess.run([sys.executable, smoke, root / executable, "--empty-home"], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-version", help="Exact CLI version (defaults to the checkout's Rust package version)")
    parser.add_argument("--empty-home", action="store_true", help="Also smoke test an empty log home")
    args = parser.parse_args()
    expected_version = args.expected_version
    if expected_version is None:
        manifest = Path(__file__).resolve().parents[1] / "app/rust/Cargo.toml"
        with manifest.open("rb") as source:
            expected_version = tomllib.load(source)["package"]["version"]
    verify(args.archive.resolve(strict=True), expected_version, args.empty_home)


if __name__ == "__main__":
    main()
