"""Require an executed passing test in a single filtered libtest invocation."""

import re
import subprocess
import sys


def passed(line):
    return re.match(rb"^test result: ok\. [1-9][0-9]* passed;", line) is not None


def check(status, observed):
    if status == 0 and not observed:
        print("The selected treasury tests reported no passes.", file=sys.stderr)
        return 1
    return status if status >= 0 else 128 - status


def run(command):
    observed = False
    with subprocess.Popen(command, stdout=subprocess.PIPE) as child:
        for line in child.stdout:
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
            observed |= passed(line)
        return check(child.wait(), observed)


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:]))
