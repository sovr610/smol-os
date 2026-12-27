"""Sorts the lines of standard input."""

import argparse
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reverse", action="store_true", help="the last line first")
    args = parser.parse_args()
    lines = sys.stdin.read().splitlines()
    lines.sort(reverse=args.reverse)
    for line in lines:
        print(line)


if __name__ == "__main__":
    main()
