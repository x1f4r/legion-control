"""Make the files the copy cases send: data.py <directory> <name>...

tiny    10,000 files of about 155 bytes in 100 folders
tree    24 MB of source code in 800 files, which compresses to about a quarter
big     32 MB in one file that does not compress

`tiny` and `tree` are made after the files the budgets were measured with. As a tar stream they are
10.3 and 23.8 MB, and 0.7 and 6.1 MB of that are left with zstd -1. With one version of Python they
are the same bytes every time, so figures can be compared.
"""

import itertools
import os
import random
import sys


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as file:
        file.write(data)


def tiny(directory):
    chance = random.Random(1)
    for index in range(10_000):
        text = f'{{"id": {index}, "done": false, "note": "{chance.randbytes(chance.randrange(45, 66)).hex()}"}}\n'
        write(f"{directory}/{index // 100:02}/note-{index:05}.json", text.encode())


def tree(directory):
    """Lines built the way code is: from words that are used unevenly, and with much said again."""
    chance = random.Random(2)
    letters = "etaoinshrdlucmfwypvbgkqjxz"
    words = ["".join(chance.choices(letters, range(26, 0, -1), k=chance.randrange(2, 11))) for _ in range(6000)]
    # The word used most is used twice as often as the second, three times as often as the third.
    weights = list(itertools.accumulate(1 / (rank + 1) for rank in range(len(words))))
    shapes = [
        "let {} = {}.{}({})?;",
        "if {}.{}() == {} {{",
        "}}",
        "}}",
        "pub fn {}({}: &{}) -> Result<{}> {{",
        "// {} {} {} {} {} {}",
        "return Err({}::{}({}));",
        "{}.{}({}, {});",
        "",
        "use {}::{}::{};",
    ]
    for index in range(800):
        lines, size = [], 0
        while size < 29_000:
            if lines and chance.random() < 0.3:
                line = chance.choice(lines[-400:])
            else:
                shape = chance.choice(shapes)
                line = "    " * chance.randrange(1, 4) + shape.format(*chance.choices(words, cum_weights=weights, k=shape.count("{}")))
            lines.append(line)
            size += len(line) + 1
        write(f"{directory}/part{index // 40:02}/{words[index]}_{index}.rs", "\n".join(lines)[:29_000].encode())


def big(directory):
    chance = random.Random(3)
    write(f"{directory}/big.bin", b"".join(chance.randbytes(1_000_000) for _ in range(32)))


def main(directory, names):
    for name in names:
        {"tiny": tiny, "tree": tree, "big": big}[name](f"{directory}/{name}")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2:])
