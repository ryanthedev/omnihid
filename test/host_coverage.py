"""Build and measure the host suite in a fresh directory on every run."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def llvm_tool(name):
    path = shutil.which(name)
    if path:
        return path
    return subprocess.check_output(["xcrun", "--find", name], text=True).strip()


def inventory(directory, files):
    """LLVM only knows about mapped files. Inventory the source tree independently."""
    covered = total = 0
    missing = []
    for path in sorted(directory.rglob("*")):
        if path.suffix not in (".c", ".h"):
            continue
        name = path.relative_to(ROOT)
        if path not in files:
            if path.suffix == ".h":
                print(f"{name}: UNCOVERED if executable (no header map)")
            else:
                print(f"{name}: UNCOVERED (not compiled)")
                missing.append(name)
            continue
        counts = files[path]["summary"]["branches"]
        hits, branches = counts["covered"], counts["count"]
        print(f"{name}: {hits}/{branches}")
        covered += hits
        total += branches
    print(f"Mapped branches: {covered}/{total} ({total - covered} missed)")
    if missing:
        print("INCOMPLETE: unknown branch counts in", *missing)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", help="also report changed branches against this Git revision")
    args = parser.parse_args()
    base = args.base
    build = Path(tempfile.mkdtemp(prefix="omnihid-coverage-", dir=os.getenv("FLOOR_SCRATCH")))
    print(f"Coverage directory: {build}", flush=True)
    clang, profdata, cov = map(llvm_tool, ("clang", "llvm-profdata", "llvm-cov"))
    for tool in (clang, profdata, cov):
        subprocess.run([tool, "--version"], check=True)
    subprocess.run([
        "cmake", "-S", ROOT / "test", "-B", build, "-G", "Unix Makefiles",
        f"-DCMAKE_C_COMPILER={clang}",
        "-DCMAKE_C_FLAGS=-fprofile-instr-generate -fcoverage-mapping",
    ], cwd=build, check=True)
    subprocess.run(["cmake", "--build", build, "--parallel"], cwd=build, check=True)

    binaries = sorted(p for p in build.glob("test_*") if p.is_file() and os.access(p, os.X_OK))
    if not binaries:
        raise SystemExit("No host test binaries found")
    objects = []
    profiles = []
    for binary in binaries:
        profile = build / (binary.name + ".profraw")
        subprocess.run([binary], cwd=build, check=True,
                       env=dict(os.environ, LLVM_PROFILE_FILE=str(profile)))
        profiles.append(profile)
        objects.extend(["-object", binary])
    merged = build / "all.profdata"
    subprocess.run([profdata, "merge", "-sparse", *profiles, "-o", merged], check=True)

    args = ["-instr-profile", merged, *objects]
    summary = subprocess.check_output([cov, "export", "-summary-only", *args])
    (build / "summary.json").write_bytes(summary)
    files = {Path(f["filename"]).resolve(): f for f in json.loads(summary)["data"][0]["files"]}
    with (build / "branches.txt").open("w") as stream:
        subprocess.run([cov, "show", "-show-branches=count", "-show-expansions", *args],
                       stdout=stream, check=True)
    print(f"Host binaries passed: {len(binaries)}")
    print("First-party firmware")
    inventory(ROOT / "main", files)
    print("Vendored USB HID driver (separate)")
    inventory(ROOT / "components/usb_host_hid", files)
    if base:
        import sys
        sys.dont_write_bytecode = True
        from changed_coverage import report_changes
        report_changes(ROOT, build, files, base)
    print(f"Branch locations and macro expansions: {build / 'branches.txt'}")


if __name__ == "__main__":
    main()
