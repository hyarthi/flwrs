#!/usr/bin/env python3
"""Runs a command; if it fails in a GitHub job, says why on the run's page.

    ci/run.py cargo nextest run --workspace

The command's output goes through as it is. On a failure, what matters of it
(each failed test with the end of its output, the compiler's errors, else the
last lines) becomes annotations: shown on the run's summary, without opening
the log. The exit status is the command's.
"""

import os
import re
import subprocess
import sys

LIMIT = 9  # GitHub shows 10 errors a step, one of them its own.
LENGTH = 3500

ANSI = re.compile(r"\x1b\[[0-9;]*m")
FAILED = re.compile(r"^\s*(?:TRY \d+ )?(FAIL|TIMEOUT|SIG\w+|ABORT|LEAK-FAIL)\s+\[[^\]]*\]\s*(?:\([^)]*\)\s*)?(.+)$")
RESULT = re.compile(r"^\s*(PASS|SLOW|START|SKIP|FAIL|TIMEOUT|SIG\w+|ABORT|Summary)\b.*\[")


def failed_tests(lines):
    """nextest's failed tests: name → the end of what each printed."""
    found = {}
    for i, line in enumerate(lines):
        m = FAILED.match(line)
        if not m:
            continue
        output = []
        for following in lines[i + 1 :]:
            if RESULT.match(following):
                break
            output.append(following)
        # Listed twice: as it fails (with its output), and at the end.
        name = f"{m[1]} {m[2].strip()}"
        text = without_backtraces(output)
        if len(text) > len(found.get(name, "")):
            found[name] = text
        else:
            found.setdefault(name, text)
    return found


def without_backtraces(lines):
    """A panic's message is what tells; its backtrace stays in the log."""
    kept, inside = [], False
    for line in lines:
        text = line.strip()
        if text == "stack backtrace:":
            inside = True
        elif inside and not re.match(r"(\d+: |at )", text):
            inside = False
        if not inside and not text.startswith("note: "):
            kept.append(line)
    return "\n".join(kept).strip()


def build_script_errors(lines):
    """What a failed build script wrote to stderr (cargo indents it)."""
    for i, line in enumerate(lines):
        if line.strip() == "--- stderr":
            said = []
            for following in lines[i + 1 :]:
                if following and not following.startswith("  "):
                    break
                said.append(following)
            return said[-40:]
    return []


def compile_errors(lines):
    errors = []
    for i, line in enumerate(lines):
        if re.match(r"error(\[E\d+\])?: ", line) and "could not compile" not in line and "aborting" not in line:
            block = []
            for following in lines[i:]:
                if not following.strip() or len(block) == 30:
                    break
                # A linker warns by the hundred before it says what's wrong.
                if "ld: warning: " not in following:
                    block.append(following)
            if "custom build command" in line:
                block += build_script_errors(lines[i:])
            errors.append("\n".join(block))
    return list(dict.fromkeys(errors))


def annotate(title, text):
    text = text[-LENGTH:].replace("%", "%25").replace("\r", "").replace("\n", "%0A")
    title = title.replace("%", "%25").replace(",", "%2C").replace(":", "%3A")
    print(f"::error title={title[:200]}::{text or 'no output'}", flush=True)


def main():
    # Windows' own encoding lacks characters the tests print.
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    process = subprocess.Popen(sys.argv[1:], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    lines = []
    for raw in process.stdout:
        sys.stdout.buffer.write(raw)
        sys.stdout.buffer.flush()
        lines.append(ANSI.sub("", raw.decode("utf-8", "replace")).rstrip())
    status = process.wait()
    if status and os.environ.get("GITHUB_ACTIONS"):
        tests, errors = failed_tests(lines), compile_errors(lines)
        if tests:
            shown = list(tests.items())
            if len(shown) > LIMIT:
                rest = shown[LIMIT - 1 :]
                shown = shown[: LIMIT - 1]
                annotate(f"{len(rest)} more failed", "\n".join(name for name, _ in rest))
            for name, text in shown:
                annotate(name, text)
        elif errors:
            for e in errors[:LIMIT]:
                annotate(e.split("\n")[0], e)
        else:
            annotate(" ".join(sys.argv[1:])[:150], "\n".join(lines[-60:]))
    # A signal's (negative) status as a shell reports it.
    sys.exit(status if status >= 0 else 128 - status)


if __name__ == "__main__":
    main()
