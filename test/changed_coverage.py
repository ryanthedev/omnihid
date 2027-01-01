"""Attribute llvm-cov show outcomes to changed source lines, checking export totals."""
from collections import Counter, defaultdict
from pathlib import Path
import re
import subprocess


def changed_lines(root, base):
    diff = subprocess.check_output(
        ["git", "diff", "--no-color", "--no-ext-diff", "--unified=0", base, "--", "main"],
        cwd=root, text=True)
    changes = defaultdict(set)
    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            path = root / line[6:]
        match = re.match(r"^@@ -[0-9,]+ \+(\d+)(?:,(\d+))? @@", line)
        if match:
            first = int(match[1])
            changes[path].update(range(first, first + int(match[2] or 1)))
    return changes


def source_outcomes(root, report):
    """Count macros at invocation, merging duplicate source instances by location."""
    outcomes = defaultdict(dict)
    path = None
    for line in report.read_text().splitlines():
        if line.startswith("/"):
            path = Path(line[:-1])
            if root / "main" not in path.parents:
                path = None
                continue
            # LLVM also prints the same local macro branches at their definitions.
            definitions = set()
            continued = False
            for number, source in enumerate(path.read_text().splitlines(), 1):
                if continued or source.lstrip().startswith("#define"):
                    definitions.add(number)
                    continued = source.endswith("\\")
            skip = True
            continue
        if not path:
            continue
        source = re.match(r"^ *(\d+)\|", line)
        if source:
            number = int(source[1])
            skip = number in definitions
            occurrences = Counter()
        # Extra named instantiation views repeat the combined view above.
        if re.match(r"^  \| [^ |].*:$", line):
            skip = True
        branch = re.match(r"^((?:  \|)+)  Branch \((\d+:\d+)\):", line)
        if skip or not branch:
            continue
        # Several conditions inside a macro argument can share one column.
        expanded = len(branch[1]) > 3
        for side, count in re.findall(r"(True|False): ([0-9.]+)", line):
            loc = (number, branch[2], side)
            key = (*loc, occurrences[loc] if expanded else 0)
            occurrences[loc] += 1
            outcomes[path][key] = outcomes[path].get(key, False) or float(count) > 0
    return outcomes


def report_changes(root, build, files, base):
    changes = changed_lines(root, base)
    outcomes = source_outcomes(root, build / "branches.txt")
    rows = [f"Changed firmware against {base} (working tree)"]
    total = covered = 0
    gaps = []
    for path, file in sorted(files.items()):
        if root / "main" not in path.parents:
            continue
        counts = file["summary"]["branches"]
        mapping = outcomes[path]
        if (sum(mapping.values()), len(mapping)) != (counts["covered"], counts["count"]):
            raise ValueError(f"Branch attribution differs from LLVM export for {path}")
        selected = []
        for (line, location, side, index), hit in mapping.items():
            if not hit:
                gaps.append(f"{path.relative_to(root)}:{line} {location} {side} #{index + 1}")
            if line in changes[path]:
                selected.append(hit)
        if changes[path]:
            rows.append(f"{path.relative_to(root)}: {sum(selected)}/{len(selected)}")
        covered += sum(selected)
        total += len(selected)
    rows.append(f"Changed branches: {covered}/{total}")
    rows.append("All firmware gaps: " + ("\n".join(gaps) if gaps else "none in mapped files"))
    result = "\n".join(rows) + "\n"
    (build / "changed.txt").write_text(result)
    print(result, end="")
