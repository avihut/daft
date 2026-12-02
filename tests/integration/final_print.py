#!/usr/bin/env python3
"""What a live table left behind, read from a pty_run.py log.

The exit print is plain lines after a line-by-line erase, so everything after
the last erase (ESC[2K) is what stays in the terminal. Prints that text without
its colors, and fails when:

  - something in it moves the cursor: it would not scroll like other output;
  - it does not end on a line of its own, where the prompt goes;
  - anywhere in the log, more newlines run together than the screen has lines:
    that is a flood of blank lines into scrollback.

Usage: final_print.py <log-file> <screen-rows>
"""

import re
import sys

ERASE = b"\x1b[2K"
CSI = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")


def main():
    log = open(sys.argv[1], "rb").read()
    rows = int(sys.argv[2])

    flood = max((len(run) for run in re.findall(rb"\n+", log)), default=0)
    if flood > rows:
        sys.exit(f"{flood} newlines in a row on a {rows}-row screen")
    if ERASE not in log:
        sys.exit("the live region was never cleared")

    left = log[log.rindex(ERASE) + len(ERASE) :].replace(b"\x1b[?25h", b"", 1)
    moves = [seq for seq in CSI.findall(left) if not seq.endswith(b"m")]
    if moves:
        sys.exit(f"cursor movement in the printed table: {moves[:3]}")
    if not left.endswith(b"\n"):
        sys.exit(f"the prompt would share the last line: {left[-60:]!r}")
    text = CSI.sub(b"", left).decode("utf-8", "replace")
    # A table's own \r, and the one a cooked terminal adds.
    sys.stdout.write(text.replace("\r", ""))


if __name__ == "__main__":
    main()
