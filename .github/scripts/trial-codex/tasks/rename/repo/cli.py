import sys

from report import line
from store import get, total


def main(args):
    numbers = [int(a) for a in args]
    for n in numbers:
        print(line(n))
    if all(get(n) for n in numbers):
        print("total", total(numbers))


if __name__ == "__main__":
    main(sys.argv[1:])
