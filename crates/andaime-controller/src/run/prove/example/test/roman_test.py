"""The library as its callers have it: a program of their own that imports it and prints what it says.

The folder of the library is in LIBRARY. The recipe points it at the real one, `pretend.env` at the pretend one,
and nothing else differs. For a compiled language the caller is a small program in `test/` that the first step
builds against that folder, once, in a temporary folder (in Go: a go.mod with a `replace` that leads there).
"""
import os
import subprocess
import sys

from robot import Wrong, number, run

CALLER = "import sys, roman\nprint(roman.to_number(sys.argv[1]))\n"
LETTERS = [
    (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
    (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
]


def written(value):
    """The second witness: the test knows by itself what is right."""
    text = ""
    for worth, letters in LETTERS:
        while value >= worth:
            text, value = text + letters, value - worth
    return text


def ask(text):
    env = {**os.environ, "PYTHONPATH": os.environ["LIBRARY"]}
    done = subprocess.run([sys.executable, "-c", CALLER, text], env=env, capture_output=True, text=True, timeout=20)
    return done.returncode, done.stdout.strip(), done.stderr.strip()


def reads_numbers():
    # Another one in every run, and one with a letter that counts down: a fault must show each time.
    for value in (number("a year", 1, 3999), number("some tens", 1, 300) * 10 + 4):
        code, said, error = ask(written(value))
        if code != 0:
            raise Wrong(f"A program that calls roman.to_number ended with an error: {error[-300:]}")
        if said != str(value):
            raise Wrong("roman.to_number gives another number than the letters stand for.")


def refuses_words():
    code, _, error = ask("BREAD")
    if code == 0:
        raise Wrong("roman.to_number takes the word BREAD for a number.")
    if "ValueError" not in error:
        raise Wrong(f"roman.to_number does not raise ValueError for a word: {error[-300:]}")


run(reads_numbers, refuses_words)
